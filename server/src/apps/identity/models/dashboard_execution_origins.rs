//! Persistent dashboard_execution_origins records.

use super::AuthorizationExecution;
use crate::Result;
use crate::apps::execution::models::Run;
use crate::apps::execution::services::states::RunControl;
use crate::apps::identity::models::DashboardMapping;
use crate::authorization::identity::SubjectIdentity;
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, OrmExecutor, QuerySet};
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

type StoredOriginBinding = (String, Uuid, Uuid, Option<Uuid>, Option<i64>, Option<i64>);

#[model(app_label = "identity", table_name = "dashboard_execution_origins")]
#[derive(Serialize, Deserialize)]
pub struct DashboardExecutionOrigin {
	#[field(primary_key = true)]
	pub run_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		db_constraint = "dashboard_execution_origins_identity_id_fkey",
		db_index = false
	)]
	pub identity: ForeignKeyField<crate::apps::identity::models::DashboardIdentity>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "dashboard_execution_origins_mapping_id_fkey",
		db_index = false
	)]
	pub mapping: ForeignKeyField<crate::apps::identity::models::DashboardMapping>,
	#[field(null = true)]
	pub account_id: Option<Uuid>,
	#[field(null = true)]
	pub suspension_epoch: Option<i64>,
	#[field(null = true)]
	pub source_disable_epoch: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub suspension_resume_refusal: Option<String>,
}

