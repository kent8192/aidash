use super::*;

#[test]
fn push_assigns_monotonic_sequences_and_rejects_disorder() {
	let mut context = Context::default();
	let event = ContextEvent::RunMessageReadRequired {
		message_ids: vec![],
	};
	context.push(event.clone());
	context.push(event);
	context.journal.inferred_through = 1;

	let stored = serde_json::to_value(&context).unwrap();
	let recovered: Context = serde_json::from_value(stored.clone()).unwrap();
	assert_eq!(recovered.history, context.history);
	assert_eq!(recovered.journal, context.journal);
	assert_eq!(recovered.unjournaled(1).next().unwrap().seq, 2);
	for seq in [0, 2, 3] {
		let mut broken = stored.clone();
		broken["history"][0]["seq"] = json!(seq);
		assert!(serde_json::from_value::<Context>(broken).is_err());
	}
	let mut ahead = stored;
	ahead["journal"]["inferred_through"] = json!(3);
	assert!(serde_json::from_value::<Context>(ahead).is_err());
}

#[test]
fn a_missing_response_cannot_be_mistaken_for_an_explicit_null() {
	let mut event = json!({"kind": "human", "request":"Continue?", "request_kind":"text"});
	assert!(serde_json::from_value::<ContextEvent>(event.clone()).is_err());
	event["response"] = Value::Null;
	assert!(serde_json::from_value::<ContextEvent>(event).is_ok());
}
