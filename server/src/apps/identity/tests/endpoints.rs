use crate::endpoint::{assert_json, endpoint, subject};
use rstest::rstest;

#[rstest]
#[case::canonical("Bearer")]
#[case::lowercase("bearer")]
#[case::mixed_case("bEaReR")]
#[tokio::test]
async fn bearer_authentication_is_request_scoped_and_deployment_administrator_routes_reject_subjects(
	endpoint: crate::endpoint::EndpointFuture,
	#[case] scheme: &str,
	#[from(crate::endpoint::anonymous_client)]
	#[with(endpoint.clone())]
	_credential_client_0: crate::endpoint::ClientFuture,
	#[from(crate::endpoint::anonymous_client)]
	#[with(endpoint.clone())]
	_invalid_client: crate::endpoint::ClientFuture,
) {
	// Arrange
	let app = endpoint.await;
	app.deployment_administrator
		.set_header(
			"Authorization",
			&format!(
				"{scheme} {}",
				crate::endpoint::administrator_token(&app.runtime.store.pool).await
			),
		)
		.await
		.unwrap();
	let alice = subject(&app, "alice", _credential_client_0.await).await;
	let invalid = _invalid_client.await;
	invalid
		.set_header("Authorization", "Bearer invalid-credential")
		.await
		.unwrap();
	// Act
	let deployment_administrator = app
		.deployment_administrator
		.get("/api/session")
		.await
		.unwrap();
	let user = alice.get("/api/session").await.unwrap();
	let denied = alice.get("/api/transactions/participants").await.unwrap();
	let transactions = alice.get("/api/transactions").await.unwrap();
	let missing = app.anonymous.get("/api/session").await.unwrap();
	let invalid = invalid.get("/api/session").await.unwrap();
	// Assert
	assert_eq!(
		deployment_administrator.header("cache-control"),
		Some("no-store")
	);
	assert_eq!(
		assert_json(deployment_administrator, 200)["access"]["kind"],
		"deployment_administrator"
	);
	assert_eq!(assert_json(user, 200)["access"]["subject"], "alice");
	assert_json(denied, 403);
	assert_eq!(assert_json(transactions, 200), serde_json::json!([]));
	assert_json(missing, 401);
	assert_json(invalid, 401);
}
