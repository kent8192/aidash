use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, RunMetadata, RunPhase, TaskStatus, context::Context, policy::Resource,
	run_state::RawRun,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;
use std::collections::BTreeSet;
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
fn thread() -> Thread {
	Thread {
		scratch_space_id: uuid::Uuid::nil(),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: id(1),
		title: "saved thread".into(),
		created_by: "subject".into(),
		completion_review: None,
		revision: 4,
		created_at: Utc::now(),
	}
}
fn task(value: u128) -> Task {
	Task {
		id: id(value),
		thread_id: id(1),
		title: "task".into(),
		description: "description".into(),
		status: TaskStatus::Open,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: json!({}),
		owner: None,
		created_by: "saved-author".into(),
		dependencies: vec![],
		parent_id: None,
		task_model: None,
		started_by_duty: None,
		revision: 1,
		created_at: Utc::now(),
	}
}
fn run(value: u128, visible: bool) -> RawRun {
	RawRun {
		metadata: RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: id(value),
			task_id: id(2),
			thread_id: id(1),
			home_node: "aidash://home".into(),
			agent_id: if visible { "saved-agent" } else { "hidden" }.into(),
			agent_version: "1".into(),
			phase: RunPhase::Ready,
			control: RunControl::Active,
			step: 0,
			revision: 3,
			observed_input_seq: 0,
			ledger_worker_ready: false,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: Utc::now(),
		},
		context: serde_json::to_value(Context::default()).unwrap(),
		pending: json!({"state_version":1,"data":{},"recovery":{"retry":null}}),
	}
}
fn human(value: u128, visible: bool) -> HumanRequest {
	HumanRequest {
		id: id(value),
		thread_id: id(1),
		run_id: id(3),
		kind: "question".into(),
		prompt: if visible { "saved-author" } else { "hidden" }.into(),
		response: None,
		answered_by: None,
		answer_by: None,
		created_at: Utc::now(),
	}
}
#[derive(Default)]
struct Scope {
	candidates: Vec<Uuid>,
	tasks: Vec<Task>,
	calls: Vec<Uuid>,
	humans: Vec<HumanRequest>,
	runs: Vec<RawRun>,
	run_reads: usize,
	deadline: Option<DateTime<Utc>>,
	listing_fails: bool,
	listing_called: bool,
	policy_fails: bool,
	/// Runs whose check stops at a Node that did not answer (#770).
	silent_runs: BTreeSet<Uuid>,
	silence: Option<String>,
}
const SILENT_NODE: &str = "aidash://other/silent";
impl crate::ports::authorization::visibility::RowOutcome for Scope {
	fn begin_row(&mut self) {
		self.silence = None;
	}
	fn row_silence(&self) -> Option<String> {
		self.silence.clone()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.silence.take()
	}
}
#[async_trait]
impl ThreadListingScope for Scope {
	async fn visible(&mut self, _: &str) -> Result<Vec<Uuid>> {
		if self.listing_fails {
			return Err(crate::Error::ForbiddenBecause(
				ForbiddenReason::PolicyDenied,
			));
		}
		Ok(vec![id(1)])
	}
	async fn task_page(&mut self, threads: &[Uuid], offset: u64) -> Result<TaskPage> {
		assert_eq!(threads, [id(1)]);
		assert_eq!(offset, 400);
		self.listing_called = true;
		Ok(TaskPage {
			tasks: vec![task(2)],
			next_offset: Some(9),
			unconfirmed: vec![],
		})
	}
}
#[async_trait]
impl ThreadStateScope for Scope {
	async fn allowed(&mut self, id: Uuid, action: &str) -> Result<bool> {
		assert_eq!(action, "thread.read");
		self.calls.push(id);
		Ok(id != Uuid::from_u128(99))
	}
	async fn registry(&mut self) -> Result<Vec<Entry>> {
		Ok(vec![])
	}
	async fn thread_candidates(&mut self, _: Option<&str>, _: Option<Uuid>) -> Result<Vec<Uuid>> {
		Ok(self.candidates.clone())
	}
	async fn thread_rows(&mut self, ids: &[Uuid]) -> Result<Vec<Thread>> {
		Ok(ids
			.iter()
			.map(|id| Thread {
				id: *id,
				..thread()
			})
			.collect())
	}
	async fn task_candidates(&mut self, _: Option<&str>) -> Result<Vec<Task>> {
		Ok(self.tasks.clone())
	}
	async fn run_candidates(&mut self, _: Option<&str>) -> Result<Vec<RawRun>> {
		Ok(self.runs.clone())
	}
	async fn pending_human_candidates(&mut self, _: Option<&str>) -> Result<Vec<HumanRequest>> {
		Ok(self.humans.clone())
	}
	async fn conversation_candidates(&mut self, _: Option<&str>) -> Result<Vec<Conversation>> {
		Ok(vec![])
	}
	async fn latest_visible_events(
		&mut self,
		_: Option<&str>,
		before: i64,
	) -> Result<crate::authorization::projection::EventRead> {
		Ok(crate::authorization::projection::EventRead {
			events: vec![],
			cursor: before,
			partial: false,
			unconfirmed: Tally::new(),
		})
	}
	async fn task_visible(&mut self, _: &Task) -> Result<bool> {
		Ok(true)
	}
	async fn run_visible(&mut self, row: &RunMetadata) -> Result<bool> {
		if self.silent_runs.contains(&row.id) {
			self.silence = Some(SILENT_NODE.into());
			return Ok(false);
		}
		Ok(row.agent_id != "hidden")
	}
	async fn visible_run(&mut self, id: Uuid) -> Result<Option<RunInspection>> {
		self.run_reads += 1;
		if self.silent_runs.contains(&id) {
			self.silence = Some(SILENT_NODE.into());
			return Ok(None);
		}
		let mut result = run(id.as_u128(), true).inspect();
		if let Some(deadline) = self.deadline {
			result.state = Some(RunState::Waiting(Box::new(WaitingState::Human {
				request_id: self.humans[0].id,
				answer_by: Some(deadline),
				resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
			})));
		}
		Ok(Some(result))
	}
	async fn human_resource(&mut self, row: &HumanRequest) -> Result<Resource> {
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "human".into(),
			id: row.id.to_string(),
			attributes: json!({"hidden": row.prompt == "hidden"}),
		})
	}
	async fn conversation_resource(&mut self, _: &Conversation) -> Result<Resource> {
		unreachable!()
	}
	async fn decide(&mut self, resource: &Resource, _: &str) -> Result<bool> {
		if self.policy_fails {
			Err(crate::Error::ForbiddenBecause(
				ForbiddenReason::PolicyDenied,
			))
		} else {
			Ok(resource.attributes["hidden"] != json!(true))
		}
	}
}
#[tokio::test]
async fn full_candidate_window_advances_even_when_denied_and_unions_item_threads() {
	let mut other = task(1000);
	other.thread_id = id(90);
	let mut repeated = task(1001);
	repeated.thread_id = id(90);
	let mut denied = task(1002);
	denied.thread_id = id(99);
	let mut scope = Scope {
		candidates: (1..=49).map(id).chain(std::iter::once(id(99))).collect(),
		tasks: vec![other, repeated, denied, task(1003)],
		..Default::default()
	};
	let result = state(&mut scope, None, None).await.unwrap();
	assert_eq!(result.next_cursors.threads, Some(id(99).to_string()));
	assert_eq!(result.next_cursors.tasks, None);
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|&&thread| thread == id(90))
			.count(),
		1
	);
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|&&thread| thread == id(1))
			.count(),
		1
	);
	assert!(result.threads.iter().any(|thread| thread.id == id(90)));
	assert!(!result.threads.iter().any(|thread| thread.id == id(99)));
	assert_eq!(result.tasks.len(), 3);
}

