//! Conducted admission, lifecycle and Card reads.
use crate::{
	channel_fixtures::request,
	endpoint::{EndpointFixture, endpoint, replace_policy, subject_credential, tenant_token},
};
use aidash_server::authorization::{Authorization, identity::Actor, thread::Threads};
use serde_json::{Value, json};

// A conducted request can be opened on a Node with no Agent definitions.
async fn node_owner(app: &EndpointFixture) -> String {
	let store = &app.runtime.store;
	crate::endpoint::tenant_root_in(store.pool.fixture_driver(), "acme").await;
	let auth = Authorization {
		pool: store.pool.clone(),
	};
	auth.replace(
		"acme",
		0,
		serde_json::from_value(json!({
			"tenant":"acme", "subjects":{"alice":{"kind":"user"}},
			"policies":[{"id":"owner","effect":"allow","subjects":{"any":true},
						 "actions":["*"],"resources":{"kinds":["*"]}}]
		}))
		.unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	subject_credential(store, "acme", "alice").await
}

async fn service(app: &EndpointFixture, token: &str) -> Threads {
	let store = app.runtime.store.clone();
	let Actor::Subject(identity) = (Authorization {
		pool: store.pool.clone(),
	})
	.authenticate(token)
	.await
	.unwrap() else {
		panic!("expected subject")
	};
	Threads { store, identity }
}

#[rstest::rstest]
#[tokio::test]
async fn ended_card_accepts_one_reopen_decision_and_preserves_the_root(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = tenant_token(&app.runtime.store, "acme").await;
	let threads = service(&app, &token).await;
	let (thread, root) = threads
		.open_conducted(
			"Trip",
			"Plan the trip",
			None,
			&app.runtime.config.scratch_policy,
		)
		.await
		.unwrap();
	let path = format!("/api/nodes/{}/kanban", thread.node);
	let board = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(board.0, 200, "{}", board.1);
	assert_eq!(
		board.1["planning"]["cards"][0]["thread_id"],
		json!(thread.id)
	);
	assert!(
		threads
			.create_task(
				thread.id,
				&serde_json::from_value(
					json!({"title":"Second","description":"Second","requirements":{},"dependencies":[]})
				)
				.unwrap(),
				None
			)
			.await
			.is_err()
	);
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let store = &app.runtime.store;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	crate::endpoint::register_fixture_agent(&app, "card-worker").await;
	let agent = app
		.runtime
		.registry
		.get(&tenant, "card-worker", "1.0.0")
		.await
		.unwrap();
	crate::endpoint::approve_agent(&app.runtime, "acme", &agent).await;
	let node = aidash_domain::nodes::NodeAddress {
		deployment: store.deployment.clone(),
		node: thread.node.clone(),
	};
	let owner = aidash_server::domain::qualified_agent(&node, &agent.id, &agent.version);
	let claimed = store
		.claim(&scope, root.id, root.revision, &owner, &agent)
		.await
		.unwrap();
	store
		.transition(
			&scope,
			root.id,
			claimed.revision,
			&owner,
			aidash_domain::TaskStatus::Running,
		)
		.await
		.unwrap();
	let completion = aidash_domain::deliverable::Completion::new(
		root.id,
		"trip",
		"Book the ferry.".into(),
		None,
	);
	store
		.complete(&scope, root.id, &owner, "trip", &completion)
		.await
		.unwrap();
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	let ended = &board["ended"]["cards"][0];
	assert_eq!(ended["ending"], "completed");
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/scratch/clear", thread.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = request(
		&app,
		&token,
		"PUT",
		&format!(
			"/api/threads/{}/attachments/{}/description",
			thread.id,
			uuid::Uuid::new_v4()
		),
		json!({"description":"Changed"}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (followup, _) = threads
		.open_conducted(
			"Follow up",
			&format!("Read @T-{}", ended["number"]),
			None,
			&app.runtime.config.scratch_policy,
		)
		.await
		.unwrap();
	assert_eq!(
		threads.request_references(followup.id).await.unwrap()[0]
			.final_answer
			.as_deref(),
		Some("Book the ferry.")
	);
	for (reason, text) in [
		(Some("Open a new Thread"), "Other work"),
		(None, "Continue the trip"),
	] {
		let (status, posted) = request(
			&app,
			&token,
			"POST",
			&format!("/api/threads/{}/channel-messages", thread.id),
			json!({"content":text,"idempotency_key":uuid::Uuid::new_v4()}),
		)
		.await;
		assert_eq!(status, 200, "{posted}");
		let message = serde_json::from_value(posted["message"]["id"].clone()).unwrap();
		threads
			.decide_reopen(thread.id, message, reason)
			.await
			.unwrap();
		assert!(
			threads
				.decide_reopen(thread.id, message, reason)
				.await
				.is_err()
		);
	}
	let seen = app.runtime.store.task(&scope, root.id).await.unwrap();
	assert_eq!(seen.status, aidash_domain::TaskStatus::Open);
	assert_eq!(seen.created_by, root.created_by);
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert!(
		board["planning"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["thread_id"] == json!(thread.id))
	);
	assert!(
		store
			.snapshot(&scope, thread.id)
			.await
			.unwrap()
			.messages
			.iter()
			.any(|message| message.completion.is_some() && message.content == "Book the ferry.")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn private_card_is_absent_to_another_member_and_defaults_apply_at_creation(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	replace_policy(&app.runtime.store,"acme",json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"},"reader":{"kind":"user"},"outsider":{"kind":"user"}},"policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"read-only","effect":"deny","subjects":{"ids":["reader"]},"actions":["message.create"],"resources":{"kinds":["thread"]}},{"id":"no-node","effect":"deny","subjects":{"ids":["outsider"]},"actions":["node.use"],"resources":{"kinds":["node"]}}]})).await;
	let bob = subject_credential(&app.runtime.store, "acme", "bob").await;
	let alice = service(&app, &token).await;
	let threads = service(&app, &bob).await;
	let policy = &app.runtime.config.scratch_policy;
	let (private, _) = alice
		.open_conducted("Private", "Secret request", None, policy)
		.await
		.unwrap();
	let (status, body) = request(
		&app,
		&bob,
		"GET",
		&format!("/api/threads/{}/topology/history", private.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 404, "{body}");
	let (status,body)=request(&app,&bob,"POST",&format!("/api/threads/{}/topology/requests",private.id),
        json!({"expected_revision":0,"document":{},"changes":[],"reason":"Edit","summary":"Change the team"})).await;
	assert!(matches!(status, 403 | 404), "{body}");
	let path = format!("/api/nodes/{}/kanban", private.node);
	let (_, own) = request(&app, &token, "GET", &path, Value::Null).await;
	let hidden = own["planning"]["cards"][0]["number"].as_i64().unwrap();
	let path_topology = format!("/api/threads/{}/topology", private.id);
	let (status, topology) = request(&app, &token, "GET", &path_topology, Value::Null).await;
	assert_eq!(status, 200, "{topology}");
	assert_eq!(topology["conducted"], true);
	assert_eq!(topology["can_write"], true);
	assert!(topology.get("thread_ids").is_none());
	assert!(topology["topology"].is_null() && topology["participants"] == json!([]));
	let (status, _) = request(&app, &bob, "GET", &path_topology, Value::Null).await;
	assert_eq!(status, 404);
	for path in ["/api/threads", "/api/tasks", "/api/events?after=0", &path] {
		let (status, body) = request(&app, &bob, "GET", path, Value::Null).await;
		assert_eq!(status, 200, "{path}: {body}");
		assert!(
			!body.to_string().contains(&private.id.to_string()),
			"{body}"
		);
	}
	let search = json!({"query":"Secret request","limit":10,"max_tokens":256});
	let hidden_search = request(
		&app,
		&bob,
		"POST",
		&format!("/api/threads/{}/semantic/search", private.id),
		search.clone(),
	)
	.await;
	let missing_search = request(
		&app,
		&bob,
		"POST",
		&format!("/api/threads/{}/semantic/search", uuid::Uuid::new_v4()),
		search,
	)
	.await;
	assert_eq!(hidden_search.0, missing_search.0);
	assert!(!hidden_search.1.to_string().contains("Secret request"));
	let snapshot = |id| format!("/api/threads/{id}");
	let hidden_snapshot = request(&app, &bob, "GET", &snapshot(private.id), Value::Null).await;
	let missing_snapshot = request(
		&app,
		&bob,
		"GET",
		&snapshot(uuid::Uuid::new_v4()),
		Value::Null,
	)
	.await;
	assert_eq!(hidden_snapshot.0, missing_snapshot.0);
	let unavailable = threads
		.open_conducted("ref", &format!("See @T-{hidden}"), None, policy)
		.await
		.unwrap_err();
	let absent = threads
		.open_conducted("ref", "See @T-999999", None, policy)
		.await
		.unwrap_err();
	assert_eq!(unavailable.to_string(), absent.to_string());
	let (status, body) = request(
		&app,
		&token,
		"PUT",
		&format!("/api/nodes/{}/thread-visibility", private.node),
		json!({"node_readable":true}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (public, _) = alice
		.open_conducted("Public", "Shared request", None, policy)
		.await
		.unwrap();
	let (_, board) = request(&app, &bob, "GET", &path, Value::Null).await;
	let cards = board["planning"]["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 1);
	assert_eq!(cards[0]["thread_id"], json!(public.id));
	let reader = subject_credential(&app.runtime.store, "acme", "reader").await;
	let (status, view) = request(
		&app,
		&reader,
		"GET",
		&format!("/api/threads/{}/topology", public.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{view}");
	assert_eq!(view["can_write"], false);
	let outsider = subject_credential(&app.runtime.store, "acme", "outsider").await;
	let outsider_threads = service(&app, &outsider).await;
	assert!(outsider_threads.snapshot(public.id).await.is_err());
	for cursor in [public.id, uuid::Uuid::new_v4()] {
		let (status, body) = request(
			&app,
			&outsider,
			"GET",
			&format!("/api/threads?cursor={cursor}"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 400, "{body}");
	}

	threads
		.open_conducted(
			"ref",
			&format!("See @T-{}", cards[0]["number"]),
			None,
			policy,
		)
		.await
		.unwrap();
}

// #724: a named space lists the Cards each member may read, a Card the member
// may not read leaves no trace, and a closed Card cannot reopen once its
// space is deleted.
#[rstest::rstest]
#[tokio::test]
async fn a_named_space_lists_readable_cards_and_a_deleted_space_refuses_reopening(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let token = node_owner(&app).await;
	replace_policy(
		store,
		"acme",
		json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},
			"policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}),
	)
	.await;
	let bob = subject_credential(store, "acme", "bob").await;
	let alice = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (private, root) = alice
		.open_conducted("Private", "Secret request", None, policy)
		.await
		.unwrap();
	let (status, body) = request(
		&app,
		&token,
		"PUT",
		&format!("/api/nodes/{}/thread-visibility", private.node),
		json!({"node_readable":true}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (shared, _) = alice
		.open_conducted("Shared", "Shared request", None, policy)
		.await
		.unwrap();
	let (status, space) = request(
		&app,
		&token,
		"POST",
		"/api/scratch-spaces",
		json!({"node":private.node,"name":"Apart"}),
	)
	.await;
	assert_eq!(status, 200, "{space}");
	let space: uuid::Uuid = serde_json::from_value(space["id"].clone()).unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/scratch-spaces/{space}/members"),
		json!({"subject":"bob"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	// Both Cards were opened on the Node's space; move them to the named one.
	let pool = store.pool.fixture_driver();
	let mut tx = pool.begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	for thread in [private.id, shared.id] {
		sqlx::query("UPDATE threads SET scratch_space_id = $1 WHERE id = $2")
			.bind(space)
			.bind(thread)
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	let path = format!("/api/scratch-spaces/{space}/threads");
	let (status, own) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{own}");
	assert_eq!(own["node_default"], false);
	let ids: Vec<_> = own["cards"]
		.as_array()
		.unwrap()
		.iter()
		.map(|card| card["thread_id"].clone())
		.collect();
	assert_eq!(ids, vec![json!(shared.id), json!(private.id)]);
	assert_eq!(own["cards"][0]["column"], "planning");
	let (status, seen) = request(&app, &bob, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{seen}");
	assert_eq!(seen["cards"].as_array().unwrap().len(), 1, "{seen}");
	assert_eq!(seen["cards"][0]["thread_id"], json!(shared.id));
	assert!(!seen.to_string().contains(&private.id.to_string()));

	let (_, spaces) = request(
		&app,
		&token,
		"GET",
		&format!("/api/scratch-spaces?node={}", private.node),
		Value::Null,
	)
	.await;
	let default = spaces
		.as_array()
		.unwrap()
		.iter()
		.find(|space| space["is_default"] == true)
		.unwrap()["id"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, listed) = request(
		&app,
		&token,
		"GET",
		&format!("/api/scratch-spaces/{default}/threads"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed["node_default"], true);
	assert_eq!(listed["cards"], json!([]));

	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	store
		.abandon_task(&scope, root.id, root.revision, "Done")
		.await
		.unwrap();
	// Deleting names the running Tasks the person can see, as clearing does:
	// an unconfirmed or stale list is refused.
	let (_, listed) = request(&app, &token, "GET", &path, Value::Null).await;
	let running: Vec<String> = listed["running_tasks"]
		.as_array()
		.unwrap()
		.iter()
		.map(|task| task.as_str().unwrap().to_owned())
		.collect();
	if !running.is_empty() {
		let (status, body) = request(
			&app,
			&token,
			"DELETE",
			&format!("/api/scratch-spaces/{space}"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 409, "{body}");
	}
	let (status, body) = request(
		&app,
		&token,
		"DELETE",
		&format!(
			"/api/scratch-spaces/{space}?confirmed_tasks={}",
			uuid::Uuid::nil()
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = request(
		&app,
		&token,
		"DELETE",
		&format!(
			"/api/scratch-spaces/{space}?confirmed_tasks={}",
			running.join(",")
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, refused) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/channel-messages", private.id),
		json!({"content":"Continue","idempotency_key":uuid::Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{refused}");
	assert!(
		refused.to_string().contains("Scratch Space was deleted"),
		"{refused}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn archive_keeps_references_until_the_current_tenant_retention_expires(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (a, b) = tokio::join!(
		threads.open_conducted("Older", "古い依頼", None, policy),
		threads.open_conducted("Still open", "Continue", None, policy)
	);
	let ((thread, root), (open, _)) = (a.unwrap(), b.unwrap());
	let path = format!("/api/nodes/{}/kanban", thread.node);
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	let cards = board["planning"]["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 2);
	assert_ne!(cards[0]["number"], cards[1]["number"]);
	let number = &cards
		.iter()
		.find(|c| c["thread_id"] == json!(thread.id))
		.unwrap()["number"];
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	store
		.abandon_task(&scope, root.id, root.revision, "Done")
		.await
		.unwrap();
	let pool = store.pool.fixture_driver();
	let mut tx = pool.begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("UPDATE threads SET closed_at = now() - interval '32 days' WHERE id = $1")
		.bind(thread.id)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	aidash_server::apps::workspaces::services::thread_retention::sweep(store)
		.await
		.unwrap();
	assert!(threads.message(thread.id, "Again").await.is_err());
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert!(board["ended"]["cards"].as_array().unwrap().is_empty());
	assert_eq!(board["planning"]["cards"][0]["thread_id"], json!(open.id));
	let (with_ref, _) = threads
		.open_conducted("Followup", &format!("See @T-{number}"), None, policy)
		.await
		.unwrap();
	let snapshots = threads.request_references(with_ref.id).await.unwrap();
	assert_eq!(snapshots[0].request.as_deref(), Some("古い依頼"));
	assert_eq!(snapshots[0].title, "Older");
	assert!(snapshots[0].final_answer.is_none());
	let admin = crate::endpoint::browser_mapping(&app, "acme", "alice").await;
	let settings = "/api/tenants/acme/execution-settings";
	let (status, initial) = admin.send("GET", settings, Value::Null).await;
	assert_eq!(status, 200, "{initial}");
	assert_eq!(initial["archived_thread_retention_days"], 365);
	for days in [0, 366, 1] {
		let (status, saved) = admin
			.send(
				"PUT",
				settings,
				json!({
					"lease_recovery_limit":initial["lease_recovery_limit"],
					"expected_revision":initial["revision"], "archived_thread_retention_days":days
				}),
			)
			.await;
		if days == 1 {
			assert_eq!(status, 200, "{saved}");
			assert_eq!(saved["archived_thread_retention_days"], 1);
		} else {
			assert_eq!(status, 400, "{saved}");
		}
	}
	aidash_server::apps::workspaces::services::thread_retention::sweep(store)
		.await
		.unwrap();
	assert!(threads.snapshot(thread.id).await.is_err());
	assert!(threads.snapshot(open.id).await.is_ok());
	assert!(
		threads
			.open_conducted("Gone", &format!("See @T-{number}"), None, policy)
			.await
			.is_err()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn failed_conducted_root_stays_open_and_direct_card_follows_the_latest_root(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let direct = threads.create("Direct", None, None, policy).await.unwrap();
	let (conducted, root) = threads
		.open_conducted("Failed", "Try", None, policy)
		.await
		.unwrap();
	store
		.transition(
			&scope,
			root.id,
			root.revision,
			"alice",
			aidash_domain::TaskStatus::Failed,
		)
		.await
		.unwrap();
	let path = format!("/api/nodes/{}/kanban", direct.node);
	let (status, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{board}");
	assert!(board["doing"]["cards"].as_array().unwrap().is_empty());
	let failed = &board["stuck"]["cards"][0];
	assert_eq!(failed["thread_id"], json!(conducted.id));
	assert!(failed["closed_at"].is_null());
	let input = serde_json::from_value(json!({"title":"First","description":"Request"})).unwrap();
	let prior = threads.create_task(direct.id, &input, None).await.unwrap();
	store
		.abandon_task(&scope, prior.id, prior.revision, "Ended")
		.await
		.unwrap();
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(board["ended"]["cards"][0]["thread_id"], json!(direct.id));
	let next = threads.create_task(direct.id, &input, None).await.unwrap();
	assert_ne!(next.id, prior.id);
	let cursor = failed["number"].as_i64().unwrap();
	let (status, board) = request(
		&app,
		&token,
		"GET",
		&format!("{path}?stuck={cursor}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert_eq!(board["doing"]["cards"][0]["thread_id"], json!(direct.id));
	assert!(board["ended"]["cards"].as_array().unwrap().is_empty());
	assert!(board["stuck"]["cards"].as_array().unwrap().is_empty());

	let failed = store.task(&scope, root.id).await.unwrap();
	store
		.transition(
			&scope,
			root.id,
			failed.revision,
			"alice",
			aidash_domain::TaskStatus::Cancelled,
		)
		.await
		.unwrap();
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(board["ended"]["cards"][0]["ending"], "cancelled");
	let (status, posted) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/channel-messages", conducted.id),
		json!({"content":"Resume planning", "idempotency_key": uuid::Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let request_id = serde_json::from_value(posted["message"]["id"].clone()).unwrap();
	threads
		.decide_reopen(conducted.id, request_id, None)
		.await
		.unwrap();
	let reopened = store.task(&scope, root.id).await.unwrap();
	assert_eq!(reopened.status, aidash_domain::TaskStatus::Open);
	assert!(reopened.owner.is_none());
	let followup = serde_json::from_value(
		json!({"title":"Continue", "description":"Follow up on the request", "parent_id":root.id}),
	)
	.unwrap();
	let child = threads
		.create_task(conducted.id, &followup, None)
		.await
		.unwrap();
	assert_eq!(child.parent_id, Some(root.id));
}

#[rstest::rstest]
#[tokio::test]
async fn a_node_target_opened_over_http_is_a_direct_card(#[future] endpoint: EndpointFixture) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let node = crate::endpoint::default_node(&app.runtime.store, "acme")
		.await
		.node;
	let (status, opened) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({"title":"Node conversation","request":"Coordinate work","target_kind":"node",
            "target":{"id":node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	assert_eq!(opened["conversation"]["target_kind"], "node");
	assert!(opened["delegation"].is_null());
	let (status, board) = request(
		&app,
		&token,
		"GET",
		&format!("/api/nodes/{node}/kanban"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	let card = &board["doing"]["cards"][0];
	assert_eq!(card["thread_id"], opened["id"]);
	assert!(card.get("why").is_none());
	let id = opened["id"].as_str().unwrap();
	let (status, view) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{id}/topology"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{view}");
	assert_eq!(view["conducted"], false);
	assert_eq!(view["can_write"], true);
	assert!(view.get("thread_ids").is_none());
	assert!(view["conductor"].is_null());
	let (status, detail) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail["card_number"], card["number"]);
	assert_eq!(detail["conducted"], false);
	assert_eq!(card["conducted"], false);
}

#[rstest::rstest]
#[tokio::test]
async fn planning_cursor_continues_after_fifty_readable_cards(#[future] endpoint: EndpointFixture) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (oldest, _) = threads
		.open_conducted("First", "First request", None, policy)
		.await
		.unwrap();
	for number in 2..=51 {
		threads
			.open_conducted(
				&format!("Request {number}"),
				"Plan it",
				Some(&oldest.node),
				policy,
			)
			.await
			.unwrap();
	}
	let path = format!("/api/nodes/{}/kanban", oldest.node);
	let (status, first) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{first}");
	let page = &first["planning"];
	let cards = page["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 50);
	assert!(
		cards
			.windows(2)
			.all(|pair| pair[0]["number"].as_i64().unwrap() > pair[1]["number"].as_i64().unwrap())
	);
	assert_eq!(page["next_cursor"], cards.last().unwrap()["number"]);
	let cursor = page["next_cursor"].as_i64().unwrap();
	let (status, next) = request(
		&app,
		&token,
		"GET",
		&format!("{path}?planning={cursor}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{next}");
	let page = &next["planning"];
	assert_eq!(page["cards"].as_array().unwrap().len(), 1);
	assert_eq!(page["cards"][0]["thread_id"], json!(oldest.id));
	assert!(page["next_cursor"].is_null());
}

#[rstest::rstest]
#[tokio::test]
async fn a_request_only_start_needs_a_task_model_before_creating_a_card(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({"request":"Read the request and settle a goal."}),
	)
	.await;
	assert!((400..500).contains(&status), "{body}");
	assert!(body.to_string().contains("task_model_required"), "{body}");
}

#[rstest::rstest]
#[tokio::test]
async fn a_cluster_is_refused_as_a_registry_kind(#[future] endpoint: EndpointFixture) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/registry",
		json!({
			"id":"retired-cluster","version":"1.0.0","kind":"cluster",
			"name":{"en":"Retired cluster"},"description":{"en":"A Coordinator with members"},
			"config":{"coordinator":{"id":"research","version":"1.0.0"}}
		}),
	)
	.await;
	assert!((400..500).contains(&status), "{body}");
	assert!(
		body.to_string().contains("unsupported Registry kind"),
		"{body}"
	);
	let (status, get) = request(
		&app,
		&token,
		"GET",
		"/api/registry/retired-cluster/1.0.0",
		Value::Null,
	)
	.await;
	assert_eq!(status, 403, "{get}");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let stored = app
		.runtime
		.registry
		.get(&tenant, "retired-cluster", "1.0.0")
		.await;
	assert!(matches!(stored, Err(aidash_server::Error::NotFound(_))));
}
