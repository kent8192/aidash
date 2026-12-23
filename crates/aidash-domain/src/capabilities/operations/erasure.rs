//! What an ended operation keeps when the Run behind it is erased.
use super::{projection::ACTIVE_OPERATION_STATES, withdrawal::AUTHORITY_WITHDRAWN};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The input and result of an ended operation without anything that the Run or
/// its tools wrote. `None` while the operation can still change. One whose
/// outcome is unknown does not change any more.
///
/// Flags, numbers and identities stay: cleanup, metering and the acknowledgement
/// of a Runner job read them.
pub fn erased(state: &str, input: &Value, result: &Value) -> Option<(Value, Value)> {
	if ACTIVE_OPERATION_STATES.contains(&state) {
		return None;
	}
	let mut kept = Map::new();
	for (name, value) in result.as_object().into_iter().flatten() {
		let value = match value {
			Value::Bool(_) | Value::Number(_) | Value::Null => value.clone(),
			Value::String(text) if text == AUTHORITY_WITHDRAWN || Uuid::parse_str(text).is_ok() => {
				value.clone()
			}
			Value::String(_) => json!("[erased]"),
			Value::Array(_) | Value::Object(_) => continue,
		};
		kept.insert(name.clone(), value);
	}
	kept.insert("erased".into(), json!(true));
	let mut routing = Map::new();
	// Cleanup finds the processes that a command left running through these.
	for name in ["runtime", "scratch_space_id"] {
		if let Some(value) = input.get(name) {
			routing.insert(name.into(), value.clone());
		}
	}
	Some((routing.into(), kept.into()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_erased_operation_keeps_what_cleanup_reads_and_no_text() {
		let exchange = Uuid::from_u128(1);
		let space = Uuid::from_u128(2);
		let input = json!({
			"runtime": "pod",
			"scratch_space_id": space,
			"command": "cat private.txt",
		});
		let result = json!({
			"termination_confirmed": true,
			"runner_acknowledged": true,
			"exit_code": 0,
			"recovered_exchange_id": exchange,
			"left_running": "tail -f private.txt",
			"preview": "private text",
			"output_file": { "path": "private.txt" },
		});
		let (kept_input, kept) = erased("completed", &input, &result).unwrap();
		assert_eq!(
			kept_input,
			json!({ "runtime": "pod", "scratch_space_id": space })
		);
		assert_eq!(
			kept,
			json!({
				"termination_confirmed": true,
				"runner_acknowledged": true,
				"exit_code": 0,
				"recovered_exchange_id": exchange,
				"left_running": "[erased]",
				"preview": "[erased]",
				"erased": true,
			})
		);
		// Erasing again changes nothing.
		assert_eq!(
			erased("completed", &kept_input, &kept),
			Some((kept_input.clone(), kept.clone()))
		);
	}

	#[test]
	fn only_an_operation_that_can_still_change_is_left_alone() {
		let result = json!({ "runner_acknowledged": false, "stdout": "private text" });
		for state in ACTIVE_OPERATION_STATES {
			assert_eq!(erased(state, &json!({}), &result), None);
		}
		// Nobody has to say how it ended, and the Runner can still acknowledge it.
		let (_, kept) = erased("uncertain", &json!({}), &result).unwrap();
		assert_eq!(
			kept,
			json!({ "runner_acknowledged": false, "stdout": "[erased]", "erased": true })
		);
	}
}
