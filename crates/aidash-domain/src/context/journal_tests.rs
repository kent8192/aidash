use super::*;

fn legacy_context() -> Value {
	json!({
		"summary": "",
		"run_message_summary": "",
		"run_message_summary_seq": 0,
		"media_inferred_seq": 0,
		"history": [
			{"kind":"tool","call":{"id":"a","name":"echo","arguments":{}},"result":{"ok":true}},
			{"kind":"run_message_read_required","message_ids":[]}
		],
		"usage": null,
		"compactions": 0,
		"message_read_coverage": {},
		"message_inference_coverage": {}
	})
}

#[test]
fn push_assigns_monotonic_sequences_and_rejects_disorder() {
	let mut context: Context = serde_json::from_value(legacy_context()).unwrap();
	context.push(ContextEvent::RunMessageReadRequired {
		message_ids: vec![],
	});
	assert_eq!(context.history.last().unwrap().seq, 3);
	assert_eq!(context.unjournaled(2).count(), 1);
	let mut stored = serde_json::to_value(&context).unwrap();
	stored["history"][0]["seq"] = json!(9);
	assert!(serde_json::from_value::<Context>(stored).is_err());
}
