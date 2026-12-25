#![recursion_limit = "256"]
//! Conductor scenarios and the authorized state Card read.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.

use aidash_server::authorization::{Authorization, identity::Actor, thread::Threads};
use serde_json::json;

#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "conductor_scenarios.rs"]
mod scenarios;
#[path = "../../execution/tests/support/statements.rs"]
mod statements;

// Full Tenant fixture for the authorized dashboard projection.
use crate::common as state_fixture;

#[rstest::rstest]
#[tokio::test]
async fn dashboard_state_hides_a_private_card_and_its_root(
	#[future(awt)]
	#[from(state_fixture::native_application)]
	fixture: state_fixture::ApplicationFixture,
) {
	let (runtime, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, visible_task) =
		state_fixture::bootstrap_unassigned(&runtime, &app, "http://localhost:1", false, false)
			.await;
	state_fixture::replace_policy(&runtime.store, "acme", json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: runtime.store.pool.clone(),
		})
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap() else {
		panic!("expected subject");
	};
	let threads = Threads {
		store: runtime.store.clone(),
		identity,
	};
	let (private, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Private graph",
					"Hidden graph work",
					None,
					&runtime.config.scratch_policy,
				)
				.await
		}))
		.await
		.unwrap();
	let issued = state_fixture::issued_credential(&runtime.store, "acme", "bob").await;
	// Dashboard state also projects the Registry. Use this seeded Tenant to
	// check local disclosure for another Subject.
	let (status, state) =
		state_fixture::get(&app, issued["token"].as_str().unwrap(), "/api/state").await;
	assert_eq!(status, 200, "{state}");
	let state = state.to_string();
	assert!(state.contains(&visible_task.to_string()), "{state}");
	assert!(!state.contains(&private.id.to_string()));
	assert!(!state.contains(&root.id.to_string()));
	state_fixture::cleanup(runtime, &url, &schema).await;
}
