use super::*;
use crate::ports::authorization::records::ChildTaskRecord;
use aidash_domain::ForbiddenReason;
use aidash_domain::{Event, Message, Task, TaskStatus, Thread, policy::Resource};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
struct Scope {
	thread: Thread,
	task: Task,
	message: Message,
	attachments: Vec<aidash_domain::media::MessageAttachment>,
	event: Event,
	calls: Vec<&'static str>,
	reads: Vec<(Uuid, Uuid)>,
	tracked: Vec<ThreadSnapshot>,
	required: bool,
	events_allowed: bool,
	found: bool,
	visible: bool,
	children: Vec<(Uuid, String, TaskStatus)>,
	cursors: Vec<Option<Uuid>>,
	task_reads: Vec<Vec<Uuid>>,
	fail: Option<&'static str>,
	silence: Option<String>,
	ledger: Option<aidash_domain::provenance::Ledger>,
}
#[fixture]
fn scope() -> Scope {
	let now = Utc::now();
	let thread = Uuid::from_u128(1);
	Scope {
		thread: Thread {
			scratch_space_id: uuid::Uuid::nil(),
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: thread,
			title: "thread".into(),
			created_by: "subject".into(),
			completion_review: None,
			revision: 9,
			created_at: now,
		},
		task: Task {
			id: Uuid::from_u128(11),
			thread_id: thread,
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
			revision: 3,
			created_at: now,
		},
		message: Message {
			causing_event: None,
			dedup_key: None,
			trace_id: None,

			id: Uuid::from_u128(13),
			thread_id: thread,
			sender: "saved-sender".into(),
			content: "日本語\u{0000}".into(),
			completion: None,
			idempotency_key: None,
			created_at: now,
			run_id: None,
		},
		attachments: vec![],
		event: Event {
			sequence: 15,
			id: Uuid::from_u128(14),
			node: None,
			thread_id: Some(thread),
			kind: "message.created".into(),
			data: json!({"id":Uuid::from_u128(13)}),
			created_at: now,
		},
		calls: vec![],
		reads: vec![],
		tracked: vec![],
		required: true,
		events_allowed: true,
		found: true,
		visible: true,
		silence: None,
		children: vec![],
		cursors: vec![],
		task_reads: vec![],
		fail: None,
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
	fn resource(&self) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: self.thread.id.to_string(),
			attributes: json!({"owner":"saved-owner"}),
		}
	}
	async fn owned_resource(&mut self, id: Uuid) -> Result<Resource> {
		assert_eq!(id, self.thread.id);
		self.touch("thread")?;
		Ok(self.resource())
	}
	async fn required(&mut self, resource: &Resource, action: &str) -> Result<()> {
		assert_eq!(resource.attributes["owner"], "saved-owner");
		assert_eq!(action, "thread.read");
		self.touch("require")?;
		if self.required {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
}
#[async_trait]
impl ThreadRecordScope for Scope {
	async fn ledger(&mut self) -> Result<Option<aidash_domain::provenance::Ledger>> {
		Ok(self.ledger.clone())
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.owned_resource(id).await
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.required(resource, action).await
	}
	async fn decide(&mut self, _: &Resource, action: &str) -> Result<bool> {
		assert_eq!(action, "thread.events");
		self.touch("decide")?;
		Ok(self.events_allowed)
	}
	async fn thread_row(&mut self, id: Uuid) -> Result<Thread> {
		assert_eq!(id, self.thread.id);
		self.touch("thread_row")?;
		Ok(self.thread.clone())
	}
	async fn task_record(&mut self, thread: Uuid, id: Uuid) -> Result<Option<Task>> {
		self.touch("task")?;
		self.reads.push((thread, id));
		Ok(self.found.then(|| self.task.clone()))
	}
	async fn message_record(&mut self, thread: Uuid, id: Uuid) -> Result<Option<Message>> {
		self.touch("message")?;
		self.reads.push((thread, id));
		Ok(self.found.then(|| self.message.clone()))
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
	async fn attachment_record(
		&mut self,
		_: Uuid,
		id: Uuid,
	) -> Result<Option<aidash_domain::media::AttachmentRecord>> {
		Ok(self
			.attachments
			.iter()
			.find(|row| row.attachment.id == id)
			.map(|row| aidash_domain::media::AttachmentRecord {
				message_id: row.message_id,
				attachment: row.attachment.clone(),
				sha256: "digest".into(),
			}))
	}
	async fn event_record(&mut self, thread: Uuid, id: Uuid) -> Result<Option<Event>> {
		self.touch("event")?;
		self.reads.push((thread, id));
		Ok(self.found.then(|| self.event.clone()))
	}
	async fn task_visible(&mut self, row: &Task) -> Result<bool> {
		assert_eq!(row.created_by, "saved-author");
		self.touch("task_visible")?;
		Ok(self.visible)
	}
	async fn message_visible(&mut self, row: &Message) -> Result<bool> {
		assert_eq!(row.sender, "saved-sender");
		self.touch("message_visible")?;
		Ok(self.visible)
	}
	async fn event_visible(&mut self, row: &Event) -> Result<bool> {
		assert_eq!(row.sequence, 15);
		self.touch("event_visible")?;
		Ok(self.visible)
	}
	async fn track(&mut self, snapshot: &ThreadSnapshot) -> Result<()> {
		self.touch("track")?;
		self.tracked.push(snapshot.clone());
		Ok(())
	}
}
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
impl ChildSummaryScope for Scope {
	async fn ledger(&mut self) -> Result<Option<aidash_domain::provenance::Ledger>> {
		Ok(self.ledger.clone())
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.owned_resource(id).await
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.required(resource, action).await
	}
	async fn children(
		&mut self,
		thread_id: Uuid,
		parent_id: Uuid,
		after: Option<Uuid>,
	) -> Result<Vec<ChildTaskRecord>> {
		assert_eq!(thread_id, self.thread.id);
		assert_eq!(parent_id, Uuid::from_u128(99));
		self.touch("children")?;
		self.cursors.push(after);
		Ok(self
			.children
			.iter()
			.filter(|row| after.is_none_or(|after| row.0 > after))
			.take(100)
			.map(|row| ChildTaskRecord {
				outcome: None,
				outcome_reason: None,
				revision: 0,
				id: row.0,
				title: format!("task {}", row.0),
				created_by: row.1.clone(),
				status: row.2,
				dependencies: Vec::new(),
				started: false,
				abandonable: true,
			})
			.collect())
	}
	async fn visible(
		&mut self,
		resource: &Resource,
		thread: Uuid,
		_: Uuid,
		created_by: &str,
	) -> Result<bool> {
		assert_eq!(resource.attributes["owner"], "saved-owner");
		assert_eq!(thread, self.thread.id);
		self.touch("summary_visible")?;
		if created_by == "silent" {
			self.silence = Some("aidash://other/silent".into());
			return Ok(false);
		}
		Ok(created_by == "visible")
	}
	async fn track_tasks(&mut self, thread: Uuid, tasks: &[Uuid]) -> Result<()> {
		assert_eq!(thread, self.thread.id);
		self.touch("task_track")?;
		self.task_reads.push(tasks.to_vec());
		Ok(())
	}
}
#[rstest]
#[case::thread("thread", 1)]
#[case::task("task", 11)]
#[case::message("message", 13)]
#[case::event("event", 14)]
#[tokio::test]
async fn a_record_returns_the_original_serialized_value_after_exact_membership_tracking(
	mut scope: Scope,
	#[case] kind: &str,
	#[case] id: u128,
) {
	let expected = match kind {
		"thread" => json!(scope.thread),
		"task" => json!(scope.task),
		"message" => {
			let mut value = json!(scope.message);
			value["attachments"] = json!([]);
			value
		}
		_ => json!(scope.event),
	};
	let result = record(&mut scope, Uuid::from_u128(1), kind, Uuid::from_u128(id))
		.await
		.unwrap();
	assert_eq!(result, expected);
	assert_eq!(scope.tracked.len(), 1);
	let snapshot = &scope.tracked[0];
	assert_eq!(snapshot.thread.id, Uuid::from_u128(1));
	assert_eq!(snapshot.tasks.len(), usize::from(kind == "task"));
	assert_eq!(snapshot.messages.len(), usize::from(kind == "message"));
	assert_eq!(snapshot.events.len(), usize::from(kind == "event"));
	assert_eq!(scope.calls.last(), Some(&"track"));
	if kind != "thread" {
		assert_eq!(scope.reads, vec![(Uuid::from_u128(1), Uuid::from_u128(id))]);
	}
}
#[rstest]
#[case::task("task")]
#[case::message("message")]
#[case::event("event")]
#[tokio::test]
async fn missing_records_are_denied_without_a_membership_commit(
	mut scope: Scope,
	#[case] kind: &str,
) {
	scope.found = false;
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), kind, Uuid::from_u128(20)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(scope.tracked.is_empty());
	assert_eq!(scope.calls.last(), Some(&kind));
}
fn record_id(kind: &str) -> Uuid {
	Uuid::from_u128(match kind {
		"task" => 11,
		"message" => 13,
		"event" => 14,
		_ => 1,
	})
}
#[rstest]
#[case::task("task", "task_visible")]
#[case::message("message", "message_visible")]
#[case::event("event", "event_visible")]
#[tokio::test]
async fn current_record_visibility_precedes_disclosure_and_tracking(
	mut scope: Scope,
	#[case] kind: &str,
	#[case] last: &'static str,
) {
	scope.visible = false;
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), kind, record_id(kind)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(scope.tracked.is_empty());
	assert_eq!(scope.calls.last(), Some(&last));
}
#[rstest]
#[tokio::test]
async fn event_read_permission_is_checked_before_the_event_row(mut scope: Scope) {
	scope.events_allowed = false;
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), "event", Uuid::from_u128(14)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		scope.calls,
		vec!["thread", "require", "thread_row", "decide"]
	);
	assert!(scope.reads.is_empty());
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn full_thread_read_requires_the_selected_thread_identity(mut scope: Scope) {
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), "thread", Uuid::from_u128(2)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(scope.calls, vec!["thread", "require", "thread_row"]);
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn unknown_record_kind_keeps_validation_after_thread_authority(mut scope: Scope) {
	let error = record(
		&mut scope,
		Uuid::from_u128(1),
		"unknown",
		Uuid::from_u128(2),
	)
	.await
	.unwrap_err();
	assert!(matches!(error,Error::Invalid(ref message) if message=="unknown thread record kind"));
	assert_eq!(scope.calls, vec!["thread", "require", "thread_row"]);
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[tokio::test]
async fn thread_read_denial_precedes_record_lookup(mut scope: Scope) {
	scope.required = false;
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), "task", Uuid::from_u128(11)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(scope.calls, vec!["thread", "require"]);
	assert!(scope.reads.is_empty());
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[case::thread("thread", "thread")]
#[case::read_policy("thread", "require")]
#[case::thread_row("thread", "thread_row")]
#[case::task("task", "task")]
#[case::task_policy("task", "task_visible")]
#[case::message("message", "message")]
#[case::message_policy("message", "message_visible")]
#[case::event_permission("event", "decide")]
#[case::event("event", "event")]
#[case::event_policy("event", "event_visible")]
#[case::journal("thread", "track")]
#[tokio::test]
async fn record_failures_keep_their_opaque_identity_without_returning_partial_records(
	mut scope: Scope,
	#[case] kind: &str,
	#[case] fail: &'static str,
) {
	scope.fail = Some(fail);
	let Error::Port(error) = record(&mut scope, Uuid::from_u128(1), kind, record_id(kind))
		.await
		.unwrap_err()
	else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert_eq!(scope.calls.last(), Some(&fail));
	assert!(scope.tracked.is_empty());
}
#[rstest]
#[case::open(TaskStatus::Open, true, false)]
#[case::claimed(TaskStatus::Claimed, true, false)]
#[case::running(TaskStatus::Running, true, false)]
#[case::completed(TaskStatus::Completed, false, false)]
#[case::failed(TaskStatus::Failed, true, true)]
#[case::blocked(TaskStatus::Blocked, true, true)]
#[case::cancelled(TaskStatus::Cancelled, true, true)]
#[case::abandoned(TaskStatus::Abandoned, false, false)]
#[tokio::test]
async fn visible_child_summary_preserves_each_domain_status(
	mut scope: Scope,
	#[case] status: TaskStatus,
	#[case] pending: bool,
	#[case] failed: bool,
) {
	scope.children = vec![(Uuid::from_u128(2), "visible".into(), status)];
	let summary = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert_eq!((summary.has_pending, summary.has_failed), (pending, failed));
	assert_eq!(scope.task_reads, vec![vec![Uuid::from_u128(2)]]);
}
#[rstest]
#[tokio::test]
async fn hidden_child_status_does_not_contribute_to_summary_or_membership(mut scope: Scope) {
	scope.children = vec![
		(Uuid::from_u128(2), "hidden".into(), TaskStatus::Failed),
		(Uuid::from_u128(3), "visible".into(), TaskStatus::Completed),
	];
	let summary = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert!(!summary.has_pending && !summary.has_failed);
	assert_eq!(scope.task_reads, vec![vec![Uuid::from_u128(3)]]);
}

#[rstest]
#[tokio::test]
async fn child_summary_detects_each_terminal_change_but_ignores_starting(mut scope: Scope) {
	let id = Uuid::from_u128(2);
	scope.children = vec![(id, "visible".into(), TaskStatus::Open)];
	let before = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	scope.children[0].2 = TaskStatus::Running;
	let running = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	// Starting is not a terminal change. The open child was an Unassigned
	// Task and the running one is not, so compare what the fingerprint covers.
	assert_eq!(before.terminal_fingerprint, running.terminal_fingerprint);
	assert_eq!(before.unassigned.len(), 1);
	assert!(running.unassigned.is_empty());
	scope.children[0].2 = TaskStatus::Completed;
	let one_done = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	scope
		.children
		.push((Uuid::from_u128(3), "visible".into(), TaskStatus::Completed));
	let two_done = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert_ne!(one_done, two_done);
}
#[rstest]
#[tokio::test]
async fn child_summary_advances_over_hidden_pages_and_tracks_each_visible_page(mut scope: Scope) {
	scope.children = (1..=205)
		.map(|id| {
			(
				Uuid::from_u128(id),
				if id > 150 { "visible" } else { "hidden" }.into(),
				TaskStatus::Failed,
			)
		})
		.collect();
	let summary = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert!(summary.has_pending);
	assert!(summary.has_failed);
	assert_eq!(
		scope.cursors,
		vec![None, Some(Uuid::from_u128(100)), Some(Uuid::from_u128(200))]
	);
	assert_eq!(
		scope.task_reads,
		vec![
			vec![],
			(151..=200).map(Uuid::from_u128).collect(),
			(201..=205).map(Uuid::from_u128).collect()
		]
	);
}
#[rstest]
#[case::empty(0,vec![None])]
#[case::full(100,vec![None,Some(Uuid::from_u128(100))])]
#[tokio::test]
async fn child_summary_keeps_empty_and_exact_full_page_exhaustion(
	mut scope: Scope,
	#[case] rows: u128,
	#[case] cursors: Vec<Option<Uuid>>,
) {
	scope.children = (1..=rows)
		.map(|id| (Uuid::from_u128(id), "visible".into(), TaskStatus::Completed))
		.collect();
	let summary = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert!(!summary.has_pending);
	assert!(!summary.has_failed);
	assert_eq!(scope.cursors, cursors);
	assert!(scope.task_reads.last().unwrap().is_empty());
}
#[rstest]
#[case::ownership("thread")]
#[case::permission("require")]
#[case::rows("children")]
#[case::policy("summary_visible")]
#[case::journal("task_track")]
#[tokio::test]
async fn child_summary_errors_preserve_their_opaque_identity(
	mut scope: Scope,
	#[case] fail: &'static str,
) {
	scope.children = vec![(Uuid::from_u128(2), "visible".into(), TaskStatus::Failed)];
	scope.fail = Some(fail);
	let Error::Port(error) = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap_err()
	else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert_eq!(scope.calls.last(), Some(&fail));
	assert!(scope.task_reads.is_empty());
}

#[rstest]
#[case("readable")]
#[case("denied")]
#[case("missing")]
#[case("hidden")]
#[tokio::test]
async fn summary_dependencies_recheck_messages_without_tracking(
	mut scope: Scope,
	#[case] state: &str,
) {
	match state {
		"denied" => scope.required = false,
		"missing" => scope.found = false,
		"hidden" => scope.visible = false,
		_ => {}
	}
	let thread = scope.thread.id;
	let readable = messages_readable(&mut scope, thread, [Uuid::from_u128(13)])
		.await
		.unwrap();
	assert_eq!(readable, state == "readable");
	assert!(scope.tracked.is_empty(), "a recheck records no new read");
	assert!(!scope.calls.contains(&"track"));
}

#[rstest]
#[tokio::test]
async fn message_record_includes_authorized_attachment_metadata(mut scope: Scope) {
	scope
		.attachments
		.push(aidash_domain::media::MessageAttachment {
			message_id: scope.message.id,
			attachment: aidash_domain::media::ThreadAttachment {
				id: Uuid::from_u128(99),
				filename: "sample.wav".into(),
				media_type: "audio/wav".into(),
				size_bytes: 45,
				width: None,
				height: None,
				duration_ms: Some(1000),
				description: None,
			},
		});
	let id = scope.message.id;
	let result = record(&mut scope, Uuid::from_u128(1), "message", id)
		.await
		.unwrap();
	assert_eq!(result["attachments"][0]["duration_ms"], 1000);
	assert!(result["attachments"][0].get("content").is_none());
	scope.visible = false;
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), "message", id).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
}

