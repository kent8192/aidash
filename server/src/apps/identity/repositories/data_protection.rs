//! Policy persistence and per-send reads. Policies are never pinned by a Binding.
use super::super::models::{TenantDataProtection, TenantDataProtectionHistory};
use crate::{Error, Result, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{OutsideTx, provider_access::Context};
use aidash_domain::data_protection::{DataProtection, Level};
use chrono::Utc;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	types::{BinOper, PgBinOper},
};

pub(crate) async fn stored(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<DataProtection> {
	let rows = TenantDataProtection::objects()
		.filter(TenantDataProtection::field_tenant().eq(tenant.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	rows.into_iter()
		.next()
		.map(|row| {
			let level: Level = serde_json::from_value(serde_json::Value::String(row.level))?;
			let policy = DataProtection {
				level,
				forbid_plan_connections: row.forbid_plan_connections,
				forbid_keyless_endpoints: row.forbid_keyless_endpoints,
			};
			policy.validate()?;
			Ok(policy)
		})
		.unwrap_or_else(|| Ok(DataProtection::default()))
}

/// The policy one model call must meet now. Reads on the caller's owner, so a
/// deadline over the call waits for the end of the read (ADR 0234).
pub(crate) async fn current(
	outside: &mut OutsideTx,
	store: &Store,
	context: &Context,
) -> Result<DataProtection> {
	use aidash_application::tenancy::DeploymentScopeReason;
	let mut tenants = std::collections::BTreeSet::new();
	if !context.tenant.is_empty() {
		tenants.insert(context.tenant.clone());
	}
	if let Some(run) = context.run.or(context.asked_by) {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::DataProtectionEvaluation);
		let policies = store.control_pool.scoped_with(outside, &scope, async |tx| {
			let tx: &mut dyn TransactionExecutor = tx.as_mut();
		let mut cursor = Some(run);
		let mut visited = std::collections::BTreeSet::new();
		let mut assume_remote_strictest = false;
		while let Some(run) = cursor {
			if visited.len() >= 128 || !visited.insert(run) {
				return Err(Error::Invalid(
					"Data Protection: delegation ancestry is incomplete or cyclic".into(),
				));
			}
			// A remote receipt does not publish the source Tenant's current policy.
			// Include its strictest possible policy while retaining the local chain.
			let (sql, values) = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.build(PostgresQueryBuilder);
			if tx
				.fetch_optional(&sql, convert_values(values))
				.await?
				.is_some()
			{
				assume_remote_strictest = true;
				tracing::warn!(run_id = %run, origin_kind = "remote_admission", assumed_level = "zero_data_retention", forbid_plan_connections = true, forbid_keyless_endpoints = true, "Current remote Tenant Data Protection policy unavailable; assuming the strictest policy");
			}
			let (sql, values) = Query::select()
				.columns(["tenant", "task_id"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.build(PostgresQueryBuilder);
			let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
				// Admission may check a context before its new Run has been persisted.
				if visited.len() == 1 && !tenants.is_empty() {
					break;
				}
				return Err(Error::NotFound("Data Protection Run ancestry".into()));
			};
			let tenant: String = row
				.get("tenant")
				.map_err(reinhardt::core::exception::Error::from)?;
			if visited.len() == 1 && !context.tenant.is_empty() && tenant != context.tenant {
				return Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope));
			}
			tenants.insert(tenant);
			let task: uuid::Uuid = row
				.get("task_id")
				.map_err(reinhardt::core::exception::Error::from)?;
			let (sql, values) = Query::select()
				.column(Alias::new("resource_id"))
				.from(Alias::new("authorization_remote_outputs"))
				.and_where(Expr::col("resource_kind").eq(Expr::value("task")))
				.and_where(Expr::col("resource_id").eq(Expr::value(task)))
				.build(PostgresQueryBuilder);
			if tx
				.fetch_optional(&sql, convert_values(values))
				.await?
				.is_some()
			{
				assume_remote_strictest = true;
				tracing::warn!(run_id = %run, origin_kind = "remote_task_output", assumed_level = "zero_data_retention", forbid_plan_connections = true, forbid_keyless_endpoints = true, "Current remote Tenant Data Protection policy unavailable; assuming the strictest policy");
			}
			let (sql, values) = Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.build(PostgresQueryBuilder);
			cursor = tx
				.fetch_optional(&sql, convert_values(values))
				.await?
				.map(|row| {
					row.get("source_run_id")
						.map_err(reinhardt::core::exception::Error::from)
				})
				.transpose()?;
		}
		let mut policies = if assume_remote_strictest {
			vec![DataProtection::strictest()]
		} else {
			vec![]
		};
		for tenant in tenants {
			policies.push(stored(tx, &tenant).await?);
		}
		Ok(policies)
		}).await?;
		return Ok(DataProtection::combine(
			policies,
			store.data_protection_floor,
		));
	}
	if tenants.is_empty() {
		return Ok(context
			.data_protection
			.with_floor(store.data_protection_floor));
	}
	let tenant = tenants.first().expect("nonempty tenant set");
	let policy = store
		.control_pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			stored(tx.as_mut(), tenant).await
		})
		.await?;
	Ok(policy.with_floor(store.data_protection_floor))
}

