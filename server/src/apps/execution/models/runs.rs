//! Persistent runs records.

use crate::Result;
use crate::apps::execution::services::states::ControlSource;
use crate::apps::execution::services::states::RunControl;
use crate::apps::execution::services::states::RunPhase;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Json, Model as ModelTrait, OrmExecutor, QueryRow};
use reinhardt::macros::Model;
use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Model, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[model_config(app_label = "execution", table_name = "task_executions")]
pub struct Run {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub task_id: uuid::Uuid,
	#[field]
	pub thread_id: uuid::Uuid,
	/// The Node that executes the Run.
	#[field(field_type = "text")]
	pub node: String,
	/// The address of the Node that owns the Task.
	#[field(field_type = "text")]
	pub home_node: String,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field(field_type = "text", max_length = 64)]
	pub phase: RunPhase,
	#[field(field_type = "text", max_length = 64)]
	pub control: RunControl,
	#[field]
	pub context: Json<Value>,
	#[field]
	pub pending: Json<Value>,
	/// OpenRouter id and immutable network policy, pinned before the first shell send.
	#[field(null = true)]
	pub provider_container: Option<Json<Value>>,
	#[field(default = 0)]
	pub step: i32,
	#[field(default = 0)]
	pub revision: i64,
	/// Why the Run waits, last tried again and ended (#1848): a
	/// `aidash_domain::run_state::RunCauses`.
	#[field(default = "{}")]
	pub causes: Json<Value>,
	/// The worker that holds the Run; its lease clock is in `run_leases`
	/// (#1847).
	#[field(null = true)]
	pub lease_owner: Option<uuid::Uuid>,
	/// Creation time; Runs predating this field use their last update at migration.
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(auto_now_add = true)]
	pub updated_at: DateTime<Utc>,
	#[field(default = 0)]
	pub observed_input_seq: i64,
	#[field(default = false)]
	pub ledger_worker_ready: bool,
	/// The Run's Retry Cycle. Each authorized manual retry of a semantic pause
	/// increments it, so native-memory model operations get a fresh retry
	/// ledger without changing their operation ID (ADR 0057).
	#[field(default = 0)]
	pub semantic_retry_cycle: i32,
	/// Counts control decisions only; worker progress does not change it, so a
	/// Safety Stop's expected revision stays current while the Run works.
	#[field(default = 0)]
	pub control_revision: i64,
	/// The kind of actor that last changed `control` (ADR 0101).
	#[field(field_type = "text", max_length = 64)]
	pub control_source: ControlSource,

	/// Local continuations retain their owning-Run FK; remote continuations live at Home.
	/// DDL exception: SchemaExpr cannot express JSON extraction and CASE yet.
	#[field(
		null = true,
		generated_sql = "