pub(crate) struct Resume {
	run: Uuid,
	mapping: Uuid,
	bound: aidash_domain::accounts::DurableOrigin,
	fresh: aidash_domain::accounts::DurableOrigin,
	revision: i64,
}
impl Resume {
	pub(crate) fn matches(&self, epoch: u64, revision: i64) -> bool {
		self.revision == revision && self.fresh.suspension_epoch == Some(epoch)
	}
}
impl DashboardExecutionOrigin {
	fn legacy_runs() -> reinhardt::query::SelectStatement {
		Query::select()
			.column((Alias::new("e"), Alias::new("run_id")))
			.from_as(Alias::new("authorization_execution"), Alias::new("e"))
			.join(
				reinhardt::query::JoinType::InnerJoin,
				reinhardt::query::TableRef::table_alias(
					Alias::new("authorization_credentials"),
					Alias::new("c"),
				),
				Expr::col((Alias::new("e"), Alias::new("credential_id")))
					.equals((Alias::new("c"), Alias::new("id"))),
			)
			.join(
				reinhardt::query::JoinType::InnerJoin,
				reinhardt::query::TableRef::table_alias(
					Alias::new("dashboard_mappings"),
					Alias::new("m"),
				),
				reinhardt::query::Condition::any()
					.add(
						Expr::col((Alias::new("m"), Alias::new("credential_id")))
							.equals((Alias::new("c"), Alias::new("id"))),
					)
					.add(
						Expr::col((Alias::new("m"), Alias::new("id")))
							.equals((Alias::new("c"), Alias::new("mapping_id"))),
					),
			)
			.and_where(
				Expr::col((Alias::new("e"), Alias::new("tenant")))
					.equals((Alias::new("m"), Alias::new("tenant"))),
			)
			.and_where(
				Expr::col((Alias::new("e"), Alias::new("root_subject")))
					.equals((Alias::new("m"), Alias::new("subject"))),
			)
			.and_where(
				Expr::col((Alias::new("e"), Alias::new("run_id"))).not_in_subquery(
					Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("dashboard_execution_origins"))
						.to_owned(),
				),
			)
			.to_owned()
	}

	// A normal boundary can resume unfinished work for the acting subject.
	// Filter before materializing either the saved or the legacy bindings.
	fn unfinished(tenant: &str) -> reinhardt::query::SelectStatement {
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.to_owned()
	}

	pub(crate) async fn candidate_ids(
		db: &mut dyn TransactionExecutor,
		tenant: &str,
		subject: &str,
	) -> Result<Vec<Uuid>> {
		// orm-query-exception: Supply the actor mapping IDs as an IN subquery of the unfinished origin query.
		let mappings = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("dashboard_mappings"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("subject").eq(Expr::value(subject)))
			.to_owned();
		let query = Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("dashboard_execution_origins"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("mapping_id").in_subquery(mappings))
			.and_where(Expr::col("run_id").in_subquery(Self::unfinished(tenant)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query_scalar(&query)
			.scalar_all(db)
			.await
	}

	/// A named Run may already be terminal (e.g. the creator of a queue).
	/// Only other live Runs on its Card can receive a delivery. Resolve the
	/// Card before locking, including a nested Thread or a handed-off Task.
	pub(crate) async fn coordination_ids(
		db: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		root: Option<Uuid>,
	) -> Result<Vec<Uuid>> {
		use crate::database::native::query_scalar;
		let mut cards = vec![];
		if let Some(root) = root {
			cards.push(root);
		}
		let location = Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "node_handoff_card_id")).into(),
				Expr::col(("threads", "card_thread_id")).into(),
				Expr::col(("task_executions", "thread_id")).into(),
			]))
			.from("task_executions")
			.left_join(
				"tasks",
				Expr::col(("tasks", "id")).equals(("task_executions", "task_id")),
			)
			.left_join(
				"threads",
				Expr::col(("threads", "id")).equals(("task_executions", "thread_id")),
			)
			.and_where(Expr::col(("task_executions", "tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder);
		if let Some(card) = query_scalar::<Uuid>(&location)
			.scalar_optional(&mut *db)
			.await?
		{
			cards.push(card);
		}
		let mut ids = vec![run];
		if cards.is_empty() {
			return Ok(ids);
		}
		// orm-query-exception: Nested Threads form a subquery of the recipient Run selection.
		let nested = Query::select()
			.column(Alias::new("id"))
			.from("threads")
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("card_thread_id").is_in(cards.iter().copied().map(Expr::value)))
			.to_owned();
		// orm-query-exception: Include Tasks handed off from these Cards in the same selection.
		let handed = Query::select()
			.column(Alias::new("id"))
			.from("tasks")
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(
				Expr::col("node_handoff_card_id").is_in(cards.iter().copied().map(Expr::value)),
			)
			.to_owned();
		let recipients = Self::unfinished(tenant)
			.and_where(Expr::col("id").ne(Expr::value(run)))
			.and_where(
				Expr::col("thread_id")
					.is_in(cards.into_iter().map(Expr::value))
					.or(Expr::col("thread_id").in_subquery(nested))
					.or(Expr::col("task_id").in_subquery(handed)),
			)
			.to_string(PostgresQueryBuilder);
		ids.extend(query_scalar::<Uuid>(&recipients).scalar_all(db).await?);
		Ok(ids)
	}

	/// Read only real legacy grants. Do not probe missing epochs for unrelated identities.
	pub(crate) async fn legacy_bindings(
		db: &mut dyn TransactionExecutor,
		tenant: &str,
		subject: &str,
		runs: Option<&[Uuid]>,
	) -> Result<Vec<(Uuid, Uuid, Uuid)>> {
		let mut query = Self::legacy_runs();
		query
			.column((Alias::new("m"), Alias::new("id")))
			.column((Alias::new("m"), Alias::new("identity_id")))
			.and_where(Expr::col((Alias::new("e"), Alias::new("tenant"))).eq(Expr::value(tenant)));
		if let Some(ids) = runs {
			query.and_where(
				Expr::col((Alias::new("e"), Alias::new("run_id")))
					.is_in(ids.iter().copied().map(Expr::value)),
			);
		} else {
			query
				.and_where(
					Expr::col((Alias::new("e"), Alias::new("root_subject")))
						.eq(Expr::value(subject)),
				)
				.and_where(
					Expr::col((Alias::new("e"), Alias::new("run_id")))
						.in_subquery(Self::unfinished(tenant)),
				);
		}
		crate::database::native::query_as(&query.to_string(PostgresQueryBuilder))
			.columns(&["run_id", "id", "identity_id"])
			.fetch_all(db)
			.await
	}

	/// A product-local retirement must survive restoring local eligibility even
	/// when the shared authority never observed that local policy withdrawal.
	pub(crate) async fn pause_local_retirement(
		db: &mut dyn TransactionExecutor,
		identity: Uuid,
	) -> Result<()> {
		let saved = Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("dashboard_execution_origins"))
			.and_where(Expr::col("identity_id").eq(Expr::value(identity)))
			.to_owned();
		let legacy = Self::legacy_runs()
			.and_where(
				Expr::col((Alias::new("m"), Alias::new("identity_id"))).eq(Expr::value(identity)),
			)
			.to_owned();
		// This is an upgraded control-plane write, including when a legacy
		// worker's lease is fenced by the input ledger. Keep the lease so an
		// already-admitted short operation may finish; the next boundary sees
		// PAUSED, and its stale Run revision cannot overwrite this stop.
		Run::worker_context(db).await?;
		let current_wait = serde_json::to_value(aidash_domain::run_state::CurrentWait {
			kind: aidash_domain::run_state::WaitKind::Person,
			detail: "external identity disabled".to_owned(),
		})?;
		let paused = crate::database::lock_order::execute_ordered_update_ids(
			db,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockMode::Update,
			|runs| {
				runs.and_where(
					reinhardt::query::Condition::any()
						.add(Expr::col("id").in_subquery(saved))
						.add(Expr::col("id").in_subquery(legacy)),
				)
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.and_where(Expr::col("control").eq("ACTIVE"));
			},
			|update| {
				update
					.value(Alias::new("control"), "PAUSED")
					.value(Alias::new("control_source"), "system")
					// A disabled identity does not come back by itself: a person decides (#1848).
					.value_expr(
						Alias::new("causes"),
						reinhardt::query::SimpleExpr::CustomWithExpr(
							"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".to_owned(),
							vec![Expr::value(current_wait).into()],
						),
					)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.value_expr(
						Alias::new("control_revision"),
						Expr::col("control_revision").add(Expr::value(1_i64)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp());
			},
		)
		.await?;
		let mut wakes =
			crate::apps::execution::repositories::interventions::PostCommitWakes::empty();
		for id in paused {
			wakes.extend(
				crate::apps::execution::repositories::interventions::transition(
					db,
					id,
					aidash_domain::intervention::Recovery::NeedsDecision(
						aidash_domain::intervention::Kind::IdentityDisabled,
					),
					"external identity disabled",
				)
				.await?,
			);
		}
		// Admin retirement commits inside a transaction executor without a Store
		// handle; Card Writer's 5-second sweep delivers these durable requests.
		wakes.defer_to_sweep();
		Ok(())
	}

	async fn saved_or_legacy(
		db: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Option<(Self, bool)>> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		let resource = LockResource::DashboardExecutionOrigins;
		let keys = vec![LockKey::Uuid(run)];
		let behavior = lock_order::late_in(db, resource, &keys).await?;
		let columns = [
			"tenant",
			"identity_id",
			"mapping_id",
			"account_id",
			"suspension_epoch",
			"source_disable_epoch",
		];
		// orm-query-exception: hold the exact stored epoch until the operation ends.
		let query = Query::select()
			.columns(columns.map(Alias::new))
			.from(Alias::new("dashboard_execution_origins"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned();
		let saved: Option<StoredOriginBinding> = lock_order::queries::query_optional_columns(
			db,
			resource,
			keys,
			LockMode::Share,
			behavior,
			query,
			&columns,
		)
		.await?;
		if let Some((
			tenant,
			identity,
			mapping,
			account_id,
			suspension_epoch,
			source_disable_epoch,
		)) = saved
		{
			return Ok(Some((
				Self::build()
					.run_id(run)
					.tenant(tenant)
					.identity(identity)
					.mapping(mapping)
					.account_id(account_id)
					.suspension_epoch(suspension_epoch)
					.source_disable_epoch(source_disable_epoch)
					.suspension_resume_refusal(None)
					.finish(),
				true,
			)));
		}
		// Before common-auth, user-issued credentials could retain a Mapping
		// without a separate dashboard origin row. Reconstruct provenance, but
		// never silently assign today's suspension epoch to that old work.
		let query = Query::select()
			.columns(["tenant", "root_subject", "credential_id"].map(Alias::new))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder);
		let grant: Option<(String, String, Uuid)> = crate::database::native::query_as(&query)
			.columns(&["tenant", "root_subject", "credential_id"])
			.fetch_optional(&mut *db)
			.await?;
		let Some((tenant, subject, credential)) = grant else {
			return Ok(None);
		};
		let query = Query::select()
			.columns(["id", "identity_id", "tenant", "subject"].map(Alias::new))
			.from(Alias::new("dashboard_mappings"))
			.and_where(
				reinhardt::query::Condition::any()
					.add(Expr::col("credential_id").eq(Expr::value(credential)))
					.add(
						Expr::col("id").in_subquery(
							Query::select()
								.column(Alias::new("mapping_id"))
								.from(Alias::new("authorization_credentials"))
								.and_where(Expr::col("id").eq(Expr::value(credential)))
								.to_owned(),
						),
					),
			)
			.to_string(PostgresQueryBuilder);
		let mapping: Option<(Uuid, Uuid, String, String)> =
			crate::database::native::query_as(&query)
				.columns(&["id", "identity_id", "tenant", "subject"])
				.fetch_optional(&mut *db)
				.await?;
		let Some((mapping, identity, mapping_tenant, mapping_subject)) = mapping else {
			return Ok(None);
		};
		if tenant != mapping_tenant || subject != mapping_subject {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(Some((
			Self::build()
				.run_id(run)
				.tenant(tenant)
				.identity(identity)
				.mapping(mapping)
				.account_id(None)
				.suspension_epoch(None)
				.source_disable_epoch(None)
				.suspension_resume_refusal(None)
				.finish(),
			false,
		)))
	}
	/// Every worker boundary retains its original common-account suspension
	/// epoch. A completed suspension cannot disappear behind a later restore.
	pub(crate) fn bound(&self) -> Result<aidash_domain::accounts::DurableOrigin> {
		let epoch = |value: Option<i64>| {
			value.map(u64::try_from).transpose().map_err(|_| {
				crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			})
		};
		Ok(aidash_domain::accounts::DurableOrigin {
			identity_id: self.identity_id(),
			account_id: self.account_id,
			suspension_epoch: epoch(self.suspension_epoch)?,
			source_disable_epoch: epoch(self.source_disable_epoch)?,
		})
	}
	pub(crate) async fn require_current(
		tx: &mut crate::database::native::Transaction,
		run: Uuid,
	) -> Result<()> {
		if !tx
			.pool()
			.dashboard_policy()
			.is_some_and(|p| p.authority.is_some())
		{
			return Ok(());
		}
		let checks = tx.origins.clone();
		let Some((origin, saved)) = Self::saved_or_legacy(&mut **tx, run).await? else {
			if checks.is_some_and(|c| c.has_origin(run)) {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			return Ok(());
		};
		checks
			.ok_or(crate::Error::IdentityStatusUnavailable)?
			.current(&origin, saved)
	}

	pub(crate) async fn renew_manual(
		db: &mut dyn TransactionExecutor,
		run: Uuid,
		identity: &SubjectIdentity,
		policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
		checks: Option<&crate::authorization::identity::OriginChecks>,
		renewal: Option<Result<aidash_domain::accounts::DurableOrigin>>,
	) -> Result<()> {
		if policy.is_none_or(|policy| policy.authority.is_none()) {
			return Ok(());
		}
		let checks = checks.ok_or(crate::Error::IdentityStatusUnavailable)?;
		let Some((mut origin, saved)) = Self::saved_or_legacy(db, run).await? else {
			if checks.has_origin(run) {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			return Ok(());
		};
		checks.unchanged(&origin, saved)?;
		// Manual recovery cannot change to another linked identity, or use a
		// durable bearer credential in place of post-suspension interactive login.
		let session = identity
			.http_session
			.as_ref()
			.ok_or(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			))?;
		if session.identity_id != origin.identity_id() {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let binding = renewal.ok_or(crate::Error::Unauthorized)??;
		if binding.identity_id != session.identity_id {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let previous = origin.bound()?;
		if previous
			.account_id
			.is_some_and(|id| Some(id) != binding.account_id)
			|| previous.suspension_epoch > binding.suspension_epoch
			|| previous.source_disable_epoch > binding.source_disable_epoch
		{
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		origin.account_id = binding.account_id;
		origin.suspension_epoch = binding
			.suspension_epoch
			.map(i64::try_from)
			.transpose()
			.map_err(|_| crate::Error::IdentityStatusUnavailable)?;
		origin.source_disable_epoch = binding
			.source_disable_epoch
			.map(i64::try_from)
			.transpose()
			.map_err(|_| crate::Error::IdentityStatusUnavailable)?;
		let query = if saved {
			Query::update()
				.table(Alias::new("dashboard_execution_origins"))
				.value(Alias::new("account_id"), origin.account_id)
				.value(Alias::new("suspension_epoch"), origin.suspension_epoch)
				.value(
					Alias::new("source_disable_epoch"),
					origin.source_disable_epoch,
				)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder)
		} else {
			Query::insert()
				.into_table(Alias::new("dashboard_execution_origins"))
				.columns(
					[
						"run_id",
						"tenant",
						"identity_id",
						"mapping_id",
						"account_id",
						"suspension_epoch",
						"source_disable_epoch",
					]
					.map(Alias::new),
				)
				.values_panic([
					reinhardt::query::IntoValue::into_value(run),
					origin.tenant.clone().into(),
					origin.identity_id().into(),
					origin.mapping_id().into(),
					reinhardt::query::IntoValue::into_value(origin.account_id),
					reinhardt::query::IntoValue::into_value(origin.suspension_epoch),
					reinhardt::query::IntoValue::into_value(origin.source_disable_epoch),
				])
				.to_string(PostgresQueryBuilder)
		};
		crate::database::native::query(&query).execute(db).await?;
		Ok(())
	}
	pub(crate) async fn status_waiting<E: OrmExecutor>(
		db: &mut E,
		identity: Uuid,
	) -> Result<Vec<Uuid>> {
		let paused: Vec<Uuid> = Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter_in_subquery("run_id", |runs: QuerySet<Run>| {
				runs.filter(Run::field_control().eq(RunControl::Paused))
					.values(&["id"])
			})?
			.all_with_db(db)
			.await?
			.into_iter()
			.map(|row| row.run_id())
			.collect();
		let waiting = Run::paused_waiting(
			db,
			paused.clone(),
			&[
				aidash_domain::run_state::WaitKind::IdentityStatus,
				aidash_domain::run_state::WaitKind::AccountSuspended,
			],
		)
		.await?;
		Ok(paused
			.into_iter()
			.filter(|run| waiting.contains(run))
			.collect())
	}

	/// Read and dispose of the pause before asking about the administrator's decision.
	pub(crate) async fn prepare_resume(
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		scope: &aidash_application::tenancy::TenancyScope,
		run: Uuid,
		identity: Uuid,
	) -> Result<Option<Resume>> {
		let Some(authority) = pool.dashboard_policy().and_then(|p| p.authority) else {
			return Ok(None);
		};
		let preview = pool
			.atomic_with(outside, scope, async |db| {
				let Some(paused) = Run::objects()
					.filter(Run::field_id().eq(run))
					.filter(Run::field_control().eq(RunControl::Paused))
					.all_with_db(db)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				let Some(epoch) = paused.pending.0["recovery"]["account_suspension_epoch"].as_u64()
				else {
					return Ok(None);
				};
				let Some(row) = Self::objects()
					.filter(Self::field_run_id().eq(run))
					.filter(Self::field_identity_id().eq(identity))
					.all_with_db(db)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				Ok(Some((
					row.mapping_id(),
					row.bound()?,
					epoch,
					paused.revision,
				)))
			})
			.await?;
		let Some((mapping, bound, epoch, revision)) = preview else {
			return Ok(None);
		};
		let Some(fresh) = outside
			.exclusive(async || authority.resume_suspended_origin(&bound, epoch).await)
			.await?
		else {
			return Ok(None);
		};
		if fresh.identity_id != bound.identity_id
			|| fresh.suspension_epoch != Some(epoch)
			|| bound
				.account_id
				.is_some_and(|id| Some(id) != fresh.account_id)
			|| fresh.source_disable_epoch.unwrap_or(0) != bound.source_disable_epoch.unwrap_or(0)
		{
			return Ok(None);
		}
		Ok(Some(Resume {
			mapping,
			bound,
			fresh,
			revision,
			run,
		}))
	}
	/// Claim the audit of a changed automatic resume refusal. The caller holds
	/// the paused Run and commits this change with the authorization decisions.
	pub(crate) async fn record_suspension_resume_refusal(
		db: &mut dyn TransactionExecutor,
		run: Uuid,
		refusal: &str,
	) -> Result<bool> {
		let column = "suspension_resume_refusal";
		let query = Query::update()
			.table(Alias::new("dashboard_execution_origins"))
			.value(Alias::new(column), refusal)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.cond_where(
				reinhardt::query::Condition::any()
					.add(Expr::col(column).is_null())
					.add(Expr::col(column).ne(refusal)),
			)
			.to_string(PostgresQueryBuilder);
		Ok(crate::database::native::query(&query)
			.execute(db)
			.await?
			.rows_affected()
			> 0)
	}

	/// Called only while the paused Run is locked and its original local authority
	/// is held. The authority validates the administrator's exact epoch choice.
	pub(crate) async fn rebind_suspended(
		db: &mut dyn TransactionExecutor,
		run: Uuid,
		checked: &Resume,
	) -> Result<bool> {
		let Some((row, true)) = Self::saved_or_legacy(db, run).await? else {
			return Ok(false);
		};
		if checked.run != run
			|| checked.mapping != row.mapping_id()
			|| checked.bound != row.bound()?
		{
			return Ok(false);
		}
		let fresh = &checked.fresh;
		let suspension_epoch = fresh
			.suspension_epoch
			.map(i64::try_from)
			.transpose()
			.map_err(|_| {
				crate::Error::Internal(
					"a suspension epoch of this Run's origin does not fit its column".into(),
				)
			})?;
		let source_epoch = fresh
			.source_disable_epoch
			.map(i64::try_from)
			.transpose()
			.map_err(|_| {
				crate::Error::Internal(
					"a suspension epoch of this Run's origin does not fit its column".into(),
				)
			})?;
		let query = Query::update()
			.table(Alias::new("dashboard_execution_origins"))
			.value(Alias::new("account_id"), fresh.account_id)
			.value(Alias::new("suspension_epoch"), suspension_epoch)
			.value(Alias::new("source_disable_epoch"), source_epoch)
			.value(Alias::new("suspension_resume_refusal"), None::<String>)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query).execute(db).await?;
		Ok(true)
	}

	pub(crate) async fn original_subject<E: OrmExecutor>(
		db: &mut E,
		identity: Uuid,
		run: Uuid,
	) -> Result<Option<SubjectIdentity>> {
		let origin = Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter(Self::field_run_id().eq(run))
			.all_with_db(db)
			.await?
			.pop();
		let Some(origin) = origin else {
			return Ok(None);
		};
		let Some(mapping) = DashboardMapping::find(db, origin.mapping_id()).await? else {
			return Ok(None);
		};
		let original = AuthorizationExecution::objects()
			.filter(AuthorizationExecution::field_run_id().eq(run))
			.all_with_db(db)
			.await?
			.pop();
		let Some(original) = original else {
			return Ok(None);
		};
		if original.tenant != mapping.tenant || original.root_subject != mapping.subject {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(Some(SubjectIdentity {
			http_session: None,
			credential_id: original.credential_id(),
			tenant: mapping.tenant,
			subject: mapping.subject,
		}))
	}
}

#[cfg(test)]
#[path = "../tests/common_origin_epochs.rs"]
mod tests;
