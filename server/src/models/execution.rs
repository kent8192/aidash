use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "execution", table_name = "tasks")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tasks {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub requester_identity_id: Uuid,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub current_goal_revision: i32,
	#[field]
	pub initial_participants: i32,
	#[field]
	pub max_concurrency: i32,
	#[field]
	pub max_judgment_attempts: i32,
	#[field]
	pub started_judgment_attempts: i32,
	#[field]
	pub max_all_retired_review_rounds: i32,
	#[field]
	pub all_retired_review_rounds: i32,
	#[field(null = true)]
	pub deliverable_candidate_id: Option<Uuid>,
	#[field(null = true)]
	pub duty_event_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_name: Option<String>,
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub outcome_delivered_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field]
	pub stream_seq: i64,
}
write_row!(Tasks, id: field_id);
workspace_rows!(Tasks, field_workspace_id);

#[model(app_label = "execution", table_name = "task_goal_revisions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskGoalRevisions {
	#[field(primary_key = true)]
	pub task_id: Uuid,
	#[field(primary_key = true)]
	pub goal_revision: i32,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub goal: String,
	#[field]
	pub approved_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TaskGoalRevisions, task_id: field_task_id, goal_revision: field_goal_revision);
workspace_rows!(TaskGoalRevisions, field_workspace_id);

#[model(app_label = "execution", table_name = "task_runs")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRuns {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub role_kind: String,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field]
	pub is_task_local_specialist: bool,
	#[field(field_type = "text")]
	pub phase: String,
	#[field]
	pub phase_changed_at: DateTime<Utc>,
	#[field(field_type = "text", null = true)]
	pub wait_reason: Option<String>,
	#[field(field_type = "text", null = true)]
	pub wait_key: Option<String>,
	#[field]
	pub execution_generation: i64,
	#[field(field_type = "text", null = true)]
	pub lease_holder_worker_id: Option<String>,
	#[field(null = true)]
	pub lease_expires_at: Option<DateTime<Utc>>,
	#[field]
	pub last_progress_at: DateTime<Utc>,
	#[field(null = true)]
	pub stall_warned_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub scratch_checkpoint_id: Option<Uuid>,
	#[field]
	pub scratch_gap_detected: bool,
	#[field(field_type = "text", null = true)]
	pub image_digest: Option<String>,
	#[field]
	#[serde(default)]
	pub context_state: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub peer_wait_deadline_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub retry_wait_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub stall_paused_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub paused_at: Option<DateTime<Utc>>,
}
write_row!(TaskRuns, id: field_id);
workspace_rows!(TaskRuns, field_workspace_id);

#[model(app_label = "execution", table_name = "task_specialists")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskSpecialists {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field]
	pub definition: serde_json::Value,
	#[field]
	pub created_by_run_id: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TaskSpecialists, id: field_id);
workspace_rows!(TaskSpecialists, field_workspace_id);

#[model(app_label = "execution", table_name = "task_help_requests")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskHelpRequests {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub goal_revision: i32,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field(field_type = "text")]
	pub need: String,
	#[field(field_type = "text")]
	pub need_sha256: String,
	#[field]
	pub requested_by_run_ids: Vec<Uuid>,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub admitted_run_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TaskHelpRequests, id: field_id);
workspace_rows!(TaskHelpRequests, field_workspace_id);

#[model(app_label = "execution", table_name = "work_claims")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkClaims {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub resource_kind: String,
	#[field(field_type = "text")]
	pub resource_key: String,
	#[field(field_type = "text")]
	pub input_version: String,
	#[field]
	pub holder_run_id: Uuid,
	#[field]
	pub claim_generation: i64,
	#[field]
	pub initial_granted_at: DateTime<Utc>,
	#[field]
	pub hard_cap_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub released_at: Option<DateTime<Utc>>,
	#[field]
	pub waiting_run_ids: Vec<Uuid>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(WorkClaims, id: field_id);
workspace_rows!(WorkClaims, field_workspace_id);

#[model(app_label = "execution", table_name = "work_claim_renewals")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkClaimRenewals {
	#[field(primary_key = true)]
	pub claim_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub progress_fingerprint: String,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub claim_generation: i64,
	#[field(field_type = "text", null = true)]
	pub counted_unit: Option<String>,
	#[field(null = true)]
	pub counted_through: Option<i64>,
	#[field]
	pub renewed_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
}
write_row!(WorkClaimRenewals, claim_id: field_claim_id, progress_fingerprint: field_progress_fingerprint);
workspace_rows!(WorkClaimRenewals, field_workspace_id);

