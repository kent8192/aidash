//! What an ended operation keeps when the Run behind it is erased.
use super::withdrawal::AUTHORITY_WITHDRAWN;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The input and result of an ended operation without anything that the Run or
/// its tools wrote. `None` while the operation can still change, or while the
/// Runner has to acknowledge the job that its result names.
///
/// Flags, numbers and identities stay: cleanup and metering read them.
pub fn erased(
	kind: &str,
	state: &str,
	input: &Value,
	result: &Value,
	runner_instance: Option<&str>,
) -> Option<(Value, Value)> {
	if !matches!(state, "completed" | "cancelled" | "failed" | "withdrawn")
		|| (kind == crate::external_agent::TOOL
			&& runner_instance.is_some()
			&& result["runner_acknowledged"] != true)
	{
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
	if let Some(runtime) = input.get("runtime") {
		routing.insert("runtime".into(), runtime.clone());
	}
	Some((routing.into(), kept.into()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_erased_operation_keeps_what_cleanup_reads_and_no_text() {
		let exchange = Uuid::from_u128(1);
		let input = json!({ "runtime": "pod", "command": "cat private.txt" });
		let result = json!({
			"termination_confirmed": true,
			"runner_acknowledged": true,
			"exit_code": 0,
			"recovered_exchange_id": exchange,
			"left_running": "tail -f private.txt",
			"preview": "private text",
			"output_file": { "path": "private.txt" },
		});
		let (kept_input, kept) = erased("shell", "completed", &input, &result, None).unwrap();
		assert_eq!(kept_input, json!({ "runtime": "pod" }));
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
			erased("shell", "completed", &kept_input, &kept, None),
			Some((kept_input.clone(), kept.clone()))
		);
	}

	#[test]
	fn an_operation_that_cleanup_still_needs_is_left_alone() {
		let agent = crate::external_agent::TOOL;
		let unacknowledged = json!({ "runner_acknowledged": false });
		for (kind, state, instance) in [
			("shell", "running", None),
			("shell", "uncertain", Some("runner")),
			(agent, "completed", Some("runner")),
		] {
			assert_eq!(
				erased(kind, state, &json!({}), &unacknowledged, instance),
				None
			);
		}
		assert!(erased(agent, "failed", &json!({}), &unacknowledged, None).is_some());
	}
}
