//! A finishing Run's request to have its Card's held work settled (#1847,
//! ADR 0222).
//!
//! A Run that held Card work no longer settles it in its own transaction,
//! where any busy teammate failed the whole completion. It leaves one
//! request and waits (Settle Wait). The Card Writer handles a Card's
//! requests in arrival order, one per transaction: it ends the Task and the
//! Run and settles the held work in the same commit, as ADR 0216 requires.
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "settle_requests")]
#[derive(Serialize, Deserialize)]
pub struct SettleRequest {
	/// The Run in Settle Wait. A Run ends once, so it keys the request.
	#[field(primary_key = true)]
	pub run_id: Uuid,
	/// Matches `WaitingState::Settle { request_id, .. }` on the Run row (ADR 0227 §1).
	#[field]
	pub request_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Card whose writer settles the request.
	#[field]
	pub card_id: Uuid,
	#[field]
	pub task_id: Uuid,
	/// Who asked: the Task owner the completion was written for. The Card
	/// Writer checks it again before it acts.
	#[field(field_type = "text")]
	pub owner: String,
	#[field(field_type = "text")]
	pub completion_key: String,
	/// The Completion the Run wrote, as the worker sent it.
	#[field]
	pub completion: Json<Value>,
	/// Unassigned child Tasks the completion abandons.
	#[field]
	pub abandon: Json<Value>,
	/// Whether the Run's output is tracked, as `Publication::by` records it.
	#[field]
	pub tracked: bool,
	/// The Run's control revision when it asked. A pause, cancel or resume
	/// since then withdrew the authority the request was made under.
	#[field]
	pub control_revision: i64,
	/// Tries that met a temporary failure.
	#[field(default = 0)]
	pub attempts: i32,
	/// Tries that failed for a reason retrying cannot fix.
	#[field(default = 0)]
	pub failures: i32,
	#[field(null = true, field_type = "text")]
	pub last_error: Option<String>,
	/// Set when the Card Writer gave up and failed the Task; the request
	/// stays for diagnosis.
	#[field(null = true)]
	pub failed_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}