#[tokio::test]
async fn pending_requests_of_an_older_run_remain_visible_and_share_its_decision() {
	let deadline: DateTime<Utc> = "2026-10-19T00:00:00Z".parse().unwrap();
	let mut scope = Scope {
		humans: vec![human(20, true), human(21, true)],
		deadline: Some(deadline),
		..Default::default()
	};
	let output = state(&mut scope, None, None).await.unwrap();
	assert!(output.runs.is_empty());
	assert_eq!(output.human_requests.len(), 2);
	assert_eq!(output.human_requests[0].answer_by, Some(deadline));
	assert_eq!(output.human_requests[1].answer_by, None);
	assert_eq!(scope.run_reads, 1);
	assert_eq!(scope.calls, [id(1)]);
	assert_eq!(output.threads[0].id, id(1));
	assert!(output.next_cursors.human_requests.is_none());
}

#[tokio::test]
async fn policy_failure_does_not_return_partial_state() {
	let mut scope = Scope {
		humans: vec![human(20, true)],
		policy_fails: true,
		..Default::default()
	};
	assert!(matches!(
		state(&mut scope, None, None).await,
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::PolicyDenied
		))
	));
}

#[tokio::test]
async fn hidden_task_candidates_still_advance_the_page() {
	let mut scope = Scope {
		tasks: (1..=50)
			.map(|n| {
				let mut row = task(n);
				row.thread_id = id(99);
				row
			})
			.collect(),
		..Default::default()
	};
	let output = state(&mut scope, None, None).await.unwrap();
	assert!(output.tasks.is_empty());
	assert_eq!(output.next_cursors.tasks, Some(id(50).to_string()));
	assert_eq!(scope.calls, [id(99)]);
}

