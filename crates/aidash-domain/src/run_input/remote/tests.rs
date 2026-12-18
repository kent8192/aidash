use super::*;
use crate::{RunControl, RunPhase};
use rstest::{fixture, rstest};
use uuid::Uuid;

#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		home_node: "home".into(),
		agent_id: "agent".into(),
		agent_version: "1".into(),
		phase: RunPhase::Thinking,
		control: RunControl::Active,
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		lease_until: None,
		updated_at: chrono::Utc::now(),
	}
}
fn message(run: &RunMetadata, key: &str) -> Message {
	Message {
		causing_event: None,
		dedup_key: None,
		trace_id: None,
		id: Uuid::new_v4(),
		thread_id: run.thread_id,
		sender: "human".into(),
		content: "correction".into(),
		completion: None,
		idempotency_key: Some(full_key("executor", run.task_id, key)),
		created_at: run.updated_at,
		run_id: None,
	}
}

#[rstest]
fn historical_inputs_keep_qualified_identity_and_stable_order(run: RunMetadata) {
	let mut first = message(&run, "first");
	first.id = Uuid::from_u128(1);
	let mut second = message(&run, "second");
	second.id = Uuid::from_u128(2);
	let batch = historical_batch("executor", &run, vec![second, first]).unwrap();
	assert_eq!(
		batch
			.iter()
			.map(|(key, _)| key.as_str())
			.collect::<Vec<_>>(),
		["first", "second"]
	);
	assert_eq!(batch[0].1.id, Uuid::from_u128(1));
}

#[rstest]
#[case("thread", "historical run message thread changed")]
#[case("key", "historical run message key changed")]
fn historical_inputs_reject_foreign_identity(
	run: RunMetadata,
	#[case] changed: &str,
	#[case] error: &str,
) {
	let mut input = message(&run, "key");
	match changed {
		"thread" => input.thread_id = Uuid::new_v4(),
		"key" => input.idempotency_key = Some(full_key("other-node", run.task_id, "key")),
		_ => panic!("unknown fixture"),
	}
	assert_eq!(
		historical_batch("executor", &run, vec![input]).unwrap_err(),
		Error::Conflict(error.into())
	);
}

#[rstest]
#[case("thread")]
#[case("content")]
#[case("key")]
fn delivered_record_must_match_the_committed_correction(run: RunMetadata, #[case] changed: &str) {
	let mut input = message(&run, "key");
	match changed {
		"thread" => input.thread_id = Uuid::new_v4(),
		"content" => input.content = "changed".into(),
		"key" => input.idempotency_key = None,
		_ => panic!("unknown fixture"),
	}
	assert_eq!(
		validate_delivery("executor", &run, "key", "correction", &input),
		Err(Error::Conflict(
			"remote run message delivery changed".into()
		))
	);
}

#[rstest]
fn legacy_history_includes_only_corrections_for_this_run(run: RunMetadata) {
	let own = format!("human:{}:1", run.id);
	let subject = format!("subject-human:subject:{}:2", run.id);
	let other = format!("human:{}:3", Uuid::new_v4());
	let mut foreign = message(&run, &own);
	foreign.idempotency_key = Some(full_key("other-node", run.task_id, &own));
	let inputs = vec![
		message(&run, &other),
		message(&run, "ordinary"),
		message(&run, &subject),
		foreign,
		message(&run, &own),
	];
	let result = legacy_history("executor", &run, inputs);
	assert_eq!(result.len(), 2);
	assert!(result.iter().all(|item| {
		[
			full_key("executor", run.task_id, &own),
			full_key("executor", run.task_id, &subject),
		]
		.contains(item.idempotency_key.as_ref().unwrap())
	}));
}

#[rstest]
fn remote_history_preserves_subnode_result_identity_for_the_target_run(run: RunMetadata) {
	let own = format!(
		"{}{}:member-call",
		crate::run_input::SUBNODE_RESULT_PREFIX,
		run.id
	);
	let other = format!(
		"{}{}:member-call",
		crate::run_input::SUBNODE_RESULT_PREFIX,
		Uuid::new_v4()
	);
	let history = legacy_history(
		"executor",
		&run,
		vec![message(&run, &other), message(&run, &own)],
	);
	let [(key, _)] = historical_batch("executor", &run, history)
		.unwrap()
		.try_into()
		.unwrap();
	assert_eq!(key, own);
}
