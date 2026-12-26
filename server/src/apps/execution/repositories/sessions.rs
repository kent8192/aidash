//! Session queries retain row locks, advisory locks and one caller transaction.
use crate::apps::execution::capabilities::{
	models::CoreExecutionScopes,
	serializers::contracts::Area as NativeArea,
	services::{references, skills, thread_lifecycle},
};
use crate::{
	Error as NativeError, Result as NativeResult,
	authorization::access::Access,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	domain::Task,
	store::Store,
};
use aidash_application::{Error, Result, ports::capabilities::sessions::SessionScope};
use aidash_domain::{
	capabilities::sessions::Area,
	policy::Resource,
	registry::{AgentConfig, EntityRef},
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) store: Option<&'a Store>,
	pub(crate) access: &'a mut Access,
}
impl Scope<'_> {
	fn store(&self) -> Result<&Store> {
		self.store
			.ok_or_else(|| Error::Internal("session repository scope invariant".into()))
	}
}
pub(crate) fn select(table: &str) -> reinhardt::query::SelectStatement {
	let mut query = Query::select();
	query.column(ColumnRef::Asterisk).from(Alias::new(table));

	query.to_owned()
}

/// Lock first, then read the current session in a fresh READ COMMITTED snapshot.
pub(crate) async fn locked_area(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	query: &reinhardt::query::SelectStatement,
	keys: Vec<LockKey>,
	mode: LockMode,
) -> NativeResult<Option<NativeArea>> {
	// One transaction may hand out several Tasks, each with its own area.
	let behavior = lock_order::late_in(&mut *tx, LockResource::CoreExecutionScopes, &keys).await?;
	let _ = lock_order::query_optional(
		&mut *tx,
		LockResource::CoreExecutionScopes,
		keys,
		mode,
		behavior,
		query.clone(),
		None,
	)
	.await?;
	crate::database::native::query_as(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut *tx)
		.await
}

