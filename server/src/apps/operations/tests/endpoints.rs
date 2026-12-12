use crate::endpoint::{assert_json, endpoint, subject};
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn deployment_observations_are_restricted_to_deployment_administrators(
	endpoint: crate::endpoint::EndpointFuture,
	#[from(crate::endpoint::anonymous_client)]
	#[with(endpoint.clone())]
	_credential_client_0: crate::endpoint::ClientFuture,
) {
	// Arrange
	let app = endpoint.await;
	let alice = subject(&app, "alice", _credential_client_0.await).await;
	// Act
	let anonymous = app.anonymous.get("/api/deployment").await.unwrap();
	let denied = alice.get("/api/deployment").await.unwrap();
	// Assert
	assert_json(anonymous, 401);
	assert_json(denied, 403);
}

/// Kubernetes observations follow projected-token rotation and only expose events
/// for workloads that belong to the selected release.
#[rstest]
#[tokio::test]
async fn kubernetes_observation_recovers_with_rotated_credentials(
	endpoint: crate::endpoint::EndpointFuture,
) {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use serde_json::json;

	let app = endpoint.await;
	let api = MockServiceWorker::new();
	api.start().await;
	let directory = tempfile::tempdir().unwrap();
	let token = directory.path().join("token");
	let mut settings = (*app
		.context
		.get_singleton::<aidash_server::config::settings::ProjectSettings>()
		.unwrap())
	.clone();
	settings.kubernetes.enabled = true;
	settings.kubernetes.namespace = "test-ns".into();
	settings.kubernetes.release = "release".into();
	settings.kubernetes.endpoint = api.url();
	settings.kubernetes.token_file = token.to_str().unwrap().into();
	app.context.set_singleton(settings);

	let client = &app.deployment_administrator;
	let path = "/api/deployment";
	let unavailable = json!({"error":"Kubernetes observations unavailable; check service account and API connectivity"});
	assert_eq!(
		assert_json(client.get(path).await.unwrap(), 503),
		unavailable
	);
	assert!(api.all_calls().is_empty());
	std::fs::write(&token, "expired\n").unwrap();
	for resource in [
		"apis/apps/v1/namespaces/test-ns/deployments",
		"apis/apps/v1/namespaces/test-ns/statefulsets",
		"api/v1/namespaces/test-ns/pods",
		"api/v1/namespaces/test-ns/events",
	] {
		api.handle(
			rest::get(format!("/{resource}"))
				.header("authorization", "Bearer expired")
				.respond(
					MockResponse::json(json!({"message":"expired service account token"}))
						.with_status(401),
				),
		);
	}
	let expired = client.get(path).await.unwrap();
	assert_eq!(expired.header("retry-after"), Some("1"));
	assert_eq!(assert_json(expired, 503), unavailable);
	let calls = api.all_calls();
	assert!(!calls.is_empty());
	assert!(calls.iter().all(
		|call| call.headers.get("authorization").map(String::as_str) == Some("Bearer expired")
	));

	std::fs::write(&token, "renewed\n").unwrap();
	let metadata = |name: &str, release: &str| {
		json!({"name":name,"uid":name,"generation":2,"namespace":"test-ns",
		"labels":{"app.kubernetes.io/name":"aidash","app.kubernetes.io/instance":release,"app.kubernetes.io/component":"server"}})
	};
	for (resource, items) in [
		(
			"apis/apps/v1/namespaces/test-ns/deployments",
			json!([{"metadata":metadata("other","foreign")}]),
		),
		(
			"apis/apps/v1/namespaces/test-ns/statefulsets",
			json!([{"metadata":metadata("worker","release"),"spec":{"replicas":2},
			"status":{"observedGeneration":2,"readyReplicas":1,"updatedReplicas":1,"availableReplicas":1}}]),
		),
		(
			"api/v1/namespaces/test-ns/events",
			json!([
			{"metadata":{"namespace":"test-ns"},"involvedObject":{"uid":"worker-0","name":"worker-0"},"reason":"BackOff","count":3},
			{"metadata":{"namespace":"test-ns"},"involvedObject":{"uid":"other","name":"other"},"reason":"private"}]),
		),
	] {
		api.handle(
			rest::get(format!("/{resource}"))
				.header("authorization", "Bearer renewed")
				.expect(1)
				.respond(MockResponse::json(json!({"metadata":{},"items":items}))),
		);
	}
	let pod = json!({"metadata":metadata("worker-0","release"),"status":{"phase":"Running",
		"conditions":[{"type":"Ready","status":"False"}],
		"containerStatuses":[{"name":"worker","restartCount":3,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}]}});
	api.handle(
		rest::get("/api/v1/namespaces/test-ns/pods")
			.header("authorization", "Bearer renewed")
			.expect(2)
			.respond_with(move |request| {
				if request.url.contains("continue=next-page") {
					MockResponse::json(json!({"metadata":{},"items":[pod.clone()]}))
				} else {
					MockResponse::json(json!({"metadata":{"continue":"next-page"},"items":[]}))
				}
			}),
	);
	let snapshot = assert_json(client.get(path).await.unwrap(), 200);
	assert_eq!(snapshot["namespace"], "test-ns");
	assert_eq!(snapshot["release"], "release");
	assert_eq!(snapshot["deployments"].as_array().unwrap().len(), 1);
	let workload = &snapshot["deployments"][0];
	assert_eq!(workload["name"], "worker");
	assert_eq!(workload["desired"], 2);
	assert_eq!(workload["ready"], 1);
	assert_eq!(workload["observed"], true);
	let pods = snapshot["pods"].as_array().unwrap();
	assert_eq!(pods.len(), 1);
	assert_eq!(pods[0]["name"], "worker-0");
	assert_eq!(pods[0]["ready"], false);
	assert_eq!(pods[0]["restarts"], 3);
	assert_eq!(pods[0]["conditions"][1]["reason"], "CrashLoopBackOff");
	assert_eq!(snapshot["events"].as_array().unwrap().len(), 1);
	assert_eq!(snapshot["events"][0]["object"], "worker-0");
	assert_eq!(snapshot["events"][0]["reason"], "BackOff");
	for call in api.all_calls() {
		let url = reqwest::Url::parse(&api.url())
			.unwrap()
			.join(&call.url)
			.unwrap();
		let query: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
		assert_eq!(query["limit"], "100");
		assert_eq!(
			query.get("labelSelector").map(|s| s.as_ref()),
			(!url.path().ends_with("/events"))
				.then_some("app.kubernetes.io/name=aidash,app.kubernetes.io/instance=release")
		);
	}
	api.verify();
}

