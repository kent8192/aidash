// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::{Broker, authority, cloud};
use aidash_gcp::capability::caller::{BrokerCallers, RUN_ACTIVE};
use aidash_integrations::{Result, jwks::SigningKeys};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
use rstest::rstest;
use serde_json::{Value, json};
use std::sync::Arc;

const KID: &str = "projects/fixture/locations/us-central1/keyRings/capability/cryptoKeys/capability/cryptoKeyVersions/1";
const SERVER_KID: &str = "projects/fixture/locations/us-central1/keyRings/server/cryptoKeys/tenant-secret/cryptoKeyVersions/1";

const SERVER: &str = "https://test.aidash.example";
pub(super) const BROKER_ACCOUNT: &str = "aidash-test-broker@aidash-fixture.iam.gserviceaccount.com";
const TENANT_SECRET_ACCOUNT: &str = "aidash-test-tsec@aidash-fixture.iam.gserviceaccount.com";

struct FixtureKeys;
#[async_trait::async_trait]
impl SigningKeys for FixtureKeys {
	async fn key(&self, _: &str) -> Result<DecodingKey> {
		Ok(DecodingKey::from_rsa_pem(include_bytes!(
			"../../../crates/aidash-gcp/src/gcip/signing-test-only-public.pem"
		))
		.unwrap())
	}
}

struct GoogleIsAway;
#[async_trait::async_trait]
impl SigningKeys for GoogleIsAway {
	async fn key(&self, _: &str) -> Result<DecodingKey> {
		Err(aidash_integrations::Error::upstream(
			aidash_application::upstream::Service::Oidc,
			"fetch signing keys",
			"signing keys unavailable",
		))
	}
}

/// What the server makes of its settings, but for Google's keys.
pub(super) fn brokers() -> BrokerCallers {
	brokers_by(Arc::new(FixtureKeys))
}

pub(super) fn brokers_without_google() -> BrokerCallers {
	brokers_by(Arc::new(GoogleIsAway))
}

fn brokers_by(keys: Arc<dyn SigningKeys>) -> BrokerCallers {
	let config = json!({"store":secret_manager(),"broker":broker("test"),"tenant_secret_broker":tenant_broker()});
	let accounts = cloud(&config, false).unwrap().unwrap().callers;
	assert_eq!(accounts, [BROKER_ACCOUNT, TENANT_SECRET_ACCOUNT]);
	BrokerCallers::new(SERVER, accounts, keys).unwrap()
}

/// An ID token for this server, as Google signs it for a service account.
pub(super) fn id_token(account: &str) -> String {
	let now = chrono::Utc::now().timestamp();
	let mut header = Header::new(Algorithm::RS256);
	header.kid = Some("fixture".into());
	let claims = json!({
		"iss": "https://accounts.google.com", "aud": format!("{SERVER}{RUN_ACTIVE}"), "sub": "1034567890",
		"iat": now, "exp": now + 3600, "email": account, "email_verified": true
	});
	let key = include_bytes!("../../../crates/aidash-gcp/src/gcip/signing-test-only.pem");
	encode(&header, &claims, &EncodingKey::from_rsa_pem(key).unwrap()).unwrap()
}

fn secret_manager() -> Value {
	json!({"kind":"secret_manager","byok_project_id":"aidash-byok-fixture","environment_id":"test"})
}
fn broker(audience: &str) -> Value {
	json!({"endpoint":"https://broker.run.app/api/v1","issuer":"aidash","audience":audience,"kid":KID,"service_account":BROKER_ACCOUNT})
}
fn tenant_broker() -> Value {
	json!({"endpoint":"https://tenant-secret-broker.run.app","issuer":"aidash-server","audience":"test-tsec","kid":SERVER_KID,"service_account":TENANT_SECRET_ACCOUNT})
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
	Some(json!({"endpoint":"http://broker.run.app/api/v1","issuer":"aidash","audience":"test","kid":KID,"service_account":BROKER_ACCOUNT})), "invalid")]
#[case::unnamed_account(secret_manager(),
	Some(json!({"endpoint":"https://broker.run.app/api/v1","issuer":"aidash","audience":"test","kid":KID})),
	"invalid Credential Broker: missing field `service_account`")]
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

/// Without them the brokers would get no yes, and no Run would find out why.
#[rstest]
#[case::an_inner_address("http://aidash-server:8080", BROKER_ACCOUNT)]
#[case::no_address("", BROKER_ACCOUNT)]
#[case::a_person(SERVER, "person@example.test")]
fn a_server_that_its_brokers_cannot_ask_refuses_to_start(
	#[case] endpoint: &str,
	#[case] account: &str,
) {
	assert!(authority::admit(endpoint, vec![account.into()]).is_err());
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
