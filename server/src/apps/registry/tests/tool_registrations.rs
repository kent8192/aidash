//! Tool and Skill registration surfaces through the HTTP API: public Skill and Agent Plugin
//! imports against a GitHub-like fake, and Provider tool Bindings and approvals (ADR 0103).
#![allow(clippy::disallowed_methods)] // Fixtures and assertions read rows outside a scope.
#[path = "tool_registrations/github.rs"]
pub(crate) mod github;
#[path = "tool_registrations/imports.rs"]
mod imports;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[path = "tool_registrations/provider_tools.rs"]
mod provider_tools;
#[allow(unused_imports)]
pub(crate) use aidash_server_test_support::endpoint as support;

use aidash_domain::identity::tenancy::{ADMINISTRATORS, initial_policy};
use aidash_domain::policy::{Policy, ResourceSelector, Subject, SubjectKind, SubjectSelector};
use reinhardt::test::APIClient;
use reinhardt::test::fixtures::api_client_from_url;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use support::{EndpointFixture, assert_json, tenant_root};

/// `acme` with an `owner` Tenant Administrator and a `reader` who may only read the registry.
pub(crate) async fn tenant(fixture: &EndpointFixture) -> (Arc<APIClient>, Arc<APIClient>) {
	tenant_root(&fixture.runtime, "acme").await;
	let mut bundle = initial_policy("acme", false).unwrap();
	for (subject, groups) in [("owner", vec![ADMINISTRATORS]), ("reader", vec![])] {
		bundle.subjects.insert(
			subject.into(),
			Subject {
				kind: SubjectKind::User,
				node: None,
				groups: groups.into_iter().map(str::to_owned).collect(),
				roles: BTreeSet::new(),
				attributes: json!({}),
				enabled: true,
				delegated_by: None,
			},
		);
	}
	bundle.policies.push(Policy {
		id: "reader".into(),
		effect: aidash_domain::policy::Effect::Allow,
		subjects: SubjectSelector {
			ids: ["reader".to_owned()].into(),
			..Default::default()
		},
		actions: ["registry.read".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["*".to_owned()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	bundle.validate().unwrap();
	assert_json(
		fixture
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":0,"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let client = |subject: &'static str| async move {
		let token = support::subject_credential(&fixture.runtime.store, "acme", subject).await;
		let client = api_client_from_url(&fixture.server.url);
		client
			.set_header("Authorization", &format!("Bearer {token}"))
			.await
			.unwrap();
		Arc::new(client)
	};
	(client("owner").await, client("reader").await)
}

pub(crate) async fn post(client: &APIClient, path: &str, body: Value) -> (u16, Value) {
	let response = client.post(path, &body, "json").await.unwrap();
	(
		response.status_code(),
		response.json_value().unwrap_or(Value::Null),
	)
}

/// Asserts a 400 whose reason contains `reason`.
pub(crate) fn refused(response: (u16, Value), reason: &str) {
	let (status, body) = response;
	assert_eq!(status, 400, "expected a refusal naming {reason:?}: {body}");
	let error = body["error"].as_str().unwrap_or_default();
	assert!(error.contains(reason), "expected {reason:?} in {body}");
}
