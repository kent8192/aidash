//! A Card represents the latest Root Task of a direct Thread or the sole
//! Root Task of a conducted Thread.
use crate::{TaskStatus, goal::Verdict};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CardFoldStatus")]
pub enum CardFoldStatus {
	Published,
	PendingReview,
	Verifying,
	Conflict,
	Refused,
	ParticipantFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardGoalVerdict")]
pub struct CardGoalVerdict {
	pub verdict: Verdict,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judge_model: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub distinct_judge_family: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "YourTurnReason")]
pub enum YourTurnReason {
	CompletionReview,
	HumanRequest,
	Approval,
	Intervention,
	WorkQueueHold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "FileDeltaKind")]
pub enum FileDeltaKind {
	Added,
	Modified,
	Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardFileDelta")]
pub struct CardFileDelta {
	pub path: String,
	pub kind: FileDeltaKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub drive: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardFileDeltaSummary")]
pub struct CardFileDeltaSummary {
	pub added: u64,
	pub modified: u64,
	pub deleted: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fold_status: Option<CardFoldStatus>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub top_paths: Vec<CardFileDelta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardEvidenceSummary")]
pub struct CardEvidenceSummary {
	pub passed: u64,
	pub failed: u64,
	pub pending: u64,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardFoldVerificationSummary")]
pub struct CardFoldVerificationSummary {
	pub status: String,
	pub attempt_count: i32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command_passed: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub integration_verdict: Option<Verdict>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PriorDriveVersionRef")]
pub struct PriorDriveVersionRef {
	pub drive_id: Uuid,
	pub drive_name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version_number: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CompletionReviewStatus")]
pub enum CompletionReviewStatus {
	Pending,
	Approved,
	ChangesRequested,
	Conflict,
	VerificationFailed,
	Retired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardCompletionReview")]
pub struct CardCompletionReview {
	pub review_id: Uuid,
	pub status: CompletionReviewStatus,
	pub thread_revision: i64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub expected_space_base_version_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decided_by: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decided_at: Option<DateTime<Utc>>,
}

/// Six-part host-verified Tier 2 summary for an opened Card and DecisionQueue
/// (ADR 0271). Derived strictly from host records, never raw agent text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CardOutcomeSummary")]
pub struct CardOutcomeSummary {
	/// 1. Card (`T-<number>`) and Root Task revision.
	#[schemars(required)]
	pub card_number: Option<i64>,
	pub root_task_id: Uuid,
	pub root_task_revision: i64,
	pub completion_review_enabled: bool,
	/// 2. Goal text or failure premise.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub failure_premise: Option<String>,
	/// 3. Fold and Drive file deltas.
	pub file_deltas: CardFileDeltaSummary,
	/// 4. Evidence check status, Goal judge verdict, and Fold verification.
	pub evidence: CardEvidenceSummary,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_verdict: Option<CardGoalVerdict>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fold_verification: Option<CardFoldVerificationSummary>,
	/// 5. Viewer-authorized flow spend against applicable Budget (`None` when
	///    the viewer lacks Budget visibility per `budgets.md` / `org-chart.md`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub flow_spend_nanocredits: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub budget_limit_nanocredits: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub budget_scope: Option<String>,
	/// 6. Rollback target / prior version references + Completion Review gate.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub prior_space_base_version_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub prior_drive_versions: Vec<PriorDriveVersionRef>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub completion_review: Option<CardCompletionReview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "CompletionReviewDecisionRequest")]
pub enum CompletionReviewDecisionRequest {
	Approve {
		expected_revision: i64,
	},
	RequestChanges {
		expected_revision: i64,
		feedback: String,
	},
}

impl CompletionReviewDecisionRequest {
	pub fn expected_revision(&self) -> i64 {
		match self {
			Self::Approve { expected_revision }
			| Self::RequestChanges {
				expected_revision, ..
			} => *expected_revision,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PendingCompletionReview")]
pub struct PendingCompletionReview {
	pub review_id: Uuid,
	pub thread_id: Uuid,
	pub node: crate::nodes::NodeName,
	#[schemars(required)]
	pub card_number: Option<i64>,
	pub title: String,
	pub outcome_summary: CardOutcomeSummary,
	pub created_at: DateTime<Utc>,
}

/// Normalize a model reference or provider slug into its known canonical
/// provider family. Unrecognized aliases return `None` so unproven separation
/// is never reported as host-verified.
pub fn model_family(model_id: &str) -> Option<String> {
	let base = model_id
		.trim()
		.split('@')
		.next()
		.unwrap_or_default()
		.to_ascii_lowercase();
	if base.is_empty() {
		return None;
	}
	let (prefix, name) = match base.split_once('/') {
		Some((provider, rest)) => (Some(provider), rest),
		None => (None, base.as_str()),
	};
	if let Some(provider) = prefix {
		let canonical = match provider {
			"anthropic" | "claude" => "anthropic",
			"openai" => "openai",
			"google" | "gemini" => "google",
			"deepseek" => "deepseek",
			"meta" | "llama" => "meta",
			"mistral" | "mistralai" => "mistral",
			"cohere" => "cohere",
			"xai" | "x-ai" => "xai",
			"qwen" | "alibaba" => "qwen",
			_ => return None,
		};
		return Some(canonical.to_owned());
	}
	if name.starts_with("claude") {
		return Some("anthropic".to_owned());
	}
	if name.starts_with("gpt-")
		|| name.starts_with("o1")
		|| name.starts_with("o3")
		|| name.starts_with("o4")
	{
		return Some("openai".to_owned());
	}
	if name.starts_with("gemini") {
		return Some("google".to_owned());
	}
	if name.starts_with("deepseek") {
		return Some("deepseek".to_owned());
	}
	if name.starts_with("llama") {
		return Some("meta".to_owned());
	}
	if name.starts_with("mistral") || name.starts_with("mixtral") {
		return Some("mistral".to_owned());
	}
	if name.starts_with("command-") {
		return Some("cohere".to_owned());
	}
	if name.starts_with("grok") {
		return Some("xai".to_owned());
	}
	if name.starts_with("qwen") {
		return Some("qwen".to_owned());
	}
	None
}

/// Compare canonical provider families. Returns `None` if either model has an
/// unknown family rather than reporting an unproven alias pair as distinct.
pub fn distinct_judge_family(worker_model: &str, judge_model: &str) -> Option<bool> {
	let worker = model_family(worker_model)?;
	let judge = model_family(judge_model)?;
	Some(worker != judge)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ThreadEnding")]
pub enum Ending {
	Completed,
	Cancelled,
	Abandoned,
}

impl Ending {
	pub fn from_root(status: TaskStatus) -> Option<Self> {
		match status {
			TaskStatus::Completed => Some(Self::Completed),
			TaskStatus::Cancelled => Some(Self::Cancelled),
			TaskStatus::Abandoned => Some(Self::Abandoned),
			_ => None,
		}
	}
}

/// How long the board keeps an ended Card.
pub const RECENT_DAYS: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "KanbanColumn")]
pub enum Column {
	Planning,
	YourTurn,
	Doing,
	Stuck,
	Ended,
}

/// Progress depends on the leaves of the wait chain. A waiter can
/// progress when any of the Tasks it observes can advance.
#[derive(Default)]
pub struct Progress {
	pub independent: std::collections::BTreeSet<uuid::Uuid>,
	pub waits: std::collections::BTreeMap<uuid::Uuid, Vec<uuid::Uuid>>,
	pub blocked: std::collections::BTreeSet<uuid::Uuid>,
}

impl Progress {
	pub fn stalled(&self, root: uuid::Uuid) -> bool {
		if self.blocked.contains(&root) {
			return true;
		}
		if self.blocked.is_empty() || !self.independent.is_empty() {
			return false;
		}
		let mut stuck = self.blocked.clone();
		loop {
			let before = stuck.len();
			for (&task, dependencies) in &self.waits {
				if dependencies.is_empty() || dependencies.iter().all(|id| stuck.contains(id)) {
					stuck.insert(task);
				}
			}
			if before == stuck.len() {
				return self.waits.keys().all(|task| stuck.contains(task));
			}
		}
	}
}

pub struct CardState {
	pub conducted: bool,
	pub closed: bool,
	pub root: TaskStatus,
	pub root_paused: bool,
	pub waiting_for_person: bool,
	pub has_team: bool,
}

impl CardState {
	pub fn column(&self) -> Column {
		if self.closed || (!self.conducted && Ending::from_root(self.root).is_some()) {
			Column::Ended
		} else if self.waiting_for_person {
			Column::YourTurn
		} else if self.root_paused || matches!(self.root, TaskStatus::Blocked | TaskStatus::Failed)
		{
			Column::Stuck
		} else if self.conducted && !self.has_team {
			Column::Planning
		} else {
			Column::Doing
		}
	}
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "KanbanCard")]
pub struct Card {
	pub thread_id: uuid::Uuid,
	/// Node-local Card number, displayed as T-<number>.
	pub number: i64,
	#[serde(default)]
	pub from_another_node: bool,
	pub title: String,
	pub conducted: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub why: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub participant_count: Option<u32>,
	pub requester: String,
	pub column: Column,
	pub ending: Option<Ending>,
	pub open_questions: u64,
	pub open_approvals: u64,
	/// Only content-free summaries cross the Card boundary.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub interventions: Vec<crate::intervention::Summary>,
	pub tasks_by_status: std::collections::BTreeMap<String, u64>,
	pub last_changed_at: chrono::DateTime<chrono::Utc>,
	pub closed_at: Option<chrono::DateTime<chrono::Utc>>,
	/// When a failed conducted Thread nobody writes in will close as
	/// abandoned. Set only within the notice period (#1271 decision 4).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub closes_at: Option<chrono::DateTime<chrono::Utc>>,
	/// Why a Task of this Card waits for room for its Task Pod, naming what
	/// holds the room (#1384 decision 10). The longest wait is shown.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub capacity_wait: Option<String>,
	/// How the Thread uses its Playbooks, or `null` when it uses none
	/// (contract section 8). It is the same object the plan view carries.
	pub playbooks: Option<super::playbooks::PlaybookView>,
	/// True when any Deliverable produced under this Card's Root Task has a
	/// confirmed Deliverable Taint, including on already-closed Roots
	/// (ADR 0173, ADR 0253, #1510). Never auto-reopens the closed Thread.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub has_tainted_deliverables: bool,
	/// Tier 1 content-free outcome badges (ADR 0271).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub changed_file_count: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fold_status: Option<CardFoldStatus>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_verdict: Option<CardGoalVerdict>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub flow_spend_nanocredits: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub budget_limit_nanocredits: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub your_turn_reason: Option<YourTurnReason>,
	/// Whether the Root Task's latest/adopted Goal verdict fell back to a
	/// judge from the same Model Family (ADR 0270). `None` when no Goal
	/// verdict exists.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub same_family_judge: Option<bool>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "KanbanPage")]
pub struct Page {
	pub cards: Vec<Card>,
	pub next_cursor: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "Kanban")]
pub struct Board {
	#[serde(default)]
	pub duty_stacks: std::collections::BTreeMap<uuid::Uuid, Vec<Card>>,
	pub planning: Page,
	pub your_turn: Page,
	pub doing: Page,
	pub stuck: Page,
	pub ended: Page,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Cursors {
	pub planning: Option<i64>,
	pub your_turn: Option<i64>,
	pub doing: Option<i64>,
	pub stuck: Option<i64>,
	pub ended: Option<i64>,
}

pub const CARD_WINDOW: usize = 50;

impl Column {
	pub const ALL: [Self; 5] = [
		Self::Planning,
		Self::YourTurn,
		Self::Doing,
		Self::Stuck,
		Self::Ended,
	];

