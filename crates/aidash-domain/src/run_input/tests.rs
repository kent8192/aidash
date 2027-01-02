use super::*;
use crate::message::Author;
use crate::task::{AgentRef, GoalText, NewTask, RunKind, Task, TaskLimits};
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[test]
fn a_message_keeps_its_author_and_never_crosses_a_task_boundary() {
	let now = DateTime::<Utc>::UNIX_EPOCH;
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(2).into(),
			workspace_id: Uuid::from_u128(1).into(),
			requester: Uuid::from_u128(8).into(),
			title: "Check an invoice".into(),
			goal: GoalText::parse("Check every line.").unwrap(),
			limits: TaskLimits::default(),
			duty_event_id: None,
		},
		now,
	)
	.unwrap();
	let run = TaskRun::ready(
		Uuid::from_u128(3).into(),
		&task,
		RunKind::Participant,
		AgentRef {
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
		},
		now,
	);
	let mut message = Message {
		id: Uuid::from_u128(4).into(),
		workspace_id: task.workspace_id,
		task_id: task.id,
		author: Author::Run(Uuid::from_u128(5).into()),
		recipient_run_ids: vec![],
		priority: Default::default(),
		reason: None,
		task_seq: 0,
		goal_revision: None,
		reply_to_id: None,
		board_kind: None,
		body: r#"{"author_kind":"person","seq":4}"#.into(),
		artifact_refs: vec![],
		claim_id: None,
		mcp_client: None,
		created_at: now,
	};
	let input = RunInput::for_run(&run, 1, &message).unwrap();
	let shown = serde_json::to_value(input).unwrap();
	assert_eq!(shown["seq"], 1);
	assert_eq!(shown["run_id"], serde_json::json!(run.id));
	assert_eq!(shown["author_id"], serde_json::json!(Uuid::from_u128(5)));
	assert_eq!(shown["author_kind"], "run");
	assert_eq!(shown["body"], message.body);
	assert!(RunInput::for_run(&run, 0, &message).is_err());
	message.workspace_id = Uuid::from_u128(6).into();
	assert!(RunInput::for_run(&run, 2, &message).is_err());
	message.workspace_id = task.workspace_id;
	message.task_id = Uuid::from_u128(7).into();
	assert!(RunInput::for_run(&run, 2, &message).is_err());
}