#[tokio::test]
async fn standalone_task_page_preserves_cursor_and_stops_on_authority_failure() {
	let mut scope = Scope::default();
	let page = task_page(&mut scope, 400).await.unwrap();
	assert_eq!(page.tasks[0].id, id(2));
	assert_eq!(page.next_offset, Some(9));
	assert!(scope.listing_called);
	let mut denied = Scope {
		listing_fails: true,
		..Default::default()
	};
	assert!(matches!(
		task_page(&mut denied, 400).await,
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::PolicyDenied
		))
	));
	assert!(!denied.listing_called);
}

#[tokio::test]
async fn malformed_visible_run_does_not_hide_its_neighbors_and_hidden_run_is_omitted() {
	let mut malformed = run(8, true);
	malformed.pending = json!({"state_version":999});
	let mut hidden = run(9, false);
	hidden.pending = json!({});
	let mut scope = Scope {
		runs: vec![malformed, hidden, run(3, true)],
		..Default::default()
	};
	let output = state(&mut scope, None, None).await.unwrap();
	assert_eq!(
		output.runs.iter().map(|row| row.id).collect::<Vec<_>>(),
		[id(8), id(3)]
	);
	assert!(output.runs[0].state_error.is_some());
	assert!(output.runs[1].state_error.is_none());
}

#[tokio::test]
async fn requests_of_a_run_left_out_for_a_silent_node_are_counted_after_human_read() {
	// Arrange: Run 30 waits on a silent Node. It has one pending request the
	// reader may read and one they may not.
	let request = |value: u128, visible: bool| HumanRequest {
		run_id: id(30),
		..human(value, visible)
	};
	let mut scope = Scope {
		runs: vec![run(3, true), run(30, true)],
		humans: vec![human(5, true), request(50, true), request(51, false)],
		silent_runs: BTreeSet::from([id(30)]),
		..Default::default()
	};
	// Act
	let state = state(&mut scope, None, None).await.unwrap();
	// Assert: the surviving Run's request is returned, the other Run is counted,
	// and only the request the reader may read is counted under the same Node.
	assert_eq!(state.runs.len(), 1);
	assert_eq!(state.human_requests.len(), 1);
	let counts: Vec<_> = state
		.unconfirmed
		.iter()
		.map(|entry| {
			(
				entry.node.as_str(),
				entry.kind,
				entry.thread_id,
				entry.count,
			)
		})
		.collect();
	assert_eq!(
		counts,
		vec![
			(SILENT_NODE, aidash_domain::unconfirmed::Kind::Run, id(1), 1),
			(
				SILENT_NODE,
				aidash_domain::unconfirmed::Kind::HumanRequest,
				id(1),
				1
			),
		]
	);
	// The Thread of the unconfirmed rows is returned, so the Web keeps the
	// warning when it narrows by Node.
	assert!(state.threads.iter().any(|row| row.id == id(1)));
}

#[tokio::test]
async fn a_state_with_nothing_left_out_has_an_empty_unconfirmed_list() {
	let mut scope = Scope {
		runs: vec![run(3, true)],
		humans: vec![human(5, true)],
		..Default::default()
	};
	let state = state(&mut scope, None, None).await.unwrap();
	assert!(state.unconfirmed.is_empty());
}
