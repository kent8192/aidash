use super::*;
use aidash_capability::tenant_secret::{Attach, Destination, SecretSubject};
use aidash_capability::{InMemorySigner, PublicKeys};
use secrecy::ExposeSecret;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const KID: &str =
	"projects/app/locations/global/keyRings/server/cryptoKeys/secret/cryptoKeyVersions/1";

fn configuration() -> SecretIssuerConfiguration {
	SecretIssuerConfiguration {
		issuer: "aidash-server".into(),
		audience: "test-tsec".into(),
		kid: KID.into(),
	}
}

fn grant() -> SecretCallGrant {
	SecretCallGrant {
		tenant: "tenant-a".into(),
		secret: Uuid::from_u128(9),
		version: "3".into(),
		destination: Destination {
			origin: "https://api.example.com".into(),
			path_prefix: "/v1/".into(),
		},
		methods: vec!["GET".into(), "POST".into()],
		attach: Attach::Header {
			name: "x-api-key".into(),
		},
		subject: SecretSubject::Run {
			run: "run-1".into(),
			call: Uuid::from_u128(10),
		},
		max_response_bytes: Some(262_144),
	}
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap()
		.as_secs()
}

#[test]
fn the_forward_base_is_the_bare_service_uri() {
	assert_eq!(
		forward_base("https://broker.run.app").unwrap().as_str(),
		"https://broker.run.app/v1/forward"
	);
	assert_eq!(
		forward_base("https://broker.run.app/").unwrap().as_str(),
		"https://broker.run.app/v1/forward"
	);
	assert_eq!(
		forward_base("http://127.0.0.1:8080").unwrap().as_str(),
		"http://127.0.0.1:8080/v1/forward"
	);
	for invalid in [
		"http://broker.run.app",
		"https://broker.run.app/api",
		"https://user@broker.run.app",
		"https://broker.run.app?x=1",
		"not a url",
	] {
		assert!(forward_base(invalid).is_err(), "{invalid}");
	}
}
