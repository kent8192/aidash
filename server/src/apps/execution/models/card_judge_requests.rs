//! Append-only handoff request for applying a Work Queue judgment through
//! the Card Writer (#2016 PR 8, ADR 0233).
//!
//! Workers only `INSERT` into this table (never locking `card_heads`). The
//! Card Writer validates all `matches_snapshot()` and `apply_judgment_once()`
//! preconditions under `CardHead::lock_ordered` and commits business state and
//! request completion atomically. Paid rows are retained with `applied_at`
//! after application; non-transient `failed_at` rows are retained for explicit
//! redelivery or Intervention routing (`intervention_routed_at`).
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "card_judge_requests")]
#[derive(Serialize, Deserialize)]
pub struct CardJudgeRequest {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// Routing hint for the Card Writer; intentionally has no FK to `card_heads`.
	#[field]
	pub card_id: Uuid,
	#[field]
	pub creator_run_id: Uuid,
	#[field(field_type = "text")]
	pub queue_name: String,
	#[field(field_type = "text")]
	pub item_id: String,
	#[field]
	pub item_task_id: Uuid,
	#[field]
	pub item_attempt_id: i32,
	#[field]
	pub judge_generation: i64,
	/// Deterministic non-NULL logical judgment identifier (set for both local
	/// no-receipt judgments and paid judgments).
	#[field(field_type = "text")]
	pub logical_judgment_id: String,
	/// Rises each time a judgment is handed over again in this row, so that a
	/// Card Writer holding an earlier one cannot settle a later one.
	#[field(default = 1)]
	pub delivery: i64,
	#[field(default = false)]
	pub is_paid: bool,
	#[field(null = true, field_type = "text")]
	pub receipt_key: Option<String>,
	#[field(null = true, field_type = "text")]
	pub receipt_identity: Option<String>,
	#[field(field_type = "text", default = "crash_or_contention_recovery")]
	pub retry_intent: String,
	#[field]
	pub snapshot_revision: i64,
	#[field(field_type = "text")]
	pub snapshot_phase: String,
	#[field(default = 0)]
	pub judge_round: i32,
	#[field(null = true, field_type = "text")]
	pub goal: Option<String>,
	/// Serialized `JudgeCandidate` snapshot re-validated under `CardHead::lock_ordered`.
	#[field]
	pub candidate_snapshot: Json<Value>,
	/// Serialized judgment decision/failure and optional evidence snapshot.
	#[field]
	pub payload: Json<Value>,
	/// Tries that met a temporary failure.
	#[field(default = 0)]
	pub attempts: i32,
	/// Tries that failed for a reason retrying cannot fix.
	#[field(default = 0)]
	pub failures: i32,
	#[field(null = true, field_type = "text")]
	pub last_error: Option<String>,
	/// Set when the Card Writer stopped automatic tries after `GIVE_UP_AFTER`.
	/// Paid rows are never dropped and route to explicit Intervention.
	#[field(null = true)]
	pub failed_at: Option<DateTime<Utc>>,
	/// Set when a paid judgment was applied and settled; the row stays as a
	/// permanent uniqueness/audit barrier. Unpaid local rows are removed on
	/// successful application so resumed local checks at generation 0 can run.
	#[field(null = true)]
	pub applied_at: Option<DateTime<Utc>>,
	/// Set once a failed paid row has been durably routed to explicit Intervention.
	#[field(null = true)]
	pub intervention_routed_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}