/// Working area bound to a core run: `None` when the run is not a core run, `Some(None)`
/// when its area is absent from the caller's tenant.
pub(crate) async fn run_area(
	access: &mut Access,
	run: Uuid,
) -> NativeResult<Option<Option<NativeArea>>> {
	if let Some(area) = access.state_core_area(run) {
		return Ok(area);
	}
	let area_id: Option<Option<Uuid>> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("area_id"))
			.from(Alias::new("core_run_scopes"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let area_id = match area_id {
		None => return Ok(None),
		Some(None) => return Ok(Some(None)),
		Some(Some(area_id)) => area_id,
	};
	let area = crate::database::native::query_as(
		&select("core_execution_scopes")
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(area_id)))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&access.identity.tenant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	Ok(Some(area))
}
/// The Working Areas among `ids` in the caller's tenant, read together, each as
/// [`run_area`] reads one. The dashboard state preload reads its window's areas here.
pub(crate) async fn areas(access: &mut Access, ids: &[Uuid]) -> NativeResult<Vec<NativeArea>> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	crate::database::native::query_as(
		&select("core_execution_scopes")
			.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&access.identity.tenant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await
}
/// The row of the Area keyed by `(tenant, home, thread, agent, owner)`, created empty with
/// `constraints` when it does not exist and left as it is otherwise.
async fn ensure_area_row(
	access: &mut Access,
	home: &str,
	thread: Uuid,
	agent_id: &str,
	owner: &str,
	constraints: Value,
) -> NativeResult<NativeArea> {
	let new_area_id = Uuid::new_v4();
	let inserted = crate::database::native::query(
		// orm-query-exception: ON CONFLICT preserves the original Working Area and its constraints.
		&Query::insert()
			.into_table(Alias::new("core_execution_scopes"))
			.columns(
				[
					"id",
					"tenant",
					"home_node",
					"thread_id",
					"agent_id",
					"owner",
					"constraints",
				]
				.map(Alias::new),
			)
			.from_subquery(((1..=7).map(|i| Expr::cust(format!("${i}")))).fold(
				reinhardt::query::Query::select(),
				|mut select, expr| {
					select.expr(expr);
					select
				},
			))
			.on_conflict(
				OnConflict::columns(
					["tenant", "home_node", "thread_id", "agent_id", "owner"].map(Alias::new),
				)
				.do_nothing()
				.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.bind(new_area_id)
	.bind(&access.identity.tenant)
	.bind(home)
	.bind(thread)
	.bind(agent_id)
	.bind(owner)
	.bind(&constraints)
	.execute(&mut **access.tx)
	.await?
	.rows_affected();

	// The row is locked by its ID, as everywhere else, so that a later lock of the same
	// Area in this transaction is recognized as one it already holds (ADR 0256).
	let unavailable = || crate::Error::NotFound("area unavailable".into());
	let id = if inserted == 1 {
		new_area_id
	} else {
		// A concurrent winner may only be visible to the next statement.
		CoreExecutionScopes::objects()
			.filter(CoreExecutionScopes::field_tenant().eq(access.identity.tenant.as_str()))
			.filter(CoreExecutionScopes::field_thread_id().eq(thread))
			.filter(CoreExecutionScopes::field_agent_id().eq(agent_id))
			.filter(CoreExecutionScopes::field_home_node().eq(home))
			.filter(CoreExecutionScopes::field_owner().eq(owner))
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.ok_or_else(unavailable)?
			.id
	};
	locked_area(
		&mut **access.tx,
		&select("core_execution_scopes")
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_owned(),
		vec![LockKey::Uuid(id)],
		LockMode::Update,
	)
	.await?
	.ok_or_else(unavailable)
}
fn area_runs(area: &Area) -> reinhardt::query::SelectStatement {
	Query::select()
		.column(("q", "run_id"))
		.from_as(Alias::new("core_run_scopes"), Alias::new("q"))
		.join(
			reinhardt::query::JoinType::InnerJoin,
			reinhardt::query::TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
			Expr::col(("q", "run_id")).equals(("r", "id")),
		)
		.and_where(Expr::col(("q", "area_id")).eq(Expr::value(area.id)))
		.and_where(Expr::col(("q", "tenant")).eq(area.tenant.as_str()))
		.order_by(("r", "created_at"), Order::Desc)
		.order_by(("q", "run_id"), Order::Desc)
		.to_owned()
}

fn nonterminal_run() -> reinhardt::query::SimpleExpr {
	Expr::col(("r", "phase"))
		.is_not_in(["COMPLETED", "FAILED", "CANCELLED"])
		.and(Expr::col(("r", "control")).ne("CANCELLED"))
}

#[async_trait]
impl SessionScope for Scope<'_> {
	fn tenant(&self) -> &str {
		&self.access.identity.tenant
	}
	fn principal(&self) -> &str {
		&self.access.identity.subject
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn admission(&self) -> Result<bool> {
		Ok(self.store()?.capabilities.0.admission)
	}
	fn set_context(&mut self, context: Value) {
		self.access.context = context;
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn message(&mut self, thread: Uuid, id: Uuid) -> Result<()> {
		// A walk only rechecks what is already recorded. It hands nothing over, so
		// it needs the policy and not the record.
		if self.access.read_lookups.walking() {
			let readable = aidash_application::authorization::records::messages_readable(
				&mut crate::bootstrap::run_visibility_scope(self.access),
				thread,
				[id],
			)
			.await?;
			return if readable {
				Ok(())
			} else {
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))
			};
		}
		self.access
			.thread_record(thread, "message", id)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn agent(&mut self, reference: &EntityRef) -> Result<()> {
		crate::authorization::catalog::entry(self.access, reference, "agent.execute")
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn references(&mut self, ids: &[Uuid]) -> Result<()> {
		let usable = crate::apps::execution::capabilities::services::records::get_many(
			self.access,
			ids,
			"reference",
		)
		.await
		.map_err(aidash_application::Error::from)?
		.into_iter()
		.filter(|record| !matches!(record.state.as_str(), "revoked" | "expired"))
		.map(|record| record.id)
		.collect::<std::collections::BTreeSet<_>>();
		if ids.iter().all(|id| usable.contains(id)) {
			Ok(())
		} else {
			Err(aidash_application::Error::NotFound(
				"reference unavailable".into(),
			))
		}
	}
	async fn load(&mut self, id: Uuid) -> Result<Option<Area>> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			// Batched reads share the row so they run concurrently; writers still exclude them.
			let lock = if access.shared_area {
				LockMode::Share
			} else {
				LockMode::Update
			};
			let area: Option<NativeArea> = {
				let query_bind_1 = id;
				let query_bind_2 = &access.identity.tenant;
				locked_area(
					&mut **access.tx,
					&select("core_execution_scopes")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								),
							),
						)
						.to_owned(),
					vec![LockKey::Uuid(query_bind_1)],
					lock,
				)
				.await?
			};
			Ok(area)
		}
		.await;
		result
			.map(|value| value.map(Into::into))
			.map_err(Into::into)
	}
	async fn run_binding(&mut self, run_id: Uuid) -> Result<Option<Uuid>> {
		crate::database::native::query_scalar::<Option<Uuid>>(
			&Query::select()
				.column("area_id")
				.from("core_run_scopes")
				.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
				.and_where(Expr::col("tenant").eq(self.access.identity.tenant.as_str()))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
		.await
		.map(Option::flatten)
		.map_err(Into::into)
	}
	async fn context_area(&mut self, run_id: Uuid) -> Result<Option<Area>> {
		run_area(self.access, run_id)
			.await
			.map(|area| area.flatten().map(Into::into))
			.map_err(Into::into)
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let task: Task = {
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&select("tasks")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&mut **access.tx)
				.await?
			};
			Ok(task)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn parent_areas(&mut self, id: Uuid) -> Result<Vec<Area>> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let areas: Vec<NativeArea> = {
				let query_bind_1 = id;
				crate::database::native::query_as(
					&select("core_execution_scopes")
						.and_where(
							Expr::col(Alias::new("id")).in_subquery(
								Query::select()
									.column(Alias::new("area_id"))
									.from(Alias::new("core_run_scopes"))
									.and_where(
										Expr::col(Alias::new("run_id")).in_subquery(
											Query::select()
												.column(Alias::new("id"))
												.from(Alias::new("task_executions"))
												.and_where(
													Expr::col(Alias::new("task_id"))
														.eq(Expr::value(query_bind_1.to_owned())),
												)
												.and_where(
													Expr::col(Alias::new("phase")).is_not_in([
														"COMPLETED",
														"FAILED",
														"CANCELLED",
													]),
												)
												.to_owned(),
										),
									)
									.to_owned(),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["area_id"])
				.fetch_all(&mut **access.tx)
				.await?
			};
			Ok(areas)
		}
		.await;
		result
			.map(|rows| rows.into_iter().map(Into::into).collect())
			.map_err(Into::into)
	}
	async fn lock_thread(&mut self, thread: Uuid) -> Result<()> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			// Thread deletion takes this row lock before writing its tombstone.
			crate::apps::workspaces::models::Thread::hold_existing(&mut access.tx, thread).await?;
			thread_lifecycle::visible(&mut access.tx, thread).await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn ensure_area(&mut self, task: &Task, agent_id: &str) -> Result<Area> {
		let result: NativeResult<_> = async {
			let store = self
				.store
				.ok_or_else(|| NativeError::Invalid("session repository scope invariant".into()))?;
			let access = &mut *self.access;
			let home = store
				.deployment
				.node(access.thread_node(task.thread_id).await?)
				.to_string();
			let owner = access.identity.subject.clone();
			ensure_area_row(
				access,
				&home,
				task.thread_id,
				agent_id,
				&owner,
				serde_json::json!([]),
			)
			.await
		}
		.await;
		result.map(Into::into).map_err(Into::into)
	}
	async fn ensure_remote_area(
		&mut self,
		run: &aidash_domain::RunMetadata,
		owner: &str,
	) -> Result<Area> {
		let result: NativeResult<_> = ensure_area_row(
			self.access,
			&run.home_node,
			run.thread_id,
			&run.agent_id,
			owner,
			serde_json::json!([
				aidash_domain::capabilities::sessions::remote_home_constraint(&run.home_node)
			]),
		)
		.await;
		result.map(Into::into).map_err(Into::into)
	}
	async fn initialized(&mut self, run_id: Uuid) -> Result<Option<bool>> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let initialized = {
				let query_bind_1 = run_id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("initialized"))
						.from(Alias::new("core_runs"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
			};
			Ok(initialized)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn initialized_locked(&mut self, run_id: Uuid) -> Result<bool> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let initialized = {
				let query_bind_1 = run_id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("initialized"))
						.from(Alias::new("core_runs"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **access.tx)
				.await?
			};
			Ok(initialized)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn mark_initialized(&mut self, run_id: Uuid) -> Result<()> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			{
				let query_bind_1 = run_id;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("core_runs"))
						.value(Alias::new("initialized"), true)
						.and_where(
							Expr::col(Alias::new("run_id"))
								.eq(Expr::value(query_bind_1.to_owned())),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn pin(&mut self, run_id: Uuid, area: &mut Area, config: &AgentConfig) -> Result<()> {
		super::node_cancellations::require_area_open(&mut **self.access.tx, area.id).await?;
		let store = self
			.store
			.ok_or_else(|| Error::Internal("session repository scope invariant".into()))?;
		let native: NativeArea = area.clone().into();
		let result: NativeResult<()> = async {
			references::require_bound(store, self.access, config).await?;
			skills::pin(store, self.access, run_id, &native, config).await
		}
		.await;
		result.map_err(Into::into)
	}
	async fn bind(&mut self, run_id: Uuid, area: &Area, initialized: bool) -> Result<()> {
		super::node_cancellations::require_area_open(&mut **self.access.tx, area.id).await?;
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			// A Run owns this binding; the Area's lifetime is separate. Keep the
			// former same-Tenant existence guarantee at insertion under KeyShare.
			let source = lock_order::query_optional(
				&mut **access.tx,
				LockResource::CoreExecutionScopes,
				vec![LockKey::Uuid(area.id)],
				LockMode::KeyShare,
				None,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_execution_scopes"))
					.and_where(Expr::col("id").eq(Expr::value(area.id)))
					.and_where(Expr::col("tenant").eq(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run_id,
					)))
					.to_owned(),
				None,
			)
			.await?;
			if source.is_none() {
				return Err(NativeError::NotFound("area".into()));
			}

			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("core_runs"))
					.columns(["run_id", "scope_subject", "initialized", "tenant"].map(Alias::new))
					.from_subquery(
						Query::select()
							.expr(Expr::value(run_id))
							.expr(Expr::value(area.owner.as_str()))
							.expr(Expr::value(initialized))
							.expr(crate::database::scope::tenant_of(
								"task_executions",
								"id",
								run_id,
							))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **access.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn active_run(&mut self, area: &Area) -> Result<Option<Uuid>> {
		crate::database::native::query_scalar(
			&area_runs(area)
				.and_where(nonterminal_run())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
		.await
		.map_err(Into::into)
	}
	async fn last(&mut self, area: &Area) -> Result<Option<(Uuid, String)>> {
		crate::database::native::query_as(
			&area_runs(area)
				.column(("r", "agent_version"))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["run_id", "agent_version"])
		.fetch_optional(&mut **self.access.tx)
		.await
		.map_err(Into::into)
	}
	async fn previous(&mut self, key: Uuid) -> Result<Option<(String, Value)>> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let lock = format!(
				"core:{}:{}:{key}",
				access.identity.tenant, access.identity.subject
			);
			// An approval decision locks its record first (ADR 0256).
			lock_order::queries::advisory_xact_late(
				&mut **access.tx,
				LockResource::AdvisorySession,
				LockKey::Text(lock.clone()),
				vec![SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtextextended"),
					vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
				)],
			)
			.await?;
			let previous = request(access, key).await?;
			Ok(previous)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn cache(&mut self, key: Uuid, digest: &str, result: &Value) -> Result<()> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("core_requests"))
					.columns(["tenant", "principal", "key", "digest", "result"].map(Alias::new))
					.from_subquery(((1..=5).map(|i| Expr::cust(format!("${i}")))).fold(
						reinhardt::query::Query::select(),
						|mut select, expr| {
							select.expr(expr);
							select
						},
					))
					.to_string(PostgresQueryBuilder),
			)
			.bind(&access.identity.tenant)
			.bind(&access.identity.subject)
			.bind(key)
			.bind(digest)
			.bind(result)
			.execute(&mut **access.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		self.store
			.ok_or_else(|| Error::Internal("session repository scope invariant".into()))?
			.event(&mut self.access.tx, Some(thread), kind, data)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}

/// The digest and result kept under `key` for this caller.
async fn request(access: &mut Access, key: Uuid) -> NativeResult<Option<(String, Value)>> {
	crate::database::native::query_as(
		&Query::select()
			.columns(["digest", "result"].map(Alias::new))
			.from(Alias::new("core_requests"))
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(access.identity.tenant.to_owned()).into()],
					),
				),
			)
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("principal"))).eq(
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(access.identity.subject.to_owned()).into()],
					),
				),
			)
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("key"))).eq(
					SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(key).into()]),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "result"])
	.fetch_optional(&mut **access.tx)
	.await
}

/// The result kept under `key`, read without the key's lock. The lock is ordered after the rows
/// a write's admission takes, so a replay that answers before admission does not hold it.
pub(crate) async fn recorded(access: &mut Access, key: Uuid) -> NativeResult<Option<Value>> {
	Ok(request(access, key).await?.map(|(_, result)| result))
}

#[cfg(test)]
mod tests;
