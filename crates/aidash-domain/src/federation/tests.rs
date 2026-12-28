use super::*;
use serde_json::json;

fn agent(config: serde_json::Value) -> Entry {
	serde_json::from_value(json!({
		"id":"qa","version":"2.1.0","kind":"agent",
		"name":{"en":"QA"},"description":{"en":"Checks work"},
		"capabilities":["review"],"tags":["quality","lint"],"languages":["en","ja"],
		"config":config
	}))
	.unwrap()
}

#[test]
fn a_card_has_only_what_a_model_chooses_an_agent_by() {
	let entry = agent(json!({
		"model":{"id":"fixture-model","version":"1.0.0"},
		"instructions":"Secret instructions",
		"bindings":[{"kind":"memory"}]
	}));
	let card = serde_json::to_value(AgentCard::from(&entry)).unwrap();
	assert_eq!(
		card,
		json!({
			"id":"qa","version":"2.1.0","kind":"agent",
			"name":{"en":"QA"},"description":{"en":"Checks work"},
			"capabilities":["review"],"tags":["quality","lint"],"languages":["en","ja"],
			"model":"fixture-model"
		})
	);
	assert!(!card.to_string().contains("Secret instructions"));
}
