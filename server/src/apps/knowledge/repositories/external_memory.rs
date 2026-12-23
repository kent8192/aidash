//! External input boundaries and canonical intake through an explicitly
//! selected Tool version and Connection.
use super::{access::Lease, units::RunVisibility};
use crate::database::lock_order::{self, GatewayLock};
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::{
	Run,
	context::ContextEvent,
	memory::{Evidence, citable_tool_result, enrollment::ExternalScope},
	registry::{EntityRef, Entry},
	semantic::indexing::content_digest,
	tool::{ToolConfig, providers::ToolDescriptor},
};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Condition, Expr, ExprTrait, PostgresQueryBuilder, Query,
	QueryStatementBuilder, types::PgBinOper,
};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

fn tool_aliases(run: &Run) -> BTreeSet<&str> {
	use aidash_domain::browser::{FORWARDED_TOOLS, HANDOVER_TOOL, PROVIDER};
	let mut aliases = BTreeSet::from(["outbound_get", "mcp_stdio", HANDOVER_TOOL, "mcp.round"]);
	aliases.extend(FORWARDED_TOOLS.iter().copied());
	if let Some(snapshot) = &run.context.binding_snapshot {
		aliases.extend(snapshot.bindings.iter().filter_map(|binding| {
			let alias = binding.alias.as_deref()?;
			let descriptor =
				serde_json::from_value::<ToolDescriptor>(binding.definition.config.clone()).ok()?;
			(matches!(
				descriptor.transport,
				Some(ToolConfig::Mcp { .. } | ToolConfig::Http { .. } | ToolConfig::Agent { .. })
			) || matches!(
				descriptor.provider.as_str(),
				"core.egress@1" | "core.mcp_stdio@1" | PROVIDER
			))
			.then_some(alias)
		}));
	}
	aliases
}

pub(super) struct RunSources {
	pub(super) aliases: BTreeSet<String>,
	pub has_external_invocation: bool,
}

impl RunSources {
	/// The invocation ledger retains provenance when the corresponding Journal
	/// events expire. Plugin MCP rounds store the model-facing alias in their input.
	pub(super) async fn load(lease: &mut Lease<'_>, run: &Run) -> Result<Self> {
		Self::load_with_tx(&mut **lease.tx(), run).await
	}

