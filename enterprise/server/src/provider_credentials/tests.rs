// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::{Broker, cloud};
use rstest::rstest;
use serde_json::{Value, json};

const KID: &str = "projects/fixture/locations/us-central1/keyRings/capability/cryptoKeys/capability/cryptoKeyVersions/1";
const SERVER_KID: &str = "projects/fixture/locations/us-central1/keyRings/server/cryptoKeys/tenant-secret/cryptoKeyVersions/1";

fn secret_manager() -> Value {
	json!({"kind":"secret_manager","byok_project_id":"aidash-byok-fixture","environment_id":"test"})
}
fn broker(audience: &str) -> Value {
	json!({"endpoint":"https://broker.run.app/api/v1","issuer":"aidash","audience":audience,"kid":KID})
}
fn tenant_broker() -> Value {
	json!({"endpoint":"https://tenant-secret-broker.run.app","issuer":"aidash-server","audience":"test-tsec","kid":SERVER_KID})
}

#[test]
fn a_secret_manager_store_is_served_by_its_credential_broker() {
	let mut config = json!({"store":secret_manager()});
	let bare = cloud(&config, false).unwrap().unwrap();
	assert!(bare.issuer.is_none());
	assert!(bare.calls.is_none());
	assert!(bare.webhooks.is_none());
	config["broker"] = broker("test");
	assert!(cloud(&config, true).unwrap().unwrap().issuer.is_some());
	// The server has no key of its own yet, and never signs with the Worker's.
	assert!(cloud(&config, false).unwrap().unwrap().issuer.is_none());
	config["tenant_secret_broker"] = tenant_broker();
	assert!(cloud(&config, false).unwrap().unwrap().issuer.is_some());
}

#[rstest]
#[case::other_kind(json!({"kind":"vault"}), None, "invalid Secret Store")]
#[case::foreign_field(
	json!({"kind":"secret_manager","byok_project_id":"aidash-byok-fixture","environment_id":"test","master_key":{"env":"KEY"}}),
	None,
	"invalid Secret Store: unknown field `master_key`"
)]
#[case::project(
	json!({"kind":"secret_manager","byok_project_id":"byok/project","environment_id":"test"}),
	None,
	"invalid Secret Store project or environment"
)]
#[case::environment(
	json!({"kind":"secret_manager","byok_project_id":"aidash-byok-fixture","environment_id":"Test"}),
	None,
	"invalid Secret Store project or environment"
)]
#[case::audience(
	secret_manager(),
	Some(broker("other")),
	"Credential Broker audience must match the configured Secret Store environment"
)]
#[case::broker_field(secret_manager(), Some(json!({"endpoint":"https://broker.run.app/api/v1"})),
	"invalid Credential Broker: missing field `issuer`")]
#[case::clear_endpoint(secret_manager(),
	Some(json!({"endpoint":"http://broker.run.app/api/v1","issuer":"aidash","audience":"test","kid":KID})), "invalid")]
#[case::missing_store(Value::Null, Some(broker("test")), "Cloud brokers require")]
#[case::local_fallback(json!({"kind":"postgres"}), Some(broker("test")), "Cloud brokers require")]
fn invalid_store_settings_refuse_to_start(
	#[case] store: Value,
	#[case] broker: Option<Value>,
	#[case] refusal: &str,
) {
	let error = cloud(&json!({"store":store, "broker":broker}), true)
		.err()
		.unwrap();
	assert!(error.to_string().starts_with(refusal), "{error}");
}

#[test]
fn a_misspelt_broker_refuses_to_start() {
	let config = json!({"store":secret_manager(), "workspace_secret_broker":tenant_broker()});
	let error = cloud(&config, false).err().unwrap();
	assert_eq!(
		error.to_string(),
		"unknown provider_credentials setting `workspace_secret_broker`"
	);
}

#[test]
fn tenant_secret_calls_use_the_servers_key_or_the_workers_existing_key() {
	let mut config = json!({"store":secret_manager(), "tenant_secret_broker":tenant_broker()});
	let server = cloud(&config, false).unwrap().unwrap();
	assert!(server.calls.is_some());
	assert!(server.webhooks.is_some());
	assert!(cloud(&config, true).is_err());
	config["broker"] = broker("test");
	let worker = cloud(&config, true).unwrap().unwrap();
	assert!(worker.calls.is_some());
	assert!(worker.webhooks.is_none());

	let tenant: Broker = serde_json::from_value(tenant_broker()).unwrap();
	let provider: Broker = serde_json::from_value(broker("test")).unwrap();
	let server = tenant.signing(false, Some(&provider)).unwrap();
	let worker = tenant.signing(true, Some(&provider)).unwrap();
	assert_eq!(server.kid, SERVER_KID);
	assert_eq!(server.issuer, "aidash-server");
	assert_eq!(worker.kid, KID);
	assert_eq!(worker.issuer, "aidash");
	assert_eq!(worker.audience, "test-tsec");
	assert_eq!(server.audience, worker.audience);
}

#[rstest]
#[case::endpoint(
	"endpoint",
	"http://broker.run.app",
	"invalid Tenant Secret broker endpoint URL"
)]
#[case::unknown_field("extra", "value", "invalid Tenant Secret Broker")]
#[case::audience(
	"audience",
	"Test-Tsec",
	"invalid Tenant Secret Capability Token issuer configuration"
)]
#[case::shared_audience(
	"audience",
	"test",
	"Tenant Secrets require a distinct broker audience"
)]
#[case::key("kid", "not-a-key", "invalid Tenant Secret signing key version")]
fn invalid_tenant_secret_broker_settings_refuse_to_start(
	#[case] field: &str,
	#[case] value: &str,
	#[case] refusal: &str,
) {
	let mut tenant = tenant_broker();
	tenant[field] = value.into();
	let config = json!({"store":secret_manager(),"tenant_secret_broker":tenant});
	let error = cloud(&config, false).err().unwrap();
	assert!(error.to_string().starts_with(refusal), "{error}");
}
