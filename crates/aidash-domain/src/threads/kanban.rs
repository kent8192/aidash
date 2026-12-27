//! A Card represents the latest Root Task of a direct Thread or the sole
//! Root Task of a conducted Thread.
use crate::TaskStatus;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
			same_family_judge: Some(true),
		};
		let mut value = serde_json::to_value(&card).unwrap();
		assert_eq!(value["same_family_judge"], true);
		value.as_object_mut().unwrap().remove("same_family_judge");
		let legacy: Card = serde_json::from_value(value).unwrap();
		assert_eq!(legacy.same_family_judge, None);
	}
}