	pub(crate) async fn load_with_tx(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		run: &Run,
	) -> Result<Self> {
		let known = tool_aliases(run);
		let invocations = native::query(
			&Query::select()
				.column(Alias::new("tool"))
				.expr_as(
					Expr::col("input").binary(
						BinOper::PgOperator(PgBinOper::JsonGetPathAsText),
						Expr::value("{call,name}"),
					),
					Alias::new("call_alias"),
				)
				.from(Alias::new("invocations"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.cond_where(
					Condition::any()
						.add(Expr::col("tool").is_in(known.iter().copied()))
						.add(Expr::col("connection_id").is_not_null()),
				)
				.limit(10_001)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(tx)
		.await?;
		if invocations.len() > 10_000 {
			return Err(Error::Invalid(
				"external memory invocation bound exceeded".into(),
			));
		}
		let mut aliases: BTreeSet<_> = known.into_iter().map(str::to_owned).collect();
		for row in &invocations {
			let tool: String = row.try_get("tool")?;
			if tool == "mcp.round"
				&& let Some(alias) = row.try_get::<Option<String>>("call_alias")?
			{
				aliases.insert(alias);
			}
			aliases.insert(tool);
		}
		Ok(Self {
			aliases,
			has_external_invocation: !invocations.is_empty(),
		})
	}

	pub(super) fn is_external(&self, event: &ContextEvent) -> bool {
		matches!(event, ContextEvent::Tool { call, .. } if self.aliases.contains(&call.name))
	}
}

fn read_only_mcp(entry: &Entry) -> Result<(String, Option<Vec<String>>)> {
	let descriptor = serde_json::from_value::<ToolDescriptor>(entry.config.clone())?;
	match descriptor.transport {
		Some(ToolConfig::Mcp {
			endpoint,
			replay,
			secret: None,
			scopes,
			..
		}) if replay == "read_only" => Ok((endpoint, scopes)),
		_ => Err(Error::Invalid("select an OAuth read-only MCP Tool".into())),
	}
}

async fn require_connection(
	access: &mut Access,
	id: Uuid,
	endpoint: &str,
	declared_scopes: Option<&[String]>,
) -> Result<()> {
	let mut query = Query::select();
	query
		.columns(
			[
				"subject",
				"resource",
				"scopes",
				"refresh_expires_at",
				"access_expires_at",
			]
			.map(Alias::new),
		)
		.from(Alias::new("oauth_connections"))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("state").eq("active"));
	let row = lock_order::queries::gateway_select_optional(
		&mut access.tx,
		query,
		GatewayLock::OauthConnection(id).late(),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let owner: String = row.try_get("subject")?;
	let access_until: Option<DateTime<Utc>> = row.try_get("access_expires_at")?;
	let refresh_until: Option<DateTime<Utc>> = row.try_get("refresh_expires_at")?;
	let granted_scopes: Vec<String> = row.try_get("scopes")?;
	let now = Utc::now();
	if owner != access.identity.subject {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if (access_until.is_some_and(|until| until <= now)
		&& refresh_until.is_some_and(|until| until <= now))
		|| declared_scopes
			.is_some_and(|scopes| granted_scopes.iter().any(|scope| !scopes.contains(scope)))
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let resource: String = row.try_get("resource")?;
	aidash_domain::oauth_connections::validate_destination(&resource, endpoint)?;
	Ok(())
}

pub(crate) async fn require_scope(access: &mut Access, scope: &ExternalScope) -> Result<()> {
	let entry =
		crate::apps::identity::services::catalog::entry(access, &scope.tool, "tool.invoke").await?;
	let (endpoint, scopes) = read_only_mcp(&entry)?;
	require_connection(access, scope.connection, &endpoint, scopes.as_deref()).await
}

pub(super) async fn source(
	lease: &mut Lease<'_>,
	thread: Uuid,
	key: &str,
	visibility: RunVisibility,
) -> Result<(Evidence, String)> {
	// Discover the invocation unlocked first so OauthConnections (730) is
	// locked before Invocations (3250), then lock and re-verify the row.
	let mut inv_query = Query::select();
	inv_query
		.columns(["run_id", "tool", "result", "connection_id"].map(Alias::new))
		.from(Alias::new("invocations"))
		.and_where(Expr::col("idempotency_key").eq(key))
		.and_where(Expr::col("status").eq("COMPLETED"))
		.and_where(Expr::col("connection_id").is_not_null());
	let discovered = native::query(&inv_query.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **lease.tx())
		.await?
		.ok_or_else(|| Error::Conflict("memory external source removed".into()))?;
	let run_id: Uuid = discovered.try_get("run_id")?;
	let alias: String = discovered.try_get("tool")?;
	let result: Value = discovered.try_get("result")?;
	if !citable_tool_result(&result) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let run: Run = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let binding = run
		.context
		.binding_snapshot
		.as_ref()
		.and_then(|snapshot| {
			snapshot.bindings.iter().find(|binding| {
				binding.definition.kind == "tool"
					&& binding.excluded_reason.is_none()
					&& binding.alias.as_deref() == Some(alias.as_str())
			})
		})
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let access = lease.require_access()?;
	if binding.identity.registry_deployment != access.node_id {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	visibility.require(Some(access), run.metadata()).await?;
	let (endpoint, scopes) = read_only_mcp(&binding.definition)?;
	let scope = ExternalScope {
		tool: EntityRef {
			id: binding.identity.id.clone(),
			version: binding.identity.version.clone(),
		},
		connection: discovered.try_get("connection_id")?,
	};
	require_connection(access, scope.connection, &endpoint, scopes.as_deref()).await?;
	let invocation = lock_order::queries::gateway_select_optional(
		lease.tx(),
		inv_query,
		GatewayLock::ExternalInvocation(key.to_owned()).late(),
	)
	.await?
	.ok_or_else(|| Error::Conflict("memory external source removed".into()))?;
	if invocation.try_get::<Uuid>("run_id")? != run_id
		|| invocation.try_get::<String>("tool")? != alias
		|| invocation.try_get::<Uuid>("connection_id")? != scope.connection
		|| invocation.try_get::<Value>("result")? != result
	{
		return Err(Error::Conflict("memory external source changed".into()));
	}
	let access = lease.require_access()?;
	let current =
		crate::apps::identity::services::catalog::entry(access, &scope.tool, "tool.invoke").await?;
	if current.config != binding.definition.config {
		return Err(Error::Conflict(
			"memory external Tool version changed".into(),
		));
	}
	let text = serde_json::to_string(&result)?;
	Ok((
		Evidence::ExternalCall {
			run_id,
			key: key.to_owned(),
			scope,
			digest: content_digest(&text),
		},
		text,
	))
}
