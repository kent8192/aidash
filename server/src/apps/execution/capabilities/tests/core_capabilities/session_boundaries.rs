use super::*;

#[rstest::rstest]
#[tokio::test]
async fn same_agent_child_and_a_separate_thread_can_run_alongside_the_parent(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let parent = admit(&c).await;
	let (status, child) = common::post(
		&c.app,
		&c.token,
		&format!("/api/threads/{}/tasks", parent.thread_id),
		json!({"title":"Child","description":"Child work","parent_id":parent.task_id}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	let (status, independent) = common::post(
		&c.app,
		&c.token,
		"/api/threads",
		json!({"title":"Independent","request":"A separate Thread","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{independent}");
	let other = &independent["task"];
	let child: Uuid = serde_json::from_value(child["id"].clone()).unwrap();
	let other: Uuid = serde_json::from_value(other["id"].clone()).unwrap();
	for id in [child, other] {
		let (status, result) = common::post(
			&c.app,
			&c.token,
			&format!("/api/tasks/{id}/delegate"),
			json!({"node_id":c.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
	}
	let mut leased = std::collections::BTreeSet::new();
	for _ in 0..3 {
		let run =
			c.f.store
				.lease_run(Uuid::new_v4(), 30)
				.await
				.unwrap()
				.unwrap();
		leased.insert(run.task_id);
	}
	assert_eq!(leased, [parent.task_id, child, other].into_iter().collect());
	c.close().await;
}

#[rstest::fixture]
async fn approver_fixture(
	#[future(awt)]
	#[from(capability_fixture)]
	#[with("aidash://approver-test")]
	core_1: CoreFixture,
) -> (CoreFixture, aidash_server::domain::Run, String) {
	let c = core_1;
	let (mut c, run) = Box::pin(configure_approvals(c)).await;
	c.policy["subjects"]["bob"]["attributes"] = json!({"capability_approver":true});
	c.policy["policies"].as_array_mut().unwrap().push(json!({"id":"requester-not-an-approver","effect":"deny","subjects":{"ids":["alice"]},"actions":["capability.approve"],"resources":{"kinds":["outbound"]}}));
	crate::common::replace_policy(&c.f.store, "acme", c.policy.clone()).await;
	let (status, credential) = async {
		(
			200_u16,
			common::issued_credential(&c.f.store, "acme", "bob").await,
		)
	}
	.await;
	assert_eq!(status, 200, "{credential}");
	(c, run, credential["token"].as_str().unwrap().to_owned())
}
#[rstest::rstest]
#[case("none", false)]
#[case("permission", false)]
#[case("attribute", false)]
#[case("permission", true)]
#[case("attribute", true)]
#[tokio::test]
async fn eligible_approver_is_rechecked_and_preserves_the_original_requester(
	#[case] withdrawal: &str,
	#[case] grant: bool,
	#[future] approver_fixture: (CoreFixture, aidash_server::domain::Run, String),
) {
	let (mut c, run, bob) = Box::pin(approver_fixture).await;
	let (status, pending) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/"}),
	)
	.await;
	assert_eq!(status, 200, "{pending}");
	// A waiting approval names nobody (ADR 0135).
	assert!(pending["decided_by"].is_null(), "{pending}");
	if grant {
		let (status,approved)=common::post(&c.app, &bob, &format!("/api/capabilities/approvals/{}/decide",pending["approval_id"].as_str().unwrap()), json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run","targets":["https://example.com"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(1)})).await;
		assert_eq!(status, 200, "{approved}");
		assert!(approved["grant_id"].is_string());
	}
	let (_, cards) = common::get(&c.app, &bob, "/api/capabilities/approvals").await;
	assert_eq!(cards["items"][0]["requester"], "alice");
	assert_eq!(cards["items"][0]["viewer_is_approver"], true);
	assert_eq!(cards["items"][0]["viewer_can_decide_inline"], false);
	let (_, requester_cards) = common::get(&c.app, &c.token, "/api/capabilities/approvals").await;
	let requester_card = requester_cards["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|card| card["id"] == pending["approval_id"])
		.unwrap();
	assert_eq!(requester_card["viewer_can_decide_inline"], false);
	let revoke = withdrawal != "none";
	if revoke {
		if withdrawal == "attribute" {
			c.policy["subjects"]["bob"]["attributes"] = json!({});
		} else {
			c.policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-approver","effect":"deny","subjects":{"ids":["bob"]},"actions":["capability.approve"],"resources":{"kinds":["outbound"]}}));
		}
		assert_eq!(
			common::post(
				&c.app,
				&common::administrator_token(&c.f.store.pool).await,
				"/api/authorization/acme",
				json!({"expected_revision":4,"bundle":c.policy})
			)
			.await
			.0,
			200
		);
	}
	let (status, cards) = common::get(&c.app, &bob, "/api/capabilities/approvals").await;
	assert_eq!(status, 200, "{cards}");
	assert_eq!(
		cards["items"].as_array().unwrap().len(),
		if revoke { 0 } else { 1 + usize::from(grant) },
		"approvers who lost the right must not see stored cards: {cards}"
	);
	let (_, owner_cards) = common::get(&c.app, &c.token, "/api/capabilities/approvals").await;
	assert_eq!(
		owner_cards["items"].as_array().unwrap().len(),
		1 + usize::from(grant),
		"owners retain their cards"
	);
	let (status,result)=common::post(&c.app, &bob, &format!("/api/capabilities/approvals/{}/decide",pending["approval_id"].as_str().unwrap()), json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run","targets":["https://example.com"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(1)})).await;
	if revoke {
		assert_eq!(status, 404, "{result}");
		let (blocked_status, blocked) = common::post(
			&c.app,
			&c.token,
			&format!("/api/executions/{}/outbound", run.id),
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/blocked"}),
		)
		.await;
		assert_eq!(blocked_status, 200, "{blocked}");
		assert_eq!(blocked["status"], "blocked", "{blocked}");
		let (status, cards) = common::get(&c.app, &c.token, "/api/capabilities/approvals").await;
		assert_eq!(status, 200, "{cards}");
		assert!(
			cards["items"]
				.as_array()
				.unwrap()
				.iter()
				.any(|card| card["state"] == "blocked" && card["decided_by"].is_null())
		);
	} else {
		assert_eq!(status, 200, "{result}");
		let (_, cards) = common::get(&c.app, &c.token, "/api/capabilities/approvals").await;
		let grant = cards["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|card| card["kind"] == "grant")
			.unwrap();
		assert_eq!(grant["requester"], "alice");
		assert_eq!(grant["decided_by"], "bob");
	}
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn approval_list_and_decision_restore_the_request_thread_context(
	#[future] approver_fixture: (CoreFixture, aidash_server::domain::Run, String),
) {
	let (c, run, bob) = Box::pin(approver_fixture).await;
	let mut policy = c.policy.clone();
	let policies = policy["policies"].as_array_mut().unwrap();
	policies.retain(|rule| rule["id"] != "approvable-outbound");
	policies.push(json!({
		"id":"outbound-request",
		"effect":"allow",
		"subjects":{"any":true},
		"actions":["capability.request"],
		"resources":{"kinds":["outbound"]}
	}));
	policies.push(json!({
		"id":"thread-bound-approver",
		"effect":"allow",
		"subjects":{"ids":["bob"]},
		"actions":["capability.approve"],
		"resources":{"kinds":["outbound"]},
		"condition":{"op":"eq","left":{"source":"resource","path":"/thread_id"},"right":{"source":"literal","value":run.thread_id}}
	}));
	crate::common::replace_policy(&c.f.store, "acme", policy.clone()).await;
	let (status, pending) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/"}),
	)
	.await;
	assert_eq!(status, 200, "{pending}");
	// A waiting approval names nobody (ADR 0135).
	assert!(pending["decided_by"].is_null(), "{pending}");
	let (status, cards) = common::get(&c.app, &bob, "/api/capabilities/approvals").await;
	assert_eq!(status, 200, "{cards}");
	assert_eq!(cards["items"][0]["requester"], "alice");
	let (status, decision) = common::post(
		&c.app,
		&bob,
		&format!(
			"/api/capabilities/approvals/{}/decide",
			pending["approval_id"].as_str().unwrap()
		),
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_once"}),
	)
	.await;
	assert_eq!(status, 200, "{decision}");
	assert_eq!(decision["state"], "approved");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn every_eligible_approver_sees_a_waiting_approval_and_a_late_one_is_told_who_decided(
	#[future] approver_fixture: (CoreFixture, aidash_server::domain::Run, String),
) {
	// Arrange: Alice may not approve her own outbound read; Bob and Carol may.
	let (mut c, run, bob) = Box::pin(approver_fixture).await;
	c.policy["subjects"]["carol"] =
		json!({"kind":"user","attributes":{"capability_approver":true}});
	crate::common::replace_policy(&c.f.store, "acme", c.policy.clone()).await;
	let carol = common::issued_credential(&c.f.store, "acme", "carol").await["token"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, pending) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/"}),
	)
	.await;
	assert_eq!(status, 200, "{pending}");
	let id = pending["approval_id"].as_str().unwrap().to_owned();
	let inbox = "/api/capabilities/approvals?state=pending&role=approver";

	// Act
	let (_, bob_inbox) = common::get(&c.app, &bob, inbox).await;
	let (_, carol_inbox) = common::get(&c.app, &carol, inbox).await;
	let (_, alice_inbox) = common::get(&c.app, &c.token, inbox).await;
	let decide = |choice: &str| json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":choice});
	let path = format!("/api/capabilities/approvals/{id}/decide");
	let (status, refused) = common::post(&c.app, &carol, &path, decide("allow_always")).await;
	assert_eq!(status, 403, "{refused}");
	let grant = json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run",
		"targets":["https://example.com"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(5)});
	let (carol_status, carol_decision) = common::post(&c.app, &carol, &path, grant).await;
	let (bob_status, bob_decision) = common::post(&c.app, &bob, &path, decide("deny")).await;
	let (_, bob_after) = common::get(&c.app, &bob, inbox).await;
	let (_, bob_all) = common::get(&c.app, &bob, "/api/capabilities/approvals").await;
	let (_, carol_all) = common::get(&c.app, &carol, "/api/capabilities/approvals").await;

	// Assert
	let offered = |page: &serde_json::Value| {
		page["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["id"] == json!(id) && card["viewer_is_approver"] == true)
	};
	assert!(offered(&bob_inbox), "{bob_inbox}");
	assert!(offered(&carol_inbox), "{carol_inbox}");
	assert!(!offered(&alice_inbox), "{alice_inbox}");
	assert_eq!(carol_status, 200, "{carol_decision}");
	assert_eq!(bob_status, 409, "{bob_decision}");
	assert_eq!(
		bob_decision["error"]["code"], "APPROVAL_ALREADY_DECIDED",
		"{bob_decision}"
	);
	assert_eq!(bob_decision["error"]["details"]["decided_by"], "carol");
	assert_eq!(bob_decision["error"]["details"]["outcome"], "allowed");
	assert!(
		!offered(&bob_after),
		"a decided approval leaves every inbox: {bob_after}"
	);
	let listed = |page: &serde_json::Value| {
		page["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["id"] == json!(id))
	};
	assert!(
		!listed(&bob_all),
		"only who decided keeps a decided approval: {bob_all}"
	);
	assert!(listed(&carol_all), "{carol_all}");
	let grant_id = carol_decision["grant_id"].as_str().unwrap();
	let revoke = format!("/api/capabilities/grants/{grant_id}/revoke");
	let decision = json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1});
	let revoked = common::post(&c.app, &bob, &revoke, decision.clone()).await;
	assert_eq!(revoked.0, 200, "{}", revoked.1);
	assert_eq!(revoked.1["state"], "revoked");
	assert_eq!(common::post(&c.app, &bob, &revoke, decision).await, revoked);
	let (status, next) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/next"}),
	)
	.await;
	assert_eq!(status, 200, "{next}");
	assert_eq!(next["status"], "approval_required");
	let expired = next["approval_id"]
		.as_str()
		.unwrap()
		.parse::<Uuid>()
		.unwrap();
	assert_eq!(
		sqlx::query(
			"UPDATE core_records SET expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' WHERE id = $1"
		)
		.bind(expired)
		.execute(c.f.store.pool.fixture_driver())
		.await
		.unwrap()
		.rows_affected(),
		1
	);
	let path = format!("/api/capabilities/approvals/{expired}/decide");
	let (status, refusal) = common::post(&c.app, &bob, &path, decide("allow_once")).await;
	assert_eq!(status, 409, "{refusal}");
	assert!(
		refusal.to_string().contains("APPROVAL_STALE_OR_EXPIRED"),
		"{refusal}"
	);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_approval_on_a_deleted_node_fails_no_approvals_list(
	#[future] approver_fixture: (CoreFixture, aidash_server::domain::Run, String),
) {
	// Arrange: Alice's outbound read waits for Bob, then its Node is deleted.
	let (c, run, bob) = Box::pin(approver_fixture).await;
	let (status, pending) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/"}),
	)
	.await;
	assert_eq!(status, 200, "{pending}");
	let id = pending["approval_id"].clone();
	sqlx::query(
		"INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,purge_failures) \
		 SELECT $1,tenant,node,CURRENT_TIMESTAMP,'deployment_administrator',CURRENT_TIMESTAMP + INTERVAL '1 day',0 \
		 FROM threads WHERE id = $2",
	)
	.bind(Uuid::new_v4())
	.bind(run.thread_id)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let listed = |page: &serde_json::Value| {
		page["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|card| card["id"] == id)
			.cloned()
	};

	// Act
	let (bob_status, bob_cards) = common::get(&c.app, &bob, "/api/capabilities/approvals").await;
	let (alice_status, alice_cards) =
		common::get(&c.app, &c.token, "/api/capabilities/approvals").await;

	// Assert: the approver skips it; its requester still sees it, undecidable.
	assert_eq!(bob_status, 200, "{bob_cards}");
	assert!(listed(&bob_cards).is_none(), "{bob_cards}");
	assert_eq!(alice_status, 200, "{alice_cards}");
	let card = listed(&alice_cards).expect("the requester keeps the card");
	assert_eq!(card["viewer_is_approver"], false, "{card}");
	assert_eq!(card["allow_always"], false, "{card}");
	c.close().await;
}
