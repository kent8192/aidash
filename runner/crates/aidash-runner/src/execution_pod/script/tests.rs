use super::*;

fn body(credential: &str) -> Value {
	let golden: Value =
		serde_json::from_str(include_str!("../../../../../fixtures/script-launch.json")).unwrap();
	let mut body = golden["run"].clone();
	body["proxy_credential"] = json!(credential);
	body
}

fn checked(body: &Value) -> Reply<Call> {
	check(serde_json::from_value(body.clone()).unwrap())
}

#[test]
fn a_credential_does_not_make_another_request() {
	let first = checked(&body("one")).unwrap();
	let second = checked(&body("two")).unwrap();
	assert_eq!(first.digest, second.digest);
	assert!(second.credential.is_some_and(|c| c.0 == "two"));
	// Nothing that is recorded or logged holds it.
	assert!(second.run.proxy_credential.is_none());
	let mut other = body("one");
	other["seconds"] = json!(601);
	assert_ne!(first.digest, checked(&other).unwrap().digest);
	other["seconds"] = json!(MAX_SECONDS + 1);
	assert!(checked(&other).is_err());
}

#[test]
fn a_record_becomes_a_receipt_only_when_its_command_ended() {
	let image = format!("sha256:{}", "a".repeat(64));
	let id = Uuid::nil();
	for (record, expected) in [
		(json!({"status":"running"}), ScriptStatus::Running),
		(
			json!({"status":"stopped","stop_pending":true}),
			ScriptStatus::Running,
		),
		(json!({"status":"stopped"}), ScriptStatus::Cancelled),
		(
			json!({"status":"stopped","stop_reason":"timed_out"}),
			ScriptStatus::TimedOut,
		),
		(json!({"status":"timed_out"}), ScriptStatus::TimedOut),
		(json!({"status":"refused"}), ScriptStatus::Cancelled),
		(json!({"status":"interrupted"}), ScriptStatus::Failed),
		(json!({"status":"cancelled"}), ScriptStatus::Failed),
	] {
		let mut record = record;
		record["image_digest"] = json!(image);
		let Ok(seen) = receipt(id, &record) else {
			panic!("no receipt for {record}")
		};
		assert_eq!(seen.status, expected, "{record}");
		assert_eq!(seen.check(id), Ok(()));
	}
	// Neither an unknown state nor an unobserved image makes a receipt.
	assert!(receipt(id, &json!({"status":"odd","image_digest":image})).is_err());
	assert!(receipt(id, &json!({"status":"timed_out"})).is_err());
}