#[model(app_label = "execution", table_name = "messages")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Messages {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub author_kind: String,
	#[field(null = true)]
	pub author_id: Option<Uuid>,
	#[field(null = true)]
	pub reply_to_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub board_kind: Option<String>,
	#[field(field_type = "text")]
	pub body: String,
	#[field]
	pub artifact_refs: serde_json::Value,
	#[field(null = true)]
	pub claim_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_name: Option<String>,
	#[field(field_type = "text", null = true)]
	pub mcp_answer_source: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub recipient_run_ids: Vec<Uuid>,
	#[field(field_type = "text")]
	pub priority: String,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field]
	pub task_seq: i64,
	#[field(null = true)]
	pub goal_revision: Option<i32>,
	#[field]
	pub stream_seq: i64,
}
write_row!(Messages, id: field_id);
workspace_rows!(Messages, field_workspace_id);

#[model(app_label = "execution", table_name = "run_notices")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunNotices {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(null = true)]
	pub message_id: Option<Uuid>,
	#[field]
	pub payload: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub presented_at: Option<DateTime<Utc>>,
	#[field]
	pub task_seq: i64,
	#[field(field_type = "text")]
	pub priority: String,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(field_type = "text")]
	pub delivery_state: String,
	#[field(null = true)]
	pub interrupted_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub grouped_with: Option<Uuid>,
}
write_row!(RunNotices, id: field_id);
workspace_rows!(RunNotices, field_workspace_id);

#[model(app_label = "execution", table_name = "artifacts")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Artifacts {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(primary_key = true)]
	pub version: i32,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub size_bytes: i64,
	#[field(field_type = "text")]
	pub storage_key: String,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field]
	pub author_run_id: Uuid,
	#[field]
	pub author_generation: i64,
	#[field(field_type = "text", null = true)]
	pub input_version: Option<String>,
	#[field(null = true)]
	pub completed_range: Option<serde_json::Value>,
	#[field(null = true)]
	pub files_manifest: Option<serde_json::Value>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub withdrawn_at: Option<DateTime<Utc>>,
}
write_row!(Artifacts, id: field_id, version: field_version);
workspace_rows!(Artifacts, field_workspace_id);

#[model(app_label = "execution", table_name = "completion_candidates")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompletionCandidates {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub goal_revision: i32,
	#[field]
	pub submitter_run_id: Uuid,
	#[field(field_type = "text")]
	pub content_fingerprint: String,
	#[field(field_type = "text")]
	pub answer_text: String,
	#[field]
	pub artifact_versions: serde_json::Value,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub superseded_by_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(CompletionCandidates, id: field_id);
workspace_rows!(CompletionCandidates, field_workspace_id);

#[model(app_label = "execution", table_name = "judgment_attempts")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JudgmentAttempts {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub candidate_id: Uuid,
	#[field]
	pub goal_revision: i32,
	#[field]
	pub judge_run_id: Uuid,
	#[field]
	pub attempt_number: i32,
	#[field]
	pub dispatches: i32,
	#[field(field_type = "text", null = true)]
	pub verdict: Option<String>,
	#[field(null = true)]
	pub defect_report: Option<serde_json::Value>,
	#[field]
	pub discarded: bool,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub finished_at: Option<DateTime<Utc>>,
}
write_row!(JudgmentAttempts, id: field_id);
workspace_rows!(JudgmentAttempts, field_workspace_id);

#[model(app_label = "execution", table_name = "inference_attempts")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferenceAttempts {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub execution_generation: i64,
	#[field(field_type = "text")]
	pub purpose: String,
	#[field(field_type = "text")]
	pub payment: String,
	#[field(field_type = "text")]
	pub model: String,
	#[field(null = true)]
	pub connection_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub request_digest: String,
	#[field(null = true)]
	pub settled_nanocredits: Option<i64>,
	#[field(null = true)]
	pub input_tokens: Option<i64>,
	#[field(null = true)]
	pub output_tokens: Option<i64>,
	#[field(null = true)]
	pub cache_read_tokens: Option<i64>,
	#[field(field_type = "text")]
	pub outcome: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
}
write_row!(InferenceAttempts, id: field_id);
workspace_rows!(InferenceAttempts, field_workspace_id);

