use super::SafetyStopInput;
use crate::Error;
use crate::apps::identity::services::execution::management::ManagementRequest;
use rstest::rstest;
use serde_json::{Value, json};

fn request(body: Value) -> ManagementRequest {
	serde_json::from_value(body).expect("the request body always deserializes")
}

fn administrator() -> Value {
	json!({
		"tenant": "acme",
		"action": "pause",
		"expected_control_revision": 3,
		"reason": "runaway spend",
	})
}

#[rstest]
#[case(json!({"action": "pause", "reason": "x"}))]
#[case(json!({"action": "pause", "tenant": "acme"}))]
#[case(json!({"action": "pause", "expected_control_revision": 0}))]
fn a_subject_may_not_send_administrator_fields(#[case] body: Value) {
	assert!(matches!(
		request(body).for_subject(),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		request(administrator()).for_subject(),
		Err(Error::Invalid(_))
	));
}
