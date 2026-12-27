use super::*;
use crate::{Event, Message, Task, Thread};
use chrono::Utc;
use uuid::Uuid;

fn snapshot(rows: usize) -> ThreadSnapshot {
	let thread_id = Uuid::new_v4();
	let now = Utc::now();
	ThreadSnapshot {
		next_event_cursor: None,
		partial: false,
		thread: Thread {
			scratch_space_id: uuid::Uuid::nil(),
			id: thread_id,
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			title: "\0".repeat(256),
			created_by: "subject".into(),
			completion_review: None,
			revision: 1,
			created_at: now,
		},
		tasks: (0..rows)
			.map(|_| Task {
				id: Uuid::new_v4(),
				thread_id,
				title: "\0".repeat(256),
				description: "\0".repeat(512),
				status: crate::TaskStatus::Running,
				goal: None,
				outcome: None,
				outcome_reason: None,
				requirements: json!({}),
				owner: Some("\0".repeat(256)),
				created_by: "subject".into(),
				dependencies: (0..MAX_LIMIT).map(|_| Uuid::new_v4()).collect(),
				parent_id: None,
				task_model: None,
				started_by_duty: None,
				revision: 1,
				created_at: now,
			})
			.collect(),
		events: (0..rows)
			.map(|sequence| Event {
				sequence: sequence as i64,
				id: Uuid::new_v4(),
				node: None,
				thread_id: Some(thread_id),
				kind: "\0".repeat(128),
				data: json!({}),
				created_at: now,
			})
			.collect(),
		messages: (0..rows)
			.map(|_| Message {
				causing_event: None,
				dedup_key: None,
				trace_id: None,
				completion: None,
				id: Uuid::new_v4(),
				thread_id,
				sender: "\0".repeat(256),
				content: "\0".repeat(512),
				idempotency_key: None,
				created_at: now,
				run_id: None,
			})
			.collect(),
		unconfirmed: vec![],
	}
}

#[rstest::rstest]
fn an_ordinary_observation_has_no_unconfirmed_field() {
	let value = project(&snapshot(2), 0, 2);
	assert!(value.get("unconfirmed").is_none());
	assert!(value.get("unconfirmed_note").is_none());
}

#[rstest::rstest]
fn a_snapshot_cannot_assume_the_model_has_a_reader() {
	let mut source = snapshot(1);
	let prefix = "計".repeat(512);
	source.tasks[0].description = format!("{prefix}尾");
	source.messages[0].content = "The text says … [use workspace_read]".into();

	let page = project(&source, 0, 1);

	assert_eq!(
		page["tasks"][0]["description_preview"],
		format!("{prefix}… [truncated]")
	);
	assert_eq!(
		page["messages"][0]["content_preview"],
		source.messages[0].content
	);
	assert!(!page["details"].as_str().unwrap().contains("workspace_read"));
	assert_eq!(source.tasks[0].description, format!("{prefix}尾"));
}

#[rstest::rstest]
fn an_observation_that_left_items_out_says_so_and_counts_it_when_fitting() {
	use crate::unconfirmed::{Kind, Unconfirmed};
	let mut snapshot = snapshot(1);
	let plain = project(&snapshot, 0, 1).to_string().len();
	snapshot.unconfirmed = vec![Unconfirmed {
		node: "aidash://local/brave-otter-k3m9q2xa".into(),
		kind: Kind::Task,
		thread_id: Uuid::new_v4(),
		count: 3,
	}];
	let value = project(&snapshot, 0, 1);
	assert_eq!(value["unconfirmed"][0]["count"], 3);
	assert_eq!(value["unconfirmed"][0]["kind"], "task");
	assert_eq!(value["unconfirmed_note"], UNCONFIRMED_NOTE);
	// The fitting code measures the result, so the field takes room from the page.
	assert!(value.to_string().len() > plain);
	assert!(
		fit_projection(&snapshot, 0, 1, |_, output| Ok::<bool, crate::Error>(
			output.to_string().len() <= plain
		))
		.unwrap()
		.is_none()
	);
}

#[rstest::rstest]
fn fit_projection_picks_largest_page_from_one_snapshot() {
	let snapshot = snapshot(3);
	let one = project(&snapshot, 0, 1).to_string().len();
	let two = project(&snapshot, 0, 2).to_string().len();
	let budget = one + (two - one) / 2;
	let fitted = fit_projection(&snapshot, 0, 3, |_, output| {
		Ok::<bool, crate::Error>(output.to_string().len() <= budget)
	})
	.unwrap()
	.unwrap();
	assert_eq!(fitted.0, 1);
	assert!(fitted.1.to_string().len() <= budget);
	assert_eq!(fitted.1["tasks"].as_array().unwrap().len(), 1);
}

#[rstest::rstest]
fn fit_projection_defers_when_even_one_row_cannot_fit() {
	let snapshot = snapshot(1);
	assert!(
		fit_projection(&snapshot, 0, 1, |_, _| Ok::<bool, crate::Error>(false))
			.unwrap()
			.is_none()
	);
}

fn event(sequence: i64, kind: &str, data: Value) -> Event {
	Event {
		sequence,
		id: Uuid::from_u128(1000 + sequence as u128),
		node: None,
		thread_id: None,
		kind: kind.into(),
		data,
		created_at: chrono::DateTime::<Utc>::UNIX_EPOCH,
	}
}

#[rstest::rstest]
fn a_step_view_leaves_out_the_observing_runs_own_events() {
	// Arrange: the Run's own telemetry, another Run's event and a run-less one.
	let own = Uuid::from_u128(1);
	let mut snapshot = snapshot(0);
	snapshot.events = vec![
		event(1, "execution.thinking", json!({"run_id": own})),
		event(2, "task.created", json!({"run_id": Uuid::from_u128(2)})),
		event(3, "tool.completed", json!({"run_id": own.to_string()})),
		event(4, "thread.updated", json!({})),
		event(5, "context.compacted", json!({"run_id": own, "other": 1})),
	];

	// Act
	let unfiltered = project(&snapshot, 0, DEFAULT_LIMIT);
	without_run_events(&mut snapshot, own);
	let filtered = project(&snapshot, 0, DEFAULT_LIMIT);

	// Assert: the observe tool's view keeps every event; the step view keeps
	// only the foreign and the run-less event, and counts only those.
	assert_eq!(unfiltered["events"].as_array().unwrap().len(), 5);
	let kinds = filtered["events"]
		.as_array()
		.unwrap()
		.iter()
		.map(|event| event["kind"].as_str().unwrap())
		.collect::<Vec<_>>();
	assert_eq!(kinds, ["thread.updated", "task.created"]);
	assert_eq!(filtered["pages"]["events"]["total"], 2);
}