pub(crate) async fn revision(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<u64> {
	Ok(TenantDataProtectionHistory::objects()
		.filter(TenantDataProtectionHistory::field_tenant().eq(tenant.to_owned()))
		.count_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)? as u64)
}

pub(crate) async fn save(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	policy: DataProtection,
	by: &str,
) -> Result<()> {
	policy.validate()?;
	let level = serde_json::to_value(policy.level)?
		.as_str()
		.expect("level string")
		.to_owned();
	let now = Utc::now();
	let (sql, values) = Query::delete()
		.from_table(Alias::new(TenantDataProtection::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let row = TenantDataProtection::build()
		.tenant(tenant.to_owned())
		.level(level.clone())
		.forbid_plan_connections(policy.forbid_plan_connections)
		.forbid_keyless_endpoints(policy.forbid_keyless_endpoints)
		.updated_at(now)
		.updated_by(by.to_owned())
		.finish();
	TenantDataProtection::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	let change = TenantDataProtectionHistory::build()
		.id(uuid::Uuid::now_v7())
		.tenant(tenant.to_owned())
		.level(level)
		.forbid_plan_connections(policy.forbid_plan_connections)
		.forbid_keyless_endpoints(policy.forbid_keyless_endpoints)
		.changed_at(now)
		.changed_by(by.to_owned())
		.finish();
	TenantDataProtectionHistory::objects()
		.insert_with_executor(tx, &change)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(())
}

pub(crate) async fn impact(
	tx: &mut dyn TransactionExecutor,
	store: &Store,
	tenant: &str,
	policy: DataProtection,
	zero_data_retention: &std::collections::BTreeMap<String, aidash_domain::catalog::ZdrRoutes>,
) -> Result<super::super::serializers::data_protection::Impact> {
	use super::super::serializers::data_protection::{Affected, Impact};
	use aidash_domain::data_protection::Destination;
	let (sql, values) = Query::select()
		.expr_as(
			Expr::col("metadata").cast_as(Alias::new("text")),
			Alias::new("metadata_json"),
		)
		.from(Alias::new("registry"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	let mut blocked = std::collections::BTreeMap::new();
	for row in rows {
		let entry: aidash_domain::registry::Entry = serde_json::from_str(
			&row.get::<String>("metadata_json")
				.map_err(reinhardt::core::exception::Error::from)?,
		)?;
		if entry.kind == "tool"
			&& entry
				.config
				.get("provider")
				.and_then(serde_json::Value::as_str)
				.is_some_and(|provider| {
					aidash_domain::tool::provider_tools::declaration(provider).is_some()
				}) && let Err(error) = policy.permits(Destination::ProviderTool)
		{
			blocked.insert((entry.id.clone(), entry.version.clone()), error.to_string());
		}
		// An OpenRouter model or embedding model the ZDR list cannot serve at
		// this level stops at its next call (#963).
		let routes = |model: &str| {
			(!zero_data_retention.is_empty()).then(|| {
				zero_data_retention
					.get(model)
					.copied()
					.unwrap_or(aidash_domain::catalog::ZdrRoutes::None)
			})
		};
		let refusal = |model: &str| match routes(model) {
			Some(routes) if !routes.meets(policy.level) => Some(
				match routes {
					aidash_domain::catalog::ZdrRoutes::SafetyRetentionOnly => {
						aidash_domain::data_protection::CatalogRefusal::SafetyRetentionOnly
					}
					_ => aidash_domain::data_protection::CatalogRefusal::NoRoute,
				}
				.sentence(model),
			),
			_ => None,
		};
		if entry.kind == "embedding"
			&& let Ok(config) = serde_json::from_value::<aidash_domain::semantic::EmbeddingConfig>(
				entry.config.clone(),
			) && config.provider == "openrouter"
			&& let Some(reason) = refusal(&config.model)
		{
			blocked.insert((entry.id.clone(), entry.version.clone()), reason);
		}
		if entry.kind == "model" {
			let config: aidash_domain::model::ModelConfig =
				aidash_domain::model::ModelConfig::from_stored(entry.config)?;
			if config.plan_connection.is_none()
				&& config.provider_credential.is_some()
				&& let Some(reason) = refusal(&config.model_id)
			{
				blocked.insert((entry.id.clone(), entry.version.clone()), reason);
			}
			let destination = if config.plan_connection.is_some() {
				Destination::PlanConnection
			} else if config.provider_credential.is_some() {
				Destination::OpenRouter
			} else {
				store
					.keyless
					.data_protection_destination(&config.endpoint)?
			};
			if let Err(error) = policy.permits(destination) {
				blocked.insert((entry.id, entry.version), error.to_string());
			}
		}
	}
	let mut impact = Impact {
		effective: policy,
		agents: vec![],
		catalog_approvals: vec![],
		destinations: blocked
			.iter()
			.map(|((id, version), reason)| Affected {
				id: id.clone(),
				version: Some(version.clone()),
				reason: reason.clone(),
			})
			.collect(),
	};
	let approvals = super::super::models::AuthorizationCatalog::objects()
		.filter(super::super::models::AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(super::super::models::AuthorizationCatalog::field_enabled().eq(true))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	for approval in approvals {
		if let Some(reason) =
			blocked.get(&(approval.entry_key.clone(), approval.entry_version.clone()))
		{
			impact.catalog_approvals.push(Affected {
				id: format!("{}:{}", approval.node, approval.entry_key),
				version: Some(approval.entry_version),
				reason: reason.clone(),
			});
		}
	}
	let (sql, values) = Query::select()
		.columns(["agent_id", "agent_version", "model_id", "model_version"].map(Alias::new))
		.from(Alias::new("registry_agent_model_refs"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		let model = (
			row.get::<String>("model_id")
				.map_err(reinhardt::core::exception::Error::from)?,
			row.get::<String>("model_version")
				.map_err(reinhardt::core::exception::Error::from)?,
		);
		if let Some(reason) = blocked.get(&model) {
			impact.agents.push(Affected {
				id: row
					.get("agent_id")
					.map_err(reinhardt::core::exception::Error::from)?,
				version: Some(
					row.get("agent_version")
						.map_err(reinhardt::core::exception::Error::from)?,
				),
				reason: reason.clone(),
			});
		}
	}
	let (sql, values) = Query::select()
		.columns(
			[
				"agent_id",
				"agent_version",
				"reference_id",
				"reference_version",
			]
			.map(Alias::new),
		)
		.from(Alias::new("registry_agent_resource_refs"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		let reference = (
			row.get::<String>("reference_id")
				.map_err(reinhardt::core::exception::Error::from)?,
			row.get::<String>("reference_version")
				.map_err(reinhardt::core::exception::Error::from)?,
		);
		if let Some(reason) = blocked.get(&reference) {
			impact.agents.push(Affected {
				id: row
					.get("agent_id")
					.map_err(reinhardt::core::exception::Error::from)?,
				version: Some(
					row.get("agent_version")
						.map_err(reinhardt::core::exception::Error::from)?,
				),
				reason: reason.clone(),
			});
		}
	}
	impact
		.agents
		.sort_by(|a, b| (&a.id, &a.version, &a.reason).cmp(&(&b.id, &b.version, &b.reason)));
	impact
		.agents
		.dedup_by(|a, b| a.id == b.id && a.version == b.version && a.reason == b.reason);
	Ok(impact)
}

/// Durable Run event is both the Thread disclosure and the audit record of a
/// Plan Connection carrying the Run's content (#962). One
/// event per Run survives later policy changes; no request content is retained.
pub(crate) async fn record_plan_connection(
	outside: &mut OutsideTx,
	store: &Store,
	context: &Context,
) -> Result<()> {
	let Some(run) = context.run else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	crate::database::labels::work(
		"plan_disclosure",
		record_plan_disclosure(outside, store, context, run),
	)
	.await
}

async fn record_plan_disclosure(
	outside: &mut OutsideTx,
	store: &Store,
	context: &Context,
	run: uuid::Uuid,
) -> Result<()> {
	let scope = store.run_tenancy_with(outside, run).await?;
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			let tx: &mut dyn TransactionExecutor = tx.as_mut();
			// Serialize concurrent calls of the same Run so the disclosure is recorded
			// once. A lock on the Run row would wait behind any session holding that
			// row, such as a memory job's foreign-key check, while this call runs
			// inside the provider request that session may be waiting for (#1823).
			let key = format!("plan-disclosure:{run}");
			use reinhardt::query::IntoIden;
			crate::database::lock_order::advisory_xact(
				&mut *tx,
				crate::database::lock_order::LockResource::AdvisoryDataProtection,
				crate::database::lock_order::LockKey::Text(key.clone()),
				vec![SimpleExpr::FunctionCall(
					"hashtextextended".into_iden(),
					vec![Expr::value(key).into(), Expr::value(0_i64).into()],
				)],
			)
			.await?;
			let (sql, values) = Query::select()
				.columns(["id", "task_id", "thread_id", "home_node", "node"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.build(PostgresQueryBuilder);
			let row = tx
				.fetch_optional(&sql, convert_values(values))
				.await?
				.ok_or_else(|| Error::NotFound("run".into()))?;
			let task: uuid::Uuid = row
				.get("task_id")
				.map_err(reinhardt::core::exception::Error::from)?;
			let thread: uuid::Uuid = row
				.get("thread_id")
				.map_err(reinhardt::core::exception::Error::from)?;
			let home: String = row
				.get("home_node")
				.map_err(reinhardt::core::exception::Error::from)?;
			let node: String = row
				.get("node")
				.map_err(reinhardt::core::exception::Error::from)?;
			let local = aidash_domain::nodes::is_home(&home, store.deployment.as_str(), &node);
			let (sql, values) = crate::apps::execution::models::event_records::readable(tx)
				.await?
				.column(Alias::new("id"))
				.and_where(Expr::col("kind").eq(Expr::value("execution.plan_connection_used")))
				.and_where(
					Expr::col("data")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetAsText),
							Expr::value("run_id"),
						)
						.eq(Expr::value(run.to_string())),
				)
				.limit(1)
				.build(PostgresQueryBuilder);
			if tx
				.fetch_optional(&sql, convert_values(values))
				.await?
				.is_none()
			{
				crate::apps::execution::models::event_records::append_run(
					tx,
					run,
					local.then_some(thread),
					"execution.plan_connection_used",
					serde_json::json!({"run_id":run,"task_id":task}),
				)
				.await?;
			}
			Ok(())
		})
		.await?;
	tracing::info!(%run, tenant = %context.tenant, "Plan Connection carried Run content");
	Ok(())
}