#[model(app_label = "execution", table_name = "external_operations")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalOperations {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub initiating_event_key: String,
	#[field]
	pub connection_id: Uuid,
	#[field(field_type = "text")]
	pub operation_name: String,
	#[field(field_type = "text")]
	pub target_key: String,
	#[field(field_type = "text")]
	pub destination: String,
	#[field(field_type = "text")]
	pub arguments_json: String,
	#[field(field_type = "text")]
	pub arguments_sha256: String,
	#[field(field_type = "text", null = true)]
	pub conflicting_destination: Option<String>,
	#[field(field_type = "text", null = true)]
	pub conflicting_arguments_json: Option<String>,
	#[field(null = true)]
	pub consent_id: Option<Uuid>,
	#[field(null = true)]
	pub advance_consent_id: Option<Uuid>,
	#[field]
	pub dispatcher_run_id: Uuid,
	#[field]
	pub dispatcher_execution_generation: i64,
	#[field(null = true)]
	pub claim_id: Option<Uuid>,
	#[field(null = true)]
	pub claim_generation: Option<i64>,
	#[field(null = true)]
	pub attempt_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub receipts_json: serde_json::Value,
	#[field]
	pub reports_json: serde_json::Value,
	#[field(null = true)]
	pub dispatched_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub dependent_work_stopped_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ExternalOperations, id: field_id);
workspace_rows!(ExternalOperations, field_workspace_id);

#[model(app_label = "execution", table_name = "tool_consents")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolConsents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub operation_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub connection_id: Uuid,
	#[field(field_type = "text")]
	pub destination: String,
	#[field(field_type = "text")]
	pub operation: String,
	#[field(field_type = "text")]
	pub target: String,
	#[field(field_type = "text")]
	pub arguments_sha256: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub decided_by: Option<Uuid>,
	#[field(null = true)]
	pub decided_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub mcp_client_name: Option<String>,
	#[field(field_type = "text", null = true)]
	pub mcp_answer_source: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ToolConsents, id: field_id);
workspace_rows!(ToolConsents, field_workspace_id);

#[model(app_label = "execution", table_name = "egress_grants")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EgressGrants {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(primary_key = true)]
	pub execution_generation: i64,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
}
write_row!(EgressGrants, run_id: field_run_id, execution_generation: field_execution_generation);
workspace_rows!(EgressGrants, field_workspace_id);

#[model(app_label = "execution", table_name = "script_calls")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptCalls {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub script_tool_id: Uuid,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub duty_id: Option<Uuid>,
	#[field(null = true)]
	pub caller_identity_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub idempotency_key: Option<String>,
	#[field(field_type = "text")]
	pub request_sha256: String,
	#[field]
	pub input: serde_json::Value,
	#[field(null = true)]
	pub output: Option<serde_json::Value>,
	#[field(field_type = "text", null = true)]
	pub error: Option<String>,
	#[field]
	pub logs: serde_json::Value,
	#[field(field_type = "text", null = true)]
	pub image_digest: Option<String>,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
}
write_row!(ScriptCalls, id: field_id);
workspace_rows!(ScriptCalls, field_workspace_id);

#[model(app_label = "execution", table_name = "run_activities")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunActivities {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub sequence: i64,
	#[field(field_type = "text")]
	pub harness_kind: String,
	#[field(field_type = "text")]
	pub activity_kind: String,
	#[field(field_type = "text")]
	pub label: String,
	#[field(field_type = "text", null = true)]
	pub status: Option<String>,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field(null = true)]
	pub finished_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub input_tokens: Option<i64>,
	#[field(null = true)]
	pub output_tokens: Option<i64>,
	#[field(null = true)]
	pub cost_nanocredits: Option<i64>,
	#[field]
	pub source_bytes_read: i64,
	#[field]
	pub payload: serde_json::Value,
	#[field]
	pub stream_seq: i64,
}
write_row!(RunActivities, id: field_id);
workspace_rows!(RunActivities, field_workspace_id);

