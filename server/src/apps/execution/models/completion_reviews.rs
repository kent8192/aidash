//! Persistent records for serial Fold Verification and opt-in Completion
//! Review gates (ADR 0271).
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "execution_fold_verifications")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldVerificationRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field(field_type = "text")]
	pub target_kind: String,
	#[field]
	pub target_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text")]
	pub completion_key: String,
	#[field(default = 1)]
	pub attempt_count: i32,
	#[field(null = true)]
	pub target_version_id: Option<Uuid>,
	#[field(null = true, field_type = "text")]
	pub candidate_digest: Option<String>,
	#[field(null = true)]
	pub command_passed: Option<bool>,
	#[field(null = true)]
	pub command_exit_code: Option<i32>,
	#[field(null = true, field_type = "text")]
	pub integration_verdict: Option<String>,
	#[field(null = true, field_type = "text")]
	pub failure_kind: Option<String>,
	#[field(null = true)]
	pub judge_attempt_id: Option<Uuid>,
	#[field(null = true, field_type = "text")]
	pub judge_request_digest: Option<String>,
	#[field(null = true, field_type = "text")]
	pub judge_replay_key: Option<String>,
	#[field(null = true, field_type = "text")]
	pub detail: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "execution_completion_reviews")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionReviewRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub thread_id: Uuid,
	#[field]
	pub root_task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub scratch_space_id: Uuid,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub thread_revision: i64,
	#[field(null = true)]
	pub verified_space_base_version_id: Option<Uuid>,
	#[field(null = true)]
	pub prior_space_base_version_id: Option<Uuid>,
	#[field(null = true, field_type = "text")]
	pub candidate_digest: Option<String>,
	#[field(field_type = "text")]
	pub completion_key: String,
	#[field(null = true)]
	pub outcome_snapshot: Option<Json<Value>>,
	#[field(null = true, field_type = "text")]
	pub detail: Option<String>,
	#[field(null = true, field_type = "text")]
	pub decided_by: Option<String>,
	#[field(null = true)]
	pub decided_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
