//! Unit tests for serializers::core.
use super::*;
use serde_json::{Value, json};

/// The application profile `deploy/helm/aidash` renders with its default limits.
fn chart_profile() -> Value {
	json!({"admission":true,"cpu":2,"idle_seconds":1800,"maximum_seconds":600,"memory_bytes":2147483648_u64,"operation_seconds":120,"output_bytes":8388608,"processes":128,"runner":{"endpoint":"http://app-execution-runner:8949","image":"reg/sandbox@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","namespace":"aidash-pr-1-sandbox","runtime_class":"aidash-gvisor-pr-1"},"storage":"/var/lib/aidash/capabilities","temporary_bytes":268435456,"working_bytes":1073741824})
}

#[test]
fn egress_profiles_require_a_runner_and_positive_cumulative_limits() {
	let mut value = chart_profile();
	value["egress"] = json!({"listen":"0.0.0.0:8950"});
	let profile: Profile = serde_json::from_value(value.clone()).unwrap();
	assert!(crate::capabilities::Runtime::new(profile).is_ok());
	let mut grouped = value.clone();
	grouped["egress"]["tenant_groups"] = json!({"acme":"dedicated"});
	assert!(
		crate::capabilities::Runtime::new(serde_json::from_value(grouped.clone()).unwrap())
			.is_err()
	);
	grouped["egress"]["in_process"] = json!(false);
	assert!(crate::capabilities::Runtime::new(serde_json::from_value(grouped).unwrap()).is_ok());
	let mut rejected = value.clone();
	rejected["runner"] = Value::Null;
	assert!(crate::capabilities::Runtime::new(serde_json::from_value(rejected).unwrap()).is_err());
	value["egress"]["limits"] = json!({"requests":0});
	assert!(crate::capabilities::Runtime::new(serde_json::from_value(value).unwrap()).is_err());
}

#[rstest::rstest]
#[case::no_gateway(None, true, true)]
#[case::separate(Some(false), true, true)]
#[case::in_process_without_store(Some(true), false, true)]
#[case::in_process_with_store(Some(true), true, false)]
fn egress_isolation_at_server_start(
	#[case] in_process: Option<bool>,
	#[case] store: bool,
	#[case] permitted: bool,
) {
	let value = match in_process {
		Some(setting) => {
			let mut value = chart_profile();
			value["egress"] = json!({"listen":"127.0.0.1:8950", "in_process":setting});
			value
		}
		// Exactly the capability profile in docker compose --profile dev config.
		None => json!({"admission":true,"storage":"/var/lib/aidash/capabilities"}),
	};
	let runtime =
		crate::capabilities::Runtime::new(serde_json::from_value(value).unwrap()).unwrap();
	assert_eq!(
		runtime.0.egress.as_ref().map(|gateway| gateway.in_process),
		in_process
	);
	let result = runtime.require_egress_isolation(store);
	assert_eq!(result.is_ok(), permitted);
	if let Err(error) = result {
		assert!(error.to_string().contains("egress.in_process=false"));
	}
}