#[model(app_label = "execution", table_name = "run_activity_contents")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunActivityContents {
	#[field(primary_key = true)]
	pub activity_id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field(field_type = "text", null = true)]
	pub tool_call_id: Option<String>,
	#[field]
	pub sources: Vec<String>,
	#[field(field_type = "text", null = true)]
	pub input_text: Option<String>,
	#[field(field_type = "text", null = true)]
	pub diff_text: Option<String>,
	#[field(field_type = "text", null = true)]
	pub output_text: Option<String>,
	#[field]
	pub input_truncated: bool,
	#[field]
	pub diff_truncated: bool,
	#[field]
	pub output_truncated: bool,
	/// The call reached for credentials, so nothing that it gives back later is kept either.
	#[field]
	pub confidential: bool,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(RunActivityContents, activity_id: field_activity_id);
workspace_rows!(RunActivityContents, field_workspace_id);

#[model(app_label = "execution", table_name = "run_phase_transitions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunPhaseTransitions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub phase: String,
	#[field(field_type = "text", null = true)]
	pub wait_reason: Option<String>,
	#[field]
	pub stalled: bool,
	#[field]
	pub recorded_at: DateTime<Utc>,
}
write_row!(RunPhaseTransitions, id: field_id);
workspace_rows!(RunPhaseTransitions, field_workspace_id);

/// An immutable Task transition, including intermediate states between two stream reads.
#[model(app_label = "execution", table_name = "task_state_events")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskStateEvents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub stream_seq: i64,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub current_goal_revision: i32,
	#[field]
	pub recorded_at: DateTime<Utc>,
}
write_row!(TaskStateEvents, id: field_id);
workspace_rows!(TaskStateEvents, field_workspace_id);

#[model(app_label = "execution", table_name = "execution_pods")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecutionPods {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub pod_generation: i64,
	#[field]
	pub execution_generation: i64,
	#[field(null = true)]
	pub bound_execution_generation: Option<i64>,
	#[field(null = true)]
	pub retire_through: Option<i64>,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub pod_uid: Option<String>,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text")]
	pub image: String,
	#[field(field_type = "text")]
	pub runtime: String,
	#[field(null = true)]
	pub idle_since: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub release_at: Option<DateTime<Utc>>,
	#[field]
	pub replacements: i32,
	#[field(field_type = "text")]
	pub reason: String,
	#[field(field_type = "text", null = true)]
	pub replaced_reason: Option<String>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ExecutionPods, run_id: field_run_id);
workspace_rows!(ExecutionPods, field_workspace_id);

#[model(app_label = "execution", table_name = "package_cache_entries")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PackageCacheEntries {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub source_url: String,
	#[field(field_type = "jsonb")]
	pub hosts: serde_json::Value,
	#[field(field_type = "text")]
	pub ecosystem: String,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field(field_type = "text")]
	pub upstream_integrity: String,
	#[field(field_type = "text")]
	pub verified_by: String,
	#[field]
	pub size_bytes: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub last_used_at: DateTime<Utc>,
}
write_row!(PackageCacheEntries, id: field_id);
tenant_rows!(PackageCacheEntries, field_tenant_id);

#[model(app_label = "execution", table_name = "run_package_events")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunPackageEvents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub change: String,
	#[field(field_type = "text")]
	pub manager: String,
	#[field(field_type = "text")]
	pub package_name: String,
	#[field(field_type = "text", null = true)]
	pub previous_version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub source: Option<String>,
	#[field]
	pub recorded_at: DateTime<Utc>,
	#[field(null = true)]
	pub execution_generation: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub ecosystem: Option<String>,
	#[field(field_type = "text", null = true)]
	pub source_url: Option<String>,
	#[field]
	pub query_dropped: bool,
	#[field(field_type = "text", null = true)]
	pub sha256: Option<String>,
	#[field(null = true)]
	pub size_bytes: Option<i64>,
	#[field]
	pub cache_hit: bool,
	#[field]
	pub verified: bool,
	#[field(field_type = "text", null = true)]
	pub decision: Option<String>,
	#[field(field_type = "jsonb")]
	pub findings: serde_json::Value,
	#[field(field_type = "text", null = true)]
	pub operation_id: Option<String>,
}
write_row!(RunPackageEvents, id: field_id);
workspace_rows!(RunPackageEvents, field_workspace_id);
