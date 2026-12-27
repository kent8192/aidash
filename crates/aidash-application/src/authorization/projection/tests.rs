use super::*;
use crate::Error;
use aidash_domain::ForbiddenReason;
use aidash_domain::{TaskStatus, Thread, policy::Resource};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::json;
use std::collections::BTreeMap;
fn thread() -> Thread {
	Thread {
		scratch_space_id: uuid::Uuid::nil(),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(1),
		title: "thread".into(),
		created_by: "subject".into(),
		completion_review: None,
		revision: 1,
		created_at: Utc::now(),
	}
}
fn task(id: usize, visible: bool) -> Task {
	Task {
		id: Uuid::from_u128(id as u128),
		thread_id: Uuid::from_u128(1),
		title: "task".into(),
		description: "description".into(),
		status: TaskStatus::Open,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: json!({}),
		owner: None,
		created_by: if visible { "visible" } else { "hidden" }.into(),
		dependencies: vec![],
		parent_id: None,
		task_model: None,
		started_by_duty: None,
		revision: 1,
		created_at: Utc::now(),
	}
}
fn message(id: usize, visible: bool) -> Message {
	Message {
		causing_event: None,
		dedup_key: None,
		trace_id: None,

		id: Uuid::from_u128(id as u128),
		thread_id: Uuid::from_u128(1),
		sender: if visible { "visible" } else { "hidden" }.into(),
		content: "saved content".into(),
		completion: None,
		idempotency_key: None,
		created_at: Utc::now(),
		run_id: None,
	}
}
fn event(sequence: i64, visible: bool) -> Event {
	Event {
		sequence,
		id: Uuid::from_u128(sequence as u128),
		node: None,
		thread_id: Some(Uuid::from_u128(1)),
		kind: "task.created".into(),
		data: json!({"visible":visible}),
		created_at: Utc::now(),
	}
}
struct Scope {
	tasks: Vec<Task>,
	events: Vec<Event>,
	messages: Vec<Message>,
	attachments: Vec<aidash_domain::media::MessageAttachment>,
	calls: Vec<&'static str>,
	task_offsets: Vec<u64>,
	message_offsets: Vec<u64>,
	event_pages: Vec<(i64, usize, bool)>,
	message_visits: BTreeMap<Uuid, usize>,
	second_message_denied: bool,
	require_allowed: bool,
	events_allowed: bool,
	tracked: Vec<ThreadSnapshot>,
	verdicts_seen: Vec<usize>,
	fail: Option<&'static str>,
	/// Tasks, artifacts and messages whose check stops at a silent Node (#770).
	silent: std::collections::BTreeSet<Uuid>,
	silence: Option<String>,
	ledger: Option<aidash_domain::provenance::Ledger>,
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
#[fixture]
fn scope() -> Scope {
	Scope {
		tasks: vec![],
		events: vec![],
		messages: vec![],
		attachments: vec![],
		calls: vec![],
		task_offsets: vec![],
		message_offsets: vec![],
		event_pages: vec![],
		message_visits: BTreeMap::new(),
		second_message_denied: false,
		require_allowed: true,
		events_allowed: true,
		tracked: vec![],
		verdicts_seen: vec![],
		fail: None,
		silent: Default::default(),
		silence: None,
		ledger: None,
	}
}
impl Scope {
	fn touch(&mut self, call: &'static str) -> Result<()> {
		self.calls.push(call);
		if self.fail == Some(call) {
			Err(Error::Port(Box::new(std::io::Error::other(call))))
		} else {
			Ok(())
		}
	}
}
#[async_trait]
impl ThreadProjection for Scope {
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		assert_eq!(id, Uuid::from_u128(1));
		self.touch("thread")?;
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: id.to_string(),
			attributes: json!({"owner":"saved-owner"}),
		})
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		assert_eq!(resource.attributes["owner"], "saved-owner");
		assert_eq!(action, "thread.read");
		self.touch("require")?;
		if self.require_allowed {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
	async fn decide(&mut self, _: &Resource, action: &str) -> Result<bool> {
		assert_eq!(action, "thread.events");
		self.touch("decide")?;
		Ok(self.events_allowed)
	}
	async fn message_attachments(
		&mut self,
		_: Uuid,
		ids: &[Uuid],
	) -> Result<Vec<aidash_domain::media::MessageAttachment>> {
		Ok(self
			.attachments
			.iter()
			.filter(|row| ids.contains(&row.message_id))
			.cloned()
			.collect())
	}
	async fn ledger(&mut self) -> Result<Option<aidash_domain::provenance::Ledger>> {
		Ok(self.ledger.clone())
	}
	async fn task_visible(&mut self, row: &Task) -> Result<bool> {
		self.touch("task_visible")?;
		if self.silent.contains(&row.id) {
			self.silence = Some(SILENT_NODE.into());
			return Ok(false);
		}
		Ok(row.created_by == "visible")
	}
	async fn message_visible(&mut self, row: &Message) -> Result<bool> {
		self.touch("message_visible")?;
		if self.silent.contains(&row.id) {
			self.silence = Some(SILENT_NODE.into());
			return Ok(false);
		}
		let visits = self.message_visits.entry(row.id).or_default();
		*visits += 1;
		Ok(row.sender == "visible" && !(self.second_message_denied && *visits > 1))
	}
	async fn event_visible(&mut self, row: &Event, runs: &mut RunVerdicts) -> Result<bool> {
		self.touch("event_visible")?;
		self.verdicts_seen.push(runs.remembered());
		runs.remember(row.id, None, true);
		Ok(row.data["visible"] == true)
	}
	async fn task_rows(&mut self, threads: &[Uuid], cursor: u64) -> Result<Vec<Task>> {
		assert_eq!(threads, &[Uuid::from_u128(1)]);
		self.touch("task_rows")?;
		self.task_offsets.push(cursor);
		Ok(self
			.tasks
			.iter()
			.skip(cursor as usize)
			.take(500)
			.cloned()
			.collect())
	}
	async fn event_rows(
		&mut self,
		threads: &[Uuid],
		include_marketplace: bool,
		cursor: i64,
		page_size: usize,
	) -> Result<Vec<Event>> {
		assert_eq!(threads, &[Uuid::from_u128(1)]);
		self.touch("event_rows")?;
		self.event_pages
			.push((cursor, page_size, include_marketplace));
		Ok(self
			.events
			.iter()
			.filter(|row| row.sequence < cursor)
			.take(page_size)
			.cloned()
			.collect())
	}
	async fn message_rows(&mut self, id: Uuid, offset: u64) -> Result<Vec<Message>> {
		assert_eq!(id, Uuid::from_u128(1));
		self.touch("message_rows")?;
		self.message_offsets.push(offset);
		Ok(self
			.messages
			.iter()
			.skip(offset as usize)
			.take(100)
			.cloned()
			.collect())
	}
	async fn thread_row(&mut self, id: Uuid) -> Result<Thread> {
		assert_eq!(id, Uuid::from_u128(1));
		self.touch("thread_row")?;
		Ok(thread())
	}
	async fn thread_tasks(&mut self, id: Uuid) -> Result<Vec<Task>> {
		assert_eq!(id, Uuid::from_u128(1));
		self.touch("thread_tasks")?;
		Ok(self.tasks.clone())
	}
	async fn track(&mut self, snapshot: &ThreadSnapshot) -> Result<()> {
		self.touch("track")?;
		self.tracked.push(snapshot.clone());
		Ok(())
	}
}
#[rstest]
#[case::empty(0, None)]
#[case::short(499, None)]
#[case::full(500, Some(500))]
#[case::more(501, Some(500))]
#[tokio::test]
async fn task_page_keeps_the_existing_full_page_cursor(
	mut scope: Scope,
	#[case] rows: usize,
	#[case] next: Option<u64>,
) {
	scope.tasks = (1..=rows).map(|id| task(id, true)).collect();
	let page = task_page(&mut scope, &[Uuid::from_u128(1)], 0)
		.await
		.unwrap();
	assert_eq!(page.tasks.len(), rows.min(500));
	assert_eq!(page.next_offset, next);
	assert_eq!(scope.task_offsets, vec![0]);
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn hidden_tasks_advance_offsets_until_five_hundred_visible_rows(mut scope: Scope) {
	scope.tasks = (0..1400).map(|id| task(id, id >= 850)).collect();
	let page = task_page(&mut scope, &[Uuid::from_u128(1)], 50)
		.await
		.unwrap();
	assert_eq!(page.tasks.len(), 500);
	assert_eq!(page.tasks[0].id, Uuid::from_u128(850));
	assert_eq!(page.tasks[499].id, Uuid::from_u128(1349));
	assert_eq!(page.next_offset, Some(1350));
	assert_eq!(scope.task_offsets, vec![50, 550, 1050]);
}
#[rstest]
#[tokio::test]
async fn an_entire_hidden_task_page_does_not_hide_later_visible_rows(mut scope: Scope) {
	scope.tasks = (0..501).map(|id| task(id, id == 500)).collect();
	let page = task_page(&mut scope, &[Uuid::from_u128(1)], 0)
		.await
		.unwrap();
	assert_eq!(
		page.tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
		vec![Uuid::from_u128(500)]
	);
	assert_eq!(page.next_offset, None);
	assert_eq!(scope.task_offsets, vec![0, 500]);
}
#[rstest]
#[tokio::test]
async fn latest_events_are_disclosed_oldest_first_after_hidden_rows(mut scope: Scope) {
	scope.events = (1..=500).rev().map(|seq| event(seq, seq <= 250)).collect();
	let rows = latest_visible_events(&mut scope, &[Uuid::from_u128(1)], true)
		.await
		.unwrap();
	assert_eq!(
		rows.iter().map(|row| row.sequence).collect::<Vec<_>>(),
		(151..=250).collect::<Vec<_>>()
	);
	assert_eq!(
		scope.event_pages,
		vec![
			(i64::MAX, 100, true),
			(401, 100, true),
			(301, 100, true),
			(201, 100, true)
		]
	);
}
#[rstest]
#[tokio::test]
async fn one_event_scan_shares_its_run_verdicts_across_pages(mut scope: Scope) {
	scope.events = (1..=500).rev().map(|seq| event(seq, seq <= 250)).collect();
	latest_visible_events(&mut scope, &[Uuid::from_u128(1)], true)
		.await
		.unwrap();
	assert_eq!(scope.event_pages.len(), 4);
	assert_eq!(scope.verdicts_seen, (0..350).collect::<Vec<_>>());
}
#[rstest]
#[tokio::test]
async fn latest_event_scan_counts_hidden_rows_and_reduces_the_last_batch_to_the_budget(
	mut scope: Scope,
) {
	scope.events = (1..=5000).rev().map(|seq| event(seq, false)).collect();
	assert!(
		latest_visible_events(&mut scope, &[Uuid::from_u128(1)], false)
			.await
			.unwrap()
			.is_empty()
	);
	assert_eq!(scope.event_pages.len(), 42);
	assert_eq!(scope.event_pages.last(), Some(&(905, 1, false)));
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|call| **call == "event_visible")
			.count(),
		4096
	);
}
#[rstest]
#[case::empty(0)]
#[case::short(17)]
#[case::full(100)]
#[case::over(101)]
#[tokio::test]
async fn latest_visible_events_continue_only_when_older_candidates_exist(
	mut scope: Scope,
	#[case] rows: i64,
) {
	scope.events = (1..=rows).rev().map(|seq| event(seq, true)).collect();
	let page = latest_visible_events_counted(&mut scope, &[Uuid::from_u128(1)], false, i64::MAX)
		.await
		.unwrap();
	assert_eq!(page.events.len(), (rows as usize).min(100));
	assert_eq!(page.partial, rows > 100);
	if page.partial {
		let next =
			latest_visible_events_counted(&mut scope, &[Uuid::from_u128(1)], false, page.cursor)
				.await
				.unwrap();
		assert_eq!(
			next.events
				.iter()
				.map(|event| event.sequence)
				.collect::<Vec<_>>(),
			[1]
		);
		assert!(!next.partial);
	}
}
#[rstest]
#[tokio::test]
async fn latest_messages_cross_hidden_full_pages_and_keep_oldest_first_output(mut scope: Scope) {
	scope.messages = (0..350).map(|id| message(id, id >= 150)).collect();
	let (result, _) = latest_visible_messages_counted(&mut scope, Uuid::from_u128(1))
		.await
		.unwrap();
	assert_eq!(
		result.iter().map(|row| row.id).collect::<Vec<_>>(),
		(150..250).rev().map(Uuid::from_u128).collect::<Vec<_>>()
	);
	assert_eq!(scope.message_offsets, vec![0, 100, 200]);
}
#[rstest]
#[case::empty(0)]
#[case::short(99)]
#[case::full(100)]
#[case::hidden_tail(201)]
#[tokio::test]
async fn hidden_message_rows_are_scanned_until_repository_exhaustion(
	mut scope: Scope,
	#[case] count: usize,
) {
	scope.messages = (0..count).map(|id| message(id, false)).collect();
	let (messages, _) = latest_visible_messages_counted(&mut scope, Uuid::from_u128(1))
		.await
		.unwrap();
	assert!(messages.is_empty());
	assert_eq!(
		scope.message_offsets,
		(0..=count / 100)
			.map(|page| (page * 100) as u64)
			.collect::<Vec<_>>()
	);
}
#[rstest]
#[tokio::test]
async fn snapshot_rechecks_message_visibility_and_tracks_only_final_disclosure(mut scope: Scope) {
	scope.tasks = vec![task(3, true), task(2, false), task(1, true)];
	scope.messages = vec![message(12, true), message(11, false)];
	scope.events = vec![event(9, true), event(8, false)];
	scope.second_message_denied = true;
	let result = snapshot(&mut scope, Uuid::from_u128(1), None)
		.await
		.unwrap();
	assert_eq!(
		result.tasks.iter().map(|row| row.id).collect::<Vec<_>>(),
		vec![Uuid::from_u128(3), Uuid::from_u128(1)]
	);
	assert!(result.messages.is_empty());
	assert_eq!(
		result
			.events
			.iter()
			.map(|row| row.sequence)
			.collect::<Vec<_>>(),
		vec![9]
	);
	assert_eq!(scope.message_visits[&Uuid::from_u128(12)], 2);
	assert_eq!(scope.tracked.len(), 1);
	assert!(scope.tracked[0].messages.is_empty());
	assert_eq!(scope.calls.last(), Some(&"track"));
	let calls: Vec<_> = scope
		.calls
		.iter()
		.copied()
		.filter(|call| !call.ends_with("_visible") && *call != "track")
		.collect();
	assert_eq!(
		calls,
		vec![
			"thread",
			"require",
			"decide",
			"event_rows",
			"thread_row",
			"thread_tasks",
			"message_rows"
		]
	);
}
#[rstest]
#[tokio::test]
async fn denied_event_permission_keeps_other_resources_and_does_not_scan_events(mut scope: Scope) {
	scope.events_allowed = false;
	scope.events = vec![event(1, true)];
	scope.tasks = vec![task(2, true)];
	let result = snapshot_untracked(&mut scope, Uuid::from_u128(1), None)
		.await
		.unwrap();
	assert!(result.events.is_empty());
	assert_eq!(result.tasks.len(), 1);
	assert!(scope.event_pages.is_empty());
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn thread_read_denial_precedes_any_snapshot_rows_or_membership_write(mut scope: Scope) {
	scope.require_allowed = false;
	assert!(matches!(
		snapshot(&mut scope, Uuid::from_u128(1), None).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(scope.calls, vec!["thread", "require"]);
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn fitted_observation_tracks_only_the_selected_page_from_each_collection(mut scope: Scope) {
	scope.tasks = (1..=5).map(|id| task(id, true)).collect();
	scope.events = (1..=5).rev().map(|seq| event(seq, true)).collect();
	scope.messages = (1..=5).rev().map(|id| message(id, true)).collect();
	let mut tried = vec![];
	let (limit, output) = observation_fitted(&mut scope, Uuid::from_u128(1), 1, 4, |limit, _| {
		tried.push(limit);
		Ok(limit == 2)
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(tried, vec![4, 3, 2]);
	assert_eq!(limit, 2);
	assert_eq!(output["tasks"].as_array().unwrap().len(), 2);
	assert_eq!(scope.tracked.len(), 1);
	let tracked = &scope.tracked[0];
	assert_eq!(
		tracked.tasks.iter().map(|row| row.id).collect::<Vec<_>>(),
		vec![Uuid::from_u128(2), Uuid::from_u128(3)]
	);
	assert_eq!(
		tracked
			.events
			.iter()
			.map(|row| row.sequence)
			.collect::<Vec<_>>(),
		vec![4, 3]
	);
	assert_eq!(
		tracked
			.messages
			.iter()
			.map(|row| row.id)
			.collect::<Vec<_>>(),
		vec![Uuid::from_u128(4), Uuid::from_u128(3)]
	);
}
#[rstest]
#[tokio::test]
async fn an_unfittable_observation_does_not_publish_discarded_membership(mut scope: Scope) {
	scope.tasks = vec![task(1, true)];
	assert!(
		observation_fitted(&mut scope, Uuid::from_u128(1), 0, 2, |_, _| Ok(false))
			.await
			.unwrap()
			.is_none()
	);
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn fitting_failure_preserves_the_opaque_error_without_tracking(mut scope: Scope) {
	let Error::Port(error) = observation_fitted(&mut scope, Uuid::from_u128(1), 0, 2, |_, _| {
		Err(Error::Port(Box::new(std::io::Error::other("fit"))))
	})
	.await
	.unwrap_err() else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[case::ownership("thread")]
#[case::read_policy("require")]
#[case::events_policy("decide")]
#[case::event_rows("event_rows")]
#[case::thread_row("thread_row")]
#[case::tasks("thread_tasks")]
#[case::messages("message_rows")]
#[case::task_visibility("task_visible")]
#[case::message_visibility("message_visible")]
#[case::event_visibility("event_visible")]
#[case::membership("track")]
#[tokio::test]
async fn snapshot_adapter_failures_cannot_publish_partial_disclosure(
	mut scope: Scope,
	#[case] fail: &'static str,
) {
	scope.tasks = vec![task(1, true)];
	scope.messages = vec![message(1, true)];
	scope.events = vec![event(1, true)];
	scope.fail = Some(fail);
	let Error::Port(error) = snapshot(&mut scope, Uuid::from_u128(1), None)
		.await
		.unwrap_err()
	else {
		panic!("expected opaque adapter error");
	};
	assert!(error.is::<std::io::Error>());
	assert!(scope.tracked.is_empty());
	assert_eq!(scope.calls.last(), Some(&fail));
}

#[rstest]
#[tokio::test]
async fn observation_discloses_only_visible_attachment_metadata_within_the_fit(mut scope: Scope) {
	scope.messages = vec![message(2, false), message(1, true)];
	for id in [1, 2] {
		scope
			.attachments
			.push(aidash_domain::media::MessageAttachment {
				message_id: Uuid::from_u128(id),
				attachment: aidash_domain::media::ThreadAttachment {
					id: Uuid::from_u128(10 + id),
					filename: format!("{id}.png"),
					media_type: "image/png".into(),
					size_bytes: 42,
					width: Some(2),
					height: Some(3),
					duration_ms: None,
					description: None,
				},
			});
	}
	let (_, output) = observation_fitted(&mut scope, Uuid::from_u128(1), 0, 10, |_, value| {
		assert!(value.to_string().contains("1.png"));
		Ok(true)
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(output["messages"].as_array().unwrap().len(), 1);
	assert_eq!(output["messages"][0]["attachments"][0]["width"], 2);
	assert!(!output.to_string().contains("2.png"));
	assert!(!output.to_string().contains("content_bytes"));
}

#[rstest]
#[tokio::test]
async fn a_step_observation_leaves_out_and_does_not_track_the_runs_own_events(mut scope: Scope) {
	// Arrange: events 2 and 4 are the observing Run's own telemetry.
	let own = Uuid::from_u128(77);
	scope.events = (1..=5).rev().map(|seq| event(seq, true)).collect();
	for row in &mut scope.events {
		if row.sequence % 2 == 0 {
			row.data["run_id"] = json!(own);
		}
	}

	// Act
	let output = observation(&mut scope, Uuid::from_u128(1), 0, 20, Some(own))
		.await
		.unwrap();

	// Assert: rendered, counted and tracked events are the same three.
	let rendered = output["events"]
		.as_array()
		.unwrap()
		.iter()
		.map(|row| row["sequence"].as_i64().unwrap())
		.collect::<Vec<_>>();
	assert_eq!(rendered, vec![5, 3, 1]);
	assert_eq!(output["pages"]["events"]["total"], 3);
	let tracked = scope.tracked[0]
		.events
		.iter()
		.map(|row| row.sequence)
		.collect::<Vec<_>>();
	assert_eq!(tracked, rendered);

	// The observe tool's view still lists every event.
	let all = observation(&mut scope, Uuid::from_u128(1), 0, 20, None)
		.await
		.unwrap();
	assert_eq!(all["pages"]["events"]["total"], 5);
}

#[rstest]
#[tokio::test]
async fn three_unconfirmed_tasks_and_five_refusals_report_three(mut scope: Scope) {
	// Arrange: ids 0..3 wait on a silent Node, 3..8 are refused, 8..20 are visible.
	scope.tasks = (0..20).map(|id| task(id, id >= 8)).collect();
	scope.silent = (0..3).map(Uuid::from_u128).collect();
	// Act
	let page = task_page(&mut scope, &[Uuid::from_u128(1)], 0)
		.await
		.unwrap();
	// Assert
	assert_eq!(page.tasks.len(), 12);
	assert_eq!(
		page.unconfirmed,
		vec![aidash_domain::unconfirmed::Unconfirmed {
			node: SILENT_NODE.into(),
			kind: Kind::Task,
			thread_id: Uuid::from_u128(1),
			count: 3,
		}]
	);
}
#[rstest]
#[tokio::test]
async fn a_page_with_nothing_left_out_says_so_with_an_empty_list(mut scope: Scope) {
	scope.tasks = (0..4).map(|id| task(id, true)).collect();
	let page = task_page(&mut scope, &[Uuid::from_u128(1)], 0)
		.await
		.unwrap();
	assert!(page.unconfirmed.is_empty());
	assert_eq!(
		serde_json::to_value(&page).unwrap()["unconfirmed"],
		json!([])
	);
}
#[rstest]
#[tokio::test]
async fn a_snapshot_counts_tasks_artifacts_and_messages_a_silent_node_left_out(mut scope: Scope) {
	scope.tasks = (10..14).map(|id| task(id, true)).collect();
	scope.messages = (30..33).map(|id| message(id, true)).collect();
	scope.silent = [10, 11, 20, 30, 31, 32]
		.into_iter()
		.map(Uuid::from_u128)
		.collect();
	let snapshot = snapshot_untracked(&mut scope, Uuid::from_u128(1), None)
		.await
		.unwrap();
	let counts: Vec<_> = snapshot
		.unconfirmed
		.iter()
		.map(|entry| (entry.kind, entry.count))
		.collect();
	assert_eq!(counts, vec![(Kind::Task, 2), (Kind::Message, 3)]);
	assert_eq!(snapshot.tasks.len(), 2);
}
#[rstest]
#[tokio::test]
async fn run_snapshot_shows_only_content_visible_in_its_ledger(mut scope: Scope) {
	use aidash_domain::provenance::{Content, ContentKind, Ledger, Walk};
	scope.tasks = vec![task(10, true), task(11, true)];
	scope.messages = vec![message(20, true), message(21, true)];
	let mut ev_shown = event(1, true);
	ev_shown.kind = "message.created".into();
	ev_shown.data = json!({"id": Uuid::from_u128(20), "visible": true});
	let mut ev_hidden = event(2, true);
	ev_hidden.kind = "message.created".into();
	ev_hidden.data = json!({"id": Uuid::from_u128(21), "visible": true});
	let mut sibling = event(3, true);
	sibling.kind = "execution.updated".into();
	sibling.data = json!({"run_id": Uuid::from_u128(30), "visible": true});
	let mut hidden_result = event(4, true);
	hidden_result.kind = "task.completed".into();
	hidden_result.data =
		json!({"task_id": Uuid::from_u128(10), "message_id": Uuid::from_u128(21), "visible": true});
	scope.events = vec![hidden_result, sibling, ev_hidden, ev_shown];
	let mut ledger = Ledger::default();
	ledger.inputs.insert(
		Content::new(ContentKind::Task, Uuid::from_u128(10)),
		Walk::Producer,
	);
	ledger
		.outputs
		.insert(Content::new(ContentKind::Message, Uuid::from_u128(20)));
	ledger.inputs.insert(
		Content::new(ContentKind::WorkspaceEvents, Uuid::from_u128(1)),
		Walk::Producer,
	);
	scope.ledger = Some(ledger);
	let snap = snapshot_untracked(&mut scope, Uuid::from_u128(1), None)
		.await
		.unwrap();
	assert_eq!(
		snap.tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
		vec![Uuid::from_u128(10)]
	);
	assert_eq!(
		snap.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
		vec![Uuid::from_u128(20)]
	);
	assert_eq!(
		snap.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
		vec![1]
	);
}
