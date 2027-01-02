//! What a Python call takes.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One cell in the Run's Python session, which lives in its Execution Pod.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Python {
	pub idempotency_key: Uuid,
	pub code: String,
	/// The session the cell relies on. A cell that names a session that is gone does not run in
	/// a new one, where its variables would be missing.
	pub expected_session_id: Option<Uuid>,
	pub timeout_seconds: Option<u64>,
}