	pub fn cursor(self, cursors: &Cursors) -> Option<i64> {
		match self {
			Self::Planning => cursors.planning,
			Self::YourTurn => cursors.your_turn,
			Self::Doing => cursors.doing,
			Self::Stuck => cursors.stuck,
			Self::Ended => cursors.ended,
		}
	}
}

impl Board {
	pub fn page_mut(&mut self, column: Column) -> &mut Page {
		match column {
			Column::Planning => &mut self.planning,
			Column::YourTurn => &mut self.your_turn,
			Column::Doing => &mut self.doing,
			Column::Stuck => &mut self.stuck,
			Column::Ended => &mut self.ended,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_team_wait_depends_on_the_remaining_live_leaves() {
		use uuid::Uuid;
		let [root, lead, reader, other] = [(); 4].map(|_| Uuid::new_v4());
		let mut work = Progress::default();
		work.waits.insert(root, vec![lead]);
		work.waits.insert(lead, vec![reader]);
		work.blocked.insert(reader);
		assert!(work.stalled(root));
		work.independent.insert(other);
		assert!(!work.stalled(root));
		work.blocked.insert(root);
		assert!(work.stalled(root));
	}

	#[test]
	fn card_column_follows_root_lifecycle_and_human_work() {
		let mut card = CardState {
			conducted: true,
			closed: false,
			root: TaskStatus::Open,
			root_paused: false,
			waiting_for_person: false,
			has_team: false,
		};
		assert_eq!(card.column(), Column::Planning);
		card.conducted = false;
		assert_eq!(card.column(), Column::Doing);
		card.root = TaskStatus::Failed;
		assert_eq!(card.column(), Column::Stuck);
		card.waiting_for_person = true;
		assert_eq!(card.column(), Column::YourTurn);
		for status in [
			TaskStatus::Completed,
			TaskStatus::Cancelled,
			TaskStatus::Abandoned,
		] {
			card.root = status;
			assert_eq!(card.column(), Column::Ended);
		}
		card.conducted = true;
		card.closed = true;
		assert_eq!(card.column(), Column::Ended);
	}

	#[test]
	fn distinct_judge_family_compares_provider_and_prefix_families() {
		assert_eq!(
			distinct_judge_family("anthropic/claude-sonnet-4", "openai/gpt-5"),
			Some(true)
		);
		assert_eq!(
			distinct_judge_family("anthropic/claude-sonnet-4", "claude-opus@1.0.0"),
			Some(false)
		);
		assert_eq!(
			distinct_judge_family("google/gemini-2.5-pro", "gemini-2.5-flash"),
			Some(false)
		);
		assert_eq!(
			distinct_judge_family("gpt-5@1.0.0", "gemini-2.5-pro@1.0.0"),
			Some(true)
		);
		assert_eq!(distinct_judge_family("", "openai/gpt-5"), None);
		assert_eq!(
			distinct_judge_family("internal-worker", "internal-reviewer"),
			None
		);
		assert_eq!(
			distinct_judge_family("custom/worker", "custom/reviewer"),
			None
		);
	}

	#[test]
	fn kanban_card_defaults_same_family_judge_none_and_roundtrips() {
		let now = chrono::Utc::now();
		let card = Card {
			thread_id: uuid::Uuid::new_v4(),
			number: 1,
			from_another_node: false,
			title: "Card".into(),
			conducted: false,
			why: None,
			participant_count: None,
			requester: "alice".into(),
			column: Column::Ended,
			ending: Some(Ending::Completed),
			open_questions: 0,
			open_approvals: 0,
			interventions: vec![],
			tasks_by_status: Default::default(),
			last_changed_at: now,
			closed_at: Some(now),
			closes_at: None,
			capacity_wait: None,
			playbooks: None,
			has_tainted_deliverables: false,
			changed_file_count: None,
			fold_status: None,
			goal_verdict: None,
			flow_spend_nanocredits: None,
			budget_limit_nanocredits: None,
			your_turn_reason: None,
			same_family_judge: Some(true),
		};
		let mut value = serde_json::to_value(&card).unwrap();
		assert_eq!(value["same_family_judge"], true);
		value.as_object_mut().unwrap().remove("same_family_judge");
		let legacy: Card = serde_json::from_value(value).unwrap();
		assert_eq!(legacy.same_family_judge, None);
	}
}
