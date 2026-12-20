use super::*;

#[test]
fn only_the_bound_delivery_can_replay_a_message_from_another_thread() {
	let thread = Uuid::new_v4();
	let mut message = crate::Message {
		completion: None,
		id: Uuid::new_v4(),
		thread_id: thread,
		sender: "participant".into(),
		content: "Here is the result.".into(),
		idempotency_key: None,
		created_at: chrono::Utc::now(),
		run_id: None,
		causing_event: None,
		dedup_key: None,
		trace_id: None,
	};
	let mut input = RunInput {
		seq: 1,
		sender: message.sender.clone(),
		content: message.content.clone(),
		idempotency_key: format!("{CHANNEL_MESSAGE_PREFIX}{}", message.id),
		message_id: Some(message.id),
		reference_only: false,
		is_data: false,
	};
	assert!(input.binds_message(thread, &message));
	message.thread_id = Uuid::new_v4();
	assert!(!input.binds_message(thread, &message));

	input.idempotency_key = format!("{TEAM_NOTICE_PREFIX}return{TEAM_FILE_EXCHANGE_SUFFIX}");
	message.idempotency_key = Some(input.idempotency_key.clone());
	assert!(!input.binds_message(thread, &message));
	input.is_data = true;
	assert!(input.is_thread_record());
	assert!(input.binds_message(thread, &message));
	message.idempotency_key = Some("other message key".into());
	assert!(!input.binds_message(thread, &message));

	input.idempotency_key = format!("{CONFIRMED_PLAN_INPUT_PREFIX}{}", Uuid::new_v4());
	assert!(!input.binds_message(thread, &message));
	input.idempotency_key = format!("{CONFIRMED_PLAN_INPUT_PREFIX}{}", message.id);
	assert!(input.is_thread_record());
	assert!(input.binds_message(thread, &message));
	input.message_id = Some(Uuid::new_v4());
	assert!(!input.binds_message(thread, &message));
	input.message_id = Some(message.id);
	message.content.push_str(" Changed.");
	assert!(!input.binds_message(thread, &message));
}

#[test]
fn wait_filter_classifies_reserved_keys_once() {
	for (key, data, wake) in [
		("background_exit:1", true, false),
		("backgroundXexit:1", false, true),
		("team-context:1", true, false),
		("subnode-result:1", true, false),
		("team-notice:confirmed-plan-input:1", true, true),
		("node-handoff-question:1", true, true),
		("channel-message:1", false, true),
		("thread-continuation:1", false, true),
		("ordinary", false, true),
	] {
		let kind = RunInputKind::classify(key);
		assert_eq!(kind.is_data(), data, "{key}");
		let input = RunInput {
			seq: 1,
			sender: String::new(),
			content: String::new(),
			idempotency_key: key.into(),
			message_id: None,
			reference_only: false,
			is_data: data,
		};
		assert_eq!(input.wakes_team(), wake, "{key}");
		assert!(kind.wakes(InputWakeFilter::Any));
	}
}