CASE
    WHEN ((context -> 'binding_snapshot'::text) -> 'remote'::text) = 'true'::jsonb THEN NULL::uuid
    WHEN ((((pending -> 'data'::text) ->> 'reason'::text) = ANY (ARRAY['human'::text, 'reconciliation'::text])) AND (jsonb_typeof(((pending -> 'data'::text) -> 'request_id'::text)) = 'string'::text) AND (((pending -> 'data'::text) ->> 'request_id'::text) ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'::text)) THEN (((pending -> 'data'::text) ->> 'request_id'::text))::uuid
    WHEN ((((pending -> 'data'::text) ->> 'reason'::text) = 'approval'::text) AND ((((pending -> 'data'::text) -> 'approval'::text) ->> 'source'::text) = 'home'::text) AND (jsonb_typeof((((pending -> 'data'::text) -> 'approval'::text) -> 'request_id'::text)) = 'string'::text) AND ((((pending -> 'data'::text) -> 'approval'::text) ->> 'request_id'::text) ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'::text)) THEN ((((pending -> 'data'::text) -> 'approval'::text) ->> 'request_id'::text))::uuid
    ELSE NULL::uuid
END",
		generated_stored = true
	)]
	pub pending_human_request_id: Option<uuid::Uuid>,
	/// Authority and Scratch Space recorded before a stdio session may start.
	#[field(null = true)]
	pub stdio_session: Option<Json<Value>>,
	/// Outside Versions recorded by this Run for its Task's Completion Message.
	#[field(null = true)]
	pub outside_versions: Option<Json<Value>>,
	/// Explicit wake classification maintained from the Run envelope (ADR 0257).
	#[field(field_type = "text", default = "immediate")]
	pub wake_kind: String,
	/// Earliest effective timer wake instant across `due()` deadlines (ADR 0257).
	#[field(null = true)]
	pub next_wake_at: Option<DateTime<Utc>>,
}

impl Run {
	pub fn run_causes(&self) -> aidash_domain::run_state::RunCauses {
		serde_json::from_value(self.causes.0.clone()).unwrap_or_default()
	}

	/// Whether the Run is paused with a Current Wait of `kind` (#1848).
	pub(crate) fn paused_for(&self, kind: aidash_domain::run_state::WaitKind) -> bool {
		self.control == RunControl::Paused
			&& self
				.run_causes()
				.current_wait
				.is_some_and(|wait| wait.kind == kind)
	}

	/// The Account suspension that still holds this Run. A person or a Safety
	/// Stop that pauses the Run afterwards takes its control over, and lifting
	/// the suspension must not undo that (ADR 0101, ADR 0132).
	pub(crate) fn suspension_epoch(&self) -> Option<u64> {
		(self.control == RunControl::Paused && self.control_source == ControlSource::System)
			.then(|| self.pending.0["recovery"]["account_suspension_epoch"].as_u64())
			.flatten()
	}

	fn waits_for_identity(&self) -> bool {
		self.paused_for(aidash_domain::run_state::WaitKind::IdentityStatus)
	}

	/// Which of `ids` are paused with a Current Wait of one of `kinds`. The
	/// ORM cannot filter inside `causes`, so the paused Runs are read and
	/// told apart here.
	pub(crate) async fn paused_waiting<E: OrmExecutor>(
		db: &mut E,
		ids: Vec<Uuid>,
		kinds: &[aidash_domain::run_state::WaitKind],
	) -> Result<std::collections::HashSet<Uuid>> {
		if ids.is_empty() {
			return Ok(Default::default());
		}
		Ok(Self::objects()
			.filter(Self::field_id().is_in(ids))
			.filter(Self::field_control().eq(RunControl::Paused))
			.all_with_db(db)
			.await?
			.into_iter()
			.filter(|run| kinds.iter().any(|kind| run.paused_for(*kind)))
			.map(|run| run.id)
			.collect())
	}

	pub(crate) async fn mark_identity_disabled(
		tx: &mut dyn TransactionExecutor,
		ids: Vec<Uuid>,
	) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("control").eq("PAUSED"))
			.order_by(Alias::new("id"), Order::Asc);
		let rows: Vec<Self> = lock_order::query_all_models(
			tx,
			LockResource::TaskExecutions,
			ids.into_iter().map(LockKey::Uuid).collect(),
			LockMode::NoKeyUpdate,
			None,
			query,
			Some("id"),
		)
		.await?;
		for row in rows.into_iter().filter(Self::waits_for_identity) {
			// A disabled identity does not come back by itself: a person decides.
			let mut causes = row.run_causes();
			causes.wait(
				aidash_domain::run_state::WaitKind::Person,
				"external identity disabled",
				None,
			);
			let causes = serde_json::to_value(causes)?;
			lock_order::execute_update_for_mode(
				tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(row.id)],
				LockMode::NoKeyUpdate,
				false,
				|update| {
					update
						.value_expr(Alias::new("causes"), Expr::value(causes))
						.and_where(Expr::col("id").eq(Expr::value(row.id)));
				},
			)
			.await?;
			crate::apps::execution::repositories::interventions::transition(
				tx,
				row.id,
				aidash_domain::intervention::Recovery::NeedsDecision(
					aidash_domain::intervention::Kind::IdentityDisabled,
				),
				"external identity disabled",
			)
			.await?
			.defer_to_sweep();
		}
		Ok(())
	}

	pub(crate) async fn resume_recovery(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		deployment: &str,
	) -> Result<aidash_domain::intervention::Recovery> {
		if self.phase != RunPhase::Waiting {
			return Ok(aidash_domain::intervention::Recovery::Automatic);
		}
		let (state, _) = aidash_domain::run_state::decode(
			aidash_domain::RunPhase::Waiting,
			self.pending.0.clone(),
		)?;
		crate::apps::execution::repositories::interventions::verify_wait_backing(
			tx,
			self.id,
			&state,
			aidash_domain::nodes::is_home(&self.home_node, deployment, &self.node),
		)
		.await?;
		Ok(aidash_domain::intervention::Recovery::waiting(&state))
	}

	/// Works in the transaction that checked the credential and the policy, so
	/// neither can end before the Run resumes.
	pub(crate) async fn resume_identity_pause(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		deployment: &str,
	) -> Result<bool> {
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("control").eq("PAUSED"));
		let row = lock_order::query_optional(
			&mut *tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			query,
			None,
		)
		.await?
		.map(|row| {
			serde_json::from_value::<Self>(QueryRow::from_backend_row(row.into_inner()).data)
		})
		.transpose()?;
		let Some(row) = row.filter(|row| {
			Self::waits_for_identity(row)
				&& !row
					.pending
					.0
					.pointer("/recovery/queue_hold_fenced")
					.and_then(serde_json::Value::as_bool)
					.unwrap_or(false)
		}) else {
			return Ok(false);
		};
		let mut causes = row.run_causes();
		causes.current_wait = None;
		let causes = serde_json::to_value(causes)?;
		let next_revision = row.revision + 1;
		let next_control_revision = row.control_revision + 1;
		let now = Utc::now();
		lock_order::execute_update_for_mode(
			&mut *tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(row.id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value(Alias::new("control"), "ACTIVE")
					.value(Alias::new("control_source"), "system")
					.value_expr(
						Alias::new("control_revision"),
						Expr::value(next_control_revision),
					)
					.value_expr(Alias::new("causes"), Expr::value(causes))
					.value_expr(Alias::new("revision"), Expr::value(next_revision))
					.value_expr(Alias::new("updated_at"), Expr::value(now))
					.and_where(Expr::col("id").eq(Expr::value(row.id)));
			},
		)
		.await?;
		let recovery = row.resume_recovery(tx, deployment).await?;
		crate::apps::execution::repositories::interventions::transition(tx, id, recovery, "")
			.await?
			.defer_to_sweep();
		Ok(true)
	}
}