/// Bootstrap must refuse unusable secret storage before registering the server.
#[rstest]
#[tokio::test]
async fn startup_refuses_unavailable_secret_stores_before_serving(
	#[from(crate::native_database::database)] database: crate::native_database::DatabaseFuture,
	#[from(reinhardt::test::fixtures::injection_context)] context: reinhardt::InjectionContext,
) {
	use aidash_server::{bootstrap, federation::Federation};
	use serde_json::json;

	let db = database.await;
	let directory = tempfile::tempdir().unwrap();
	let fingerprint = directory.path().join("fingerprint");
	std::fs::write(&fingerprint, "test-only-fingerprint-with-at-least-32-bytes").unwrap();
	let mut settings = crate::endpoint::settings_for(&db.url);
	let default_credentials = settings.provider_credentials.clone();
	settings.provider_credentials.fingerprint_key =
		Some(serde_json::from_value(json!({"file":fingerprint})).unwrap());
	settings.provider_credentials.store =
		Some(serde_json::from_value(json!({"kind":"secret_manager"})).unwrap());
	settings.provider_credentials.broker = Some(json!({"endpoint":"https://broker.example"}));
	let reason = bootstrap::initialize(&context, &settings, db.connection.clone())
		.await
		.err()
		.expect("Community cannot issue broker capabilities");
	assert!(
		reason
			.to_string()
			.contains("Community build has no secret_manager Secret Store"),
		"{reason}"
	);
	assert!(context.get_singleton::<Federation>().is_none());

	settings.provider_credentials = default_credentials;
	let started = bootstrap::initialize(&context, &settings, db.connection.clone())
		.await
		.unwrap();
	assert!(started.store.capability_issuer.is_none());
	assert!(started.store.plan_connections.is_none());
	assert!(context.get_singleton::<Federation>().is_some());
}

/// A database policy refusal inside an admitted request signals a server
/// invariant failure. The SQL error and Tenant identifiers stay in server logs.
#[rstest]
#[tokio::test]
async fn policy_failure_on_thread_insert_is_private_and_atomic(
	endpoint: crate::endpoint::EndpointFuture,
) {
	use aidash_server::apps::workspaces::models::Thread;
	use reinhardt::db::orm::Model;
	use serde_json::json;
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let owner = app
		.database
		.owner_connection
		.clone()
		.into_postgres()
		.unwrap();
	// Force a genuine WITH CHECK violation on just this fixture database.
	sqlx::query("CREATE POLICY fixture_deny_thread ON public.threads AS RESTRICTIVE FOR INSERT WITH CHECK (false)")
		.execute(&owner).await.unwrap();
	let input = json!({
		"title":"policy check fixture", "request":"Check the database policy",
		"target_kind":"node",
		"target":{"id":aidash_domain::nodes::NodeName::derived("endpoint"),"version":"1"}
	});
	let rejected = member.post("/api/threads", &input, "json").await.unwrap();
	assert_eq!(
		assert_json(rejected, 500),
		json!({"error":"operation failed; see server logs"})
	);
	sqlx::query("DROP POLICY fixture_deny_thread ON public.threads")
		.execute(&owner)
		.await
		.unwrap();
	let created = assert_json(
		member.post("/api/threads", &input, "json").await.unwrap(),
		200,
	);
	let count = Thread::objects()
		.filter(Thread::field_title().eq("policy check fixture".to_owned()))
		.count_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert!(created["id"].is_string());
	assert_eq!(count, 1);
}