#[rstest]
#[tokio::test]
async fn attachment_record_requires_current_message_visibility(mut scope: Scope) {
	let id = Uuid::from_u128(99);
	let message_id = scope.message.id;
	scope
		.attachments
		.push(aidash_domain::media::MessageAttachment {
			message_id,
			attachment: aidash_domain::media::ThreadAttachment {
				id,
				filename: "image.png".into(),
				media_type: "image/png".into(),
				size_bytes: 42,
				width: Some(2),
				height: Some(3),
				duration_ms: None,
				description: None,
			},
		});
	let output = record(&mut scope, Uuid::from_u128(1), "attachment", id)
		.await
		.unwrap();
	assert_eq!(output["attachment"]["id"], json!(id));
	assert_eq!(output["message_id"], json!(message_id));
	assert_eq!(scope.tracked.last().unwrap().messages[0].id, message_id);
	assert!(output["attachment"].get("content").is_none());
	// The check of the host follows the same policy and tracks no read.
	let tracked = scope.tracked.len();
	let thread = Uuid::from_u128(1);
	let readable = readable_attachment(&mut scope, thread, id).await.unwrap();
	assert_eq!(readable.unwrap().attachment.id, id);
	let missing = readable_attachment(&mut scope, thread, Uuid::from_u128(98)).await;
	assert!(missing.unwrap().is_none());
	scope.ledger = Some(aidash_domain::provenance::Ledger::default());
	assert!(matches!(
		readable_attachment(&mut scope, thread, id).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	scope.ledger = None;
	scope.visible = false;
	assert!(matches!(
		readable_attachment(&mut scope, thread, id).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(scope.tracked.len(), tracked);
	assert!(matches!(
		record(&mut scope, thread, "attachment", id).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
}

/// A child whose check stopped at a silent Node makes the summary unknown only
/// if its status could change the summary (#770).
#[rstest]
#[case::unfinished(TaskStatus::Open, true)]
#[case::failed(TaskStatus::Failed, true)]
#[case::completed(TaskStatus::Completed, false)]
#[case::abandoned(TaskStatus::Abandoned, false)]
#[tokio::test]
async fn a_child_that_cannot_be_confirmed_blocks_the_summary_only_if_it_could_change_it(
	mut scope: Scope,
	#[case] status: TaskStatus,
	#[case] blocks: bool,
) {
	scope.children = vec![(Uuid::from_u128(5), "silent".into(), status)];
	let result = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99)).await;
	if blocks {
		assert!(matches!(
			result,
			Err(Error::NodeUnreachable { ref node, after_effect: false }) if node == "aidash://other/silent"
		));
	} else {
		let summary = result.unwrap();
		assert!(!summary.has_pending && !summary.has_failed);
	}
}

#[rstest]
#[tokio::test]
async fn a_silent_open_child_is_not_discarded_after_a_visible_open_child(mut scope: Scope) {
	scope.children = vec![
		(Uuid::from_u128(1), "visible".into(), TaskStatus::Open),
		(Uuid::from_u128(2), "silent".into(), TaskStatus::Open),
	];
	let result = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99)).await;
	assert!(
		matches!(result, Err(Error::NodeUnreachable { ref node, after_effect: false }) if node == "aidash://other/silent")
	);
}

#[rstest]
#[tokio::test]
async fn run_record_and_children_filter_by_ledger(mut scope: Scope) {
	use aidash_domain::provenance::{Content, ContentKind, Ledger, Walk};
	let mut ledger = Ledger::default();
	ledger.inputs.insert(
		Content::new(ContentKind::Task, Uuid::from_u128(1)),
		Walk::Producer,
	);
	ledger
		.outputs
		.insert(Content::new(ContentKind::Message, Uuid::from_u128(13)));
	scope.ledger = Some(ledger);
	assert!(matches!(
		record(&mut scope, Uuid::from_u128(1), "task", Uuid::from_u128(11)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(
		record(
			&mut scope,
			Uuid::from_u128(1),
			"message",
			Uuid::from_u128(13)
		)
		.await
		.is_ok()
	);
	scope.children = vec![
		(Uuid::from_u128(1), "visible".into(), TaskStatus::Open),
		(Uuid::from_u128(2), "visible".into(), TaskStatus::Open),
	];
	let summary = children(&mut scope, Uuid::from_u128(1), Uuid::from_u128(99))
		.await
		.unwrap();
	assert_eq!(summary.open_tasks, 1);
	assert_eq!(scope.task_reads, vec![vec![Uuid::from_u128(1)]]);
}
