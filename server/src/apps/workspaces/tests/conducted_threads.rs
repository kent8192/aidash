//! Conducted admission, lifecycle and Card reads.
use super::channel_fixtures::request;
use crate::endpoint::{
	EndpointFixture, endpoint, replace_policy, subject_credential, tenant_token,
};
use aidash_server::authorization::{Authorization, identity::Actor, thread::Threads};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::scope::begin_fixture_deployment;
use aidash_server::database::test_root;
use reinhardt::query::ExprTrait as _;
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
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: store.pool.clone(),
		})
		.authenticate(outside, token)
		.await
	})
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
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Trip",
					"Plan the trip",
					None,
					&app.runtime.config.scratch_policy,
				)
				.await
		}))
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
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create_task(
					outside,
					thread.id,
					&serde_json::from_value(
						json!({"title":"Second","description":"Second","requirements":{},"dependencies":[]}),
					)
					.unwrap(),
					None,
				)
				.await
		}))
		.await
		.is_err()
	);
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let store = &app.runtime.store;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	crate::endpoint::register_fixture_agent(&app, "card-worker").await;
	let agent = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.get(outside, &tenant, "card-worker", "1.0.0")
			.await
	})
	.await
	.unwrap();
	crate::endpoint::approve_agent(&app.runtime, "acme", &agent).await;
	let node = aidash_domain::nodes::NodeAddress {
		deployment: store.deployment.clone(),
		node: thread.node.clone(),
	};
	let owner = aidash_server::domain::qualified_agent(&node, &agent.id, &agent.version);
	let claimed = aidash_server::database::test_root(async |outside| {
		store
			.claim(outside, &scope, root.id, root.revision, &owner, &agent)
			.await
	})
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
	let (followup, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Follow up",
					&format!("Read @T-{}", ended["number"]),
					None,
					&app.runtime.config.scratch_policy,
				)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.request_references(outside, followup.id).await
		}))
		.await
		.unwrap()[0]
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
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.decide_reopen(outside, thread.id, message, reason)
				.await
		}))
		.await
		.unwrap();
		assert!(
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					threads
						.decide_reopen(outside, thread.id, message, reason)
						.await
				}
			))
			.await
			.is_err()
		);
	}
	let seen = aidash_server::database::test_root(async |outside| {
		app.runtime.store.task(outside, &scope, root.id).await
	})
	.await
	.unwrap();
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
		aidash_server::database::test_root(async |outside| store
			.snapshot(outside, &scope, thread.id)
			.await)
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
	let (private, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Private", "Secret request", None, policy)
				.await
		}))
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
	let unavailable =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "ref", &format!("See @T-{hidden}"), None, policy)
				.await
		}))
		.await
		.unwrap_err();
	let absent =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "ref", "See @T-999999", None, policy)
				.await
		}))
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
	let (public, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Public", "Shared request", None, policy)
				.await
		}))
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
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			outsider_threads.snapshot(outside, public.id).await
		}))
		.await
		.is_err()
	);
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

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		threads
			.open_conducted(
				outside,
				"ref",
				&format!("See @T-{}", cards[0]["number"]),
				None,
				policy,
			)
			.await
	}))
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
	let (private, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Private", "Secret request", None, policy)
				.await
		}))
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
	let (shared, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Shared", "Shared request", None, policy)
				.await
		}))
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
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let ids = aidash_server::database::lock_order::SortedIds::new([private.id, shared.id]);
	for thread in ids.iter().copied() {
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("scratch_space_id"), space)
					.and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(thread)),
					);
			},
		)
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
	let t1 = threads.clone();
	let p1 = policy.clone();
	let t2 = threads.clone();
	let p2 = policy.clone();
	let (a, b) = tokio::join!(
		tokio::spawn(async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
				t1.open_conducted(outside, "Older", "古い依頼", None, &p1)
					.await
			}))
			.await
		}),
		tokio::spawn(async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
				t2.open_conducted(outside, "Still open", "Continue", None, &p2)
					.await
			}))
			.await
		})
	);
	let ((thread, root), (open, _)) = (a.unwrap().unwrap(), b.unwrap().unwrap());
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
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			thread.id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("closed_at"),
					reinhardt::query::Expr::cust("now() - interval '32 days'"),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(thread.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/channel-messages", thread.id),
		json!({"content":"Again","idempotency_key":uuid::Uuid::new_v4()}),
	)
	.await;
	assert!(status >= 400, "{status} {body}");
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert!(board["ended"]["cards"].as_array().unwrap().is_empty());
	assert_eq!(board["planning"]["cards"][0]["thread_id"], json!(open.id));
	let (with_ref, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Followup",
					&format!("See @T-{number}"),
					None,
					policy,
				)
				.await
		}))
		.await
		.unwrap();
	let snapshots =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.request_references(outside, with_ref.id).await
		}))
		.await
		.unwrap();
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
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, thread.id).await
		}))
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, open.id).await
		}))
		.await
		.is_ok()
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Gone", &format!("See @T-{number}"), None, policy)
				.await
		}))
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
	let direct =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.create(outside, "Direct", None, None, policy).await
		}))
		.await
		.unwrap();
	let (conducted, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Failed", "Try", None, policy)
				.await
		}))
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
	assert_eq!(failed["changed_file_count"], 0);
	assert!(failed.get("failure_premise").is_none());
	let (status, detail) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{}", conducted.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	let summary = &detail["outcome_summary"];
	assert_eq!(summary["root_task_id"], json!(root.id));
	assert_eq!(summary["card_number"], failed["number"]);
	assert!(summary["failure_premise"].is_string());
	assert!(summary.get("flow_spend_nanocredits").is_none());
	let (status, queue) =
		request(&app, &token, "GET", "/api/completion-reviews", Value::Null).await;
	assert_eq!(status, 200, "{queue}");
	assert_eq!(queue, json!([]));
	assert!(failed["closed_at"].is_null());
	let input = serde_json::from_value(json!({"title":"First","description":"Request"})).unwrap();
	let prior =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.create_task(outside, direct.id, &input, None).await
		}))
		.await
		.unwrap();
	store
		.abandon_task(&scope, prior.id, prior.revision, "Ended")
		.await
		.unwrap();
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(board["ended"]["cards"][0]["thread_id"], json!(direct.id));
	let next =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.create_task(outside, direct.id, &input, None).await
		}))
		.await
		.unwrap();
	assert_ne!(next.id, prior.id);
	let (status, detail) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{}", direct.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail["outcome_summary"]["root_task_id"], json!(next.id));
	assert_eq!(
		detail["outcome_summary"]["root_task_revision"],
		next.revision
	);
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

	let failed = aidash_server::database::test_root(async |outside| {
		store.task(outside, &scope, root.id).await
	})
	.await
	.unwrap();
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
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		threads
			.decide_reopen(outside, conducted.id, request_id, None)
			.await
	}))
	.await
	.unwrap();
	let reopened = aidash_server::database::test_root(async |outside| {
		store.task(outside, &scope, root.id).await
	})
	.await
	.unwrap();
	assert_eq!(reopened.status, aidash_domain::TaskStatus::Open);
	assert!(reopened.owner.is_none());
	let followup = serde_json::from_value(
		json!({"title":"Continue", "description":"Follow up on the request", "parent_id":root.id}),
	)
	.unwrap();
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create_task(outside, conducted.id, &followup, None)
				.await
		}))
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
	let (oldest, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "First", "First request", None, policy)
				.await
		}))
		.await
		.unwrap();
	for number in 2..=51 {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					&format!("Request {number}"),
					"Plan it",
					Some(&oldest.node),
					policy,
				)
				.await
		}))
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
	let stored = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.get(outside, &tenant, "retired-cluster", "1.0.0")
			.await
	})
	.await;
	assert!(matches!(stored, Err(aidash_server::Error::NotFound(_))));
}

// #724: a Card stays listed after it ends, with the Ended column and its
// Duty, until it is archived.
#[rstest::rstest]
#[tokio::test]
async fn a_closed_card_in_a_named_space_is_listed_as_ended_with_its_duty(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Closed", "Close it", None, policy)
				.await
		}))
		.await
		.unwrap();
	let (status, space) = request(
		&app,
		&token,
		"POST",
		"/api/scratch-spaces",
		json!({"node":thread.node,"name":"Closed space"}),
	)
	.await;
	assert_eq!(status, 200, "{space}");
	let space: uuid::Uuid = serde_json::from_value(space["id"].clone()).unwrap();
	let duty = uuid::Uuid::new_v4();
	let pool = app.runtime.store.pool.fixture_driver();
	let mut tx = begin_fixture_deployment(pool).await.unwrap();
	sqlx::query(
		"INSERT INTO duties (id, tenant, thread_id, requester, credential_id, title, mission, procedure, max_lateness_seconds, pause_after_failures, anchor, created_at, updated_at) VALUES ($1, 'acme', $2, 'alice', $3, 'Daily report', 'Report the metrics.', 'Collect and summarize.', 3600, 3, NOW(), NOW(), NOW())",
	)
	.bind(duty)
	.bind(thread.id)
	.bind(uuid::Uuid::new_v4())
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			thread.id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("scratch_space_id"), space)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(thread.id)),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(root.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("duty_id"), duty)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(root.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	app.runtime
		.store
		.abandon_task(&scope, root.id, root.revision, "Done")
		.await
		.unwrap();
	let path = format!("/api/scratch-spaces/{space}/threads");
	let (status, listed) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed["total"], 1, "{listed}");
	let cards = listed["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 1, "{listed}");
	assert_eq!(cards[0]["thread_id"], json!(thread.id));
	assert_eq!(cards[0]["column"], "ended");
	assert!(cards[0]["closed_at"].is_string(), "{listed}");
	assert_eq!(cards[0]["duty"]["id"], json!(duty));
	assert_eq!(cards[0]["duty"]["title"], "Daily report");
}

// #724: the list pages 50 readable Cards at a time with `next_cursor`, counts
// every readable Card in `total`, and leaves archived Cards out.
#[rstest::rstest]
#[tokio::test]
async fn a_named_space_pages_fifty_cards_and_leaves_archived_ones_out(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let mut ids = Vec::new();
	for number in 1..=52 {
		let (thread, _) = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				threads
					.open_conducted(
						outside,
						&format!("Request {number}"),
						"Plan it",
						None,
						policy,
					)
					.await
			},
		))
		.await
		.unwrap();
		ids.push((thread.id, thread.node));
	}
	let (status, space) = request(
		&app,
		&token,
		"POST",
		"/api/scratch-spaces",
		json!({"node":ids[0].1.clone(),"name":"Paged"}),
	)
	.await;
	assert_eq!(status, 200, "{space}");
	let space: uuid::Uuid = serde_json::from_value(space["id"].clone()).unwrap();
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let archived = ids[0].0;
	let sorted = aidash_server::database::lock_order::SortedIds::new(ids.iter().map(|(id, _)| *id));
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		sorted
			.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("scratch_space_id"), space)
				.and_where(
					reinhardt::query::Expr::col("id")
						.is_in(sorted.iter().copied().map(reinhardt::query::Expr::value)),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(archived)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("archived_at"),
					reinhardt::query::Expr::cust("NOW()"),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(archived)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let path = format!("/api/scratch-spaces/{space}/threads");
	let (status, first) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{first}");
	assert_eq!(first["total"], 51, "{first}");
	let cards = first["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 50, "{first}");
	assert!(
		cards
			.windows(2)
			.all(|pair| pair[0]["number"].as_i64().unwrap() > pair[1]["number"].as_i64().unwrap())
	);
	assert!(
		cards
			.iter()
			.all(|card| card["thread_id"] != json!(archived))
	);
	let cursor = first["next_cursor"].as_i64().unwrap();
	assert_eq!(first["next_cursor"], cards.last().unwrap()["number"]);
	let (status, second) = request(
		&app,
		&token,
		"GET",
		&format!("{path}?before={cursor}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{second}");
	// Only the first page carries the whole-space total.
	assert_eq!(second["total"], 0, "{second}");
	let cards = second["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 1, "{second}");
	assert!(second["next_cursor"].is_null());
	assert!(
		cards
			.iter()
			.all(|card| card["thread_id"] != json!(archived))
	);
}

// #724 decision 3: visibility is exactly `thread.read`. A direct Thread the
// caller may read is listed even when it is not node-readable and not theirs,
// and a running Task in a Thread they may not read is neither counted nor
// listed.
#[rstest::rstest]
#[tokio::test]
async fn reading_a_space_uses_thread_read_and_skips_unreadable_running_tasks(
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
	let (hidden, hidden_root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Hidden", "Secret request", None, policy)
				.await
		}))
		.await
		.unwrap();
	let (visible, visible_root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			alice
				.open_conducted(outside, "Visible", "Shared request", None, policy)
				.await
		}))
		.await
		.unwrap();
	// The direct Thread defaults to not node-readable. Bob may still read it
	// through `thread.read`, because a direct Thread has no member gate.
	let (status, direct) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({"title":"Direct","request":"Read me","target_kind":"node",
			"target":{"id":hidden.node.clone(),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{direct}");
	let direct: uuid::Uuid = serde_json::from_value(direct["id"].clone()).unwrap();
	let (status, space) = request(
		&app,
		&token,
		"POST",
		"/api/scratch-spaces",
		json!({"node":hidden.node.clone(),"name":"Mixed"}),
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
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let sorted =
		aidash_server::database::lock_order::SortedIds::new([hidden.id, visible.id, direct]);
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		sorted
			.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("scratch_space_id"), space)
				.and_where(
					reinhardt::query::Expr::col("id")
						.is_in(sorted.iter().copied().map(reinhardt::query::Expr::value)),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			visible.id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("node_readable"), true)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(visible.id)),
				);
		},
	)
	.await
	.unwrap();
	for (thread, task) in [(hidden.id, hidden_root.id), (visible.id, visible_root.id)] {
		let run_id = uuid::Uuid::new_v4();
		aidash_server::database::lock_order::execute_fresh_row(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"home_node",
							"node",
							"agent_id",
							"agent_version",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(run_id),
						reinhardt::query::Expr::value("acme"),
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(hidden.node.as_str()),
						reinhardt::query::Expr::value(hidden.node.as_str()),
						reinhardt::query::Expr::value("fixture"),
						reinhardt::query::Expr::value("1.0.0"),
					]);
			},
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	let path = format!("/api/scratch-spaces/{space}/threads");
	let (status, seen) = request(&app, &bob, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{seen}");
	assert_eq!(seen["total"], 2, "{seen}");
	let listed: Vec<_> = seen["cards"]
		.as_array()
		.unwrap()
		.iter()
		.map(|card| card["thread_id"].clone())
		.collect();
	assert!(listed.contains(&json!(visible.id)), "{seen}");
	assert!(listed.contains(&json!(direct)), "{seen}");
	assert!(!listed.contains(&json!(hidden.id)), "{seen}");
	assert_eq!(seen["running_tasks"], json!([visible_root.id]), "{seen}");
}

/// Mark a conducted Root Task failed through the same database path a worker
/// uses, so `record_root_failed_at` records when the Root entered failed.
async fn fail_root(app: &EndpointFixture, thread: uuid::Uuid) {
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("status"), "FAILED")
				.and_where(
					reinhardt::query::Expr::col("thread_id")
						.eq(reinhardt::query::Expr::value(thread)),
				)
				.and_where(reinhardt::query::Expr::col("parent_id").is_null());
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// Date every write in the Card of `thread` and its recorded Root failure
/// `days` ago, as if nobody had written since.
async fn idle_for(app: &EndpointFixture, thread: uuid::Uuid, days: i32) {
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"UPDATE events SET created_at = now() - make_interval(days => $2)
         WHERE thread_id IN (SELECT id FROM threads WHERE id = $1 OR card_thread_id = $1)",
	)
	.bind(thread)
	.bind(days)
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("created_at"),
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"now() - make_interval(days => ?)".into(),
						vec![reinhardt::query::Expr::value(days).into()],
					),
				)
				.value_expr(
					reinhardt::query::Alias::new("root_failed_at"),
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"CASE WHEN root_failed_at IS NULL THEN NULL ELSE now() - make_interval(days => ?) END".into(),
						vec![reinhardt::query::Expr::value(days).into()],
					),
				)
				.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(thread)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn fail_and_idle(app: &EndpointFixture, thread: uuid::Uuid, days: i32) {
	fail_root(app, thread).await;
	idle_for(app, thread, days).await;
}

/// An unanswered question bound to a Run that is no longer waiting for it and
/// that names no participant: nobody can resume the Run to answer it.
async fn orphaned_question(app: &EndpointFixture, thread: uuid::Uuid, run: uuid::Uuid) {
	let pool = app.runtime.store.pool.fixture_driver();
	let mut tx = begin_fixture_deployment(pool).await.unwrap();
	sqlx::query(
		"INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key)
         SELECT $1, tenant, id, $2, 'QUESTION', 'Which edition?', $3 FROM threads WHERE id = $4",
	)
	.bind(uuid::Uuid::new_v4())
	.bind(run)
	.bind(uuid::Uuid::new_v4().to_string())
	.bind(thread)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// Claim a Task through the fixture Agent, returning the owner it was claimed
/// for. A Run now exists for it.
async fn claim_task(app: &EndpointFixture, task: &aidash_server::domain::Task) -> String {
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	crate::endpoint::register_fixture_agent(app, "card-worker").await;
	let agent = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.get(outside, &tenant, "card-worker", "1.0.0")
			.await
	})
	.await
	.unwrap();
	crate::endpoint::approve_agent(&app.runtime, "acme", &agent).await;
	let node = aidash_domain::nodes::NodeAddress {
		deployment: store.deployment.clone(),
		node: task_node(store, task.thread_id).await,
	};
	let owner = aidash_server::domain::qualified_agent(&node, &agent.id, &agent.version);
	aidash_server::database::test_root(async |outside| {
		store
			.claim(outside, &scope, task.id, task.revision, &owner, &agent)
			.await
	})
	.await
	.unwrap();
	owner
}

/// Claim and start a Task through the fixture Agent.
async fn start_task(app: &EndpointFixture, task: &aidash_server::domain::Task) {
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let owner = claim_task(app, task).await;
	let claimed = aidash_server::database::test_root(async |outside| {
		store.task(outside, &scope, task.id).await
	})
	.await
	.unwrap();
	store
		.transition(
			&scope,
			task.id,
			claimed.revision,
			&owner,
			aidash_domain::TaskStatus::Running,
		)
		.await
		.unwrap();
}

async fn task_node(
	store: &aidash_server::store::Store,
	thread: uuid::Uuid,
) -> aidash_domain::nodes::NodeName {
	let name: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	name.parse().unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn posting_to_an_open_failed_thread_keeps_the_message_and_the_same_failed_root(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Report",
					"Check the report",
					None,
					&app.runtime.config.scratch_policy,
				)
				.await
		}))
		.await
		.unwrap();
	claim_task(&app, &root).await;
	fail_root(&app, thread.id).await;
	let path = format!("/api/threads/{}/channel-messages", thread.id);
	let body = json!({"content":"The figures have been corrected.", "idempotency_key":uuid::Uuid::new_v4()});
	let (status, first) = request(&app, &token, "POST", &path, body.clone()).await;
	assert_eq!(status, 200, "{first}");
	assert_eq!(first["message"]["content"], body["content"]);
	let (status, replay) = request(&app, &token, "POST", &path, body).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(first["message"]["id"], replay["message"]["id"]);
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let tasks = test_root(async |outside| {
		app.runtime
			.store
			.tasks(outside, &scope, Some(thread.id))
			.await
	})
	.await
	.unwrap();
	assert_eq!(tasks.len(), 1);
	assert_eq!(tasks[0].id, root.id);
	assert_eq!(tasks[0].status, aidash_domain::TaskStatus::Failed);
}

/// #1271 decision 4: a failed conducted Thread nobody writes in for 30 days
/// closes as abandoned, gives notice on its Card in the last 7 days, and a
/// write restarts the 30 days.
#[rstest::rstest]
#[tokio::test]
async fn a_failed_thread_left_idle_for_thirty_days_closes_as_abandoned(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (idle, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Idle", "Check the report", None, policy)
				.await
		}))
		.await
		.unwrap();
	let (written, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Written", "Check the plan", None, policy)
				.await
		}))
		.await
		.unwrap();
	let (soon, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Soon", "Check the dates", None, policy)
				.await
		}))
		.await
		.unwrap();
	// A Thread with an old write that failed only now must not borrow the age
	// of that write: "stayed failed" counts from the Root's failure.
	let (recent, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Recent", "Check the wording", None, policy)
				.await
		}))
		.await
		.unwrap();
	fail_and_idle(&app, idle.id, 31).await;
	fail_and_idle(&app, written.id, 31).await;
	fail_and_idle(&app, soon.id, 25).await;
	idle_for(&app, recent.id, 60).await;
	fail_root(&app, recent.id).await;
	// A recent write without a new Root Task: a person's post would continue
	// the failed Root, so the write goes straight to the store.
	store
		.message(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			written.id,
			"alice",
			"Still looking at this.",
			None,
		)
		.await
		.unwrap();

	let path = format!("/api/nodes/{}/kanban", idle.node);
	let (status, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{board}");
	let stuck = board["stuck"]["cards"].as_array().unwrap();
	let card = |id: uuid::Uuid| stuck.iter().find(|c| c["thread_id"] == json!(id)).cloned();
	let notice: chrono::DateTime<chrono::Utc> =
		serde_json::from_value(card(soon.id).expect("failed Card is stuck")["closes_at"].clone())
			.expect("the Card announces its closing");
	let expected = chrono::Utc::now() + chrono::Duration::days(5);
	assert!((notice - expected).num_minutes().abs() < 10, "{notice}");
	assert!(card(written.id).unwrap().get("closes_at").is_none());
	// Past the notice period the Card announces no future closing time.
	assert!(card(idle.id).unwrap().get("closes_at").is_none());
	assert!(card(recent.id).unwrap().get("closes_at").is_none());

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let root = |id| {
		let scope = scope.clone();
		async move {
			test_root(async |outside| store.tasks(outside, &scope, Some(id)).await)
				.await
				.unwrap()
				.into_iter()
				.find(|t| t.parent_id.is_none())
				.unwrap()
		}
	};
	assert_eq!(
		root(idle.id).await.status,
		aidash_domain::TaskStatus::Abandoned
	);
	assert_eq!(
		root(written.id).await.status,
		aidash_domain::TaskStatus::Failed
	);
	assert_eq!(
		root(soon.id).await.status,
		aidash_domain::TaskStatus::Failed
	);
	assert_eq!(
		root(recent.id).await.status,
		aidash_domain::TaskStatus::Failed
	);
	let (_, board) = request(&app, &token, "GET", &path, Value::Null).await;
	let ended = board["ended"]["cards"].as_array().unwrap();
	let closed = ended
		.iter()
		.find(|c| c["thread_id"] == json!(idle.id))
		.expect("the idle Thread closed");
	assert_eq!(closed["ending"], "abandoned");
	assert!(
		board["stuck"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["thread_id"] == json!(written.id))
	);
}

/// #1271 decision 4: reopening clears the recorded Root failure, so a Root
/// that fails again starts a fresh 30 days instead of closing at once because
/// the last write in the Thread is old.
#[rstest::rstest]
#[tokio::test]
async fn a_reopened_thread_that_fails_again_gets_a_fresh_thirty_days(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Reopened", "Check the plan", None, policy)
				.await
		}))
		.await
		.unwrap();
	fail_and_idle(&app, thread.id, 31).await;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, root.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Abandoned
	);

	let (status, posted) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/channel-messages", thread.id),
		json!({"content":"Resume planning","idempotency_key":uuid::Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let request_id = serde_json::from_value(posted["message"]["id"].clone()).unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		threads
			.decide_reopen(outside, thread.id, request_id, None)
			.await
	}))
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, root.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Open
	);
	// As if nobody wrote for 31 days after the reopen, then the Root fails.
	idle_for(&app, thread.id, 31).await;
	fail_root(&app, thread.id).await;

	let path = format!("/api/nodes/{}/kanban", thread.node);
	let (status, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{board}");
	let card = board["stuck"]["cards"]
		.as_array()
		.unwrap()
		.iter()
		.find(|card| card["thread_id"] == json!(thread.id))
		.expect("the reopened failed Thread is stuck")
		.clone();
	assert!(
		card.get("closes_at").is_none(),
		"the fresh failure must not close at once: {card}"
	);

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, root.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Failed
	);
}

/// #1271 decision 4: an unanswered question whose Run no longer waits for it
/// and that names no participant is owed by nobody. It neither puts the Card
/// in "your turn" nor keeps a failed Thread open forever.
#[rstest::rstest]
#[tokio::test]
async fn a_question_no_run_waits_for_neither_shows_your_turn_nor_keeps_the_card_open(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Orphan", "Check the report", None, policy)
				.await
		}))
		.await
		.unwrap();
	// The claim creates a Run, but it is not waiting for the question below.
	claim_task(&app, &root).await;
	fail_root(&app, thread.id).await;
	let run = aidash_server::database::test_root(async |outside| store.runs(outside, &scope).await)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == root.id)
		.expect("the claim queued a Run");
	orphaned_question(&app, thread.id, run.id).await;
	idle_for(&app, thread.id, 31).await;

	let path = format!("/api/nodes/{}/kanban", thread.node);
	let (status, board) = request(&app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{board}");
	assert!(
		!board["your_turn"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["thread_id"] == json!(thread.id)),
		"nobody can answer the question, so it is not the viewer's turn"
	);
	let card = board["stuck"]["cards"]
		.as_array()
		.unwrap()
		.iter()
		.find(|card| card["thread_id"] == json!(thread.id))
		.expect("the failed Thread is stuck")
		.clone();
	assert!(card.get("closes_at").is_none(), "{card}");

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, root.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Abandoned
	);
}

/// #1271 decision 4: a descendant someone is still working on refuses to be
/// abandoned, so the whole Thread stays open for a later sweep.
#[rstest::rstest]
#[tokio::test]
async fn a_descendant_still_being_worked_on_keeps_the_failed_thread_open(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Busy", "Check the report", None, policy)
				.await
		}))
		.await
		.unwrap();
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create_task(
					outside,
					thread.id,
					&serde_json::from_value(json!({
						"title":"Check the numbers",
						"description":"Keep checking the numbers",
						"requirements":{},
						"parent_id":root.id
					}))
					.unwrap(),
					None,
				)
				.await
		}))
		.await
		.unwrap();
	start_task(&app, &child).await;
	fail_and_idle(&app, thread.id, 31).await;

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, root.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Failed,
		"the Root Task is not abandoned while a descendant still runs"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &scope, child.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Running
	);
	let (status, board) = request(
		&app,
		&token,
		"GET",
		&format!("/api/nodes/{}/kanban", thread.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		!board["ended"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["thread_id"] == json!(thread.id)),
		"the Thread stays open, not ended"
	);
}

/// Descendants nobody works on are abandoned deepest first, then the Root
/// Task, which closes the Thread (#1271 decision 4).
#[rstest::rstest]
#[tokio::test]
async fn an_idle_failed_thread_abandons_its_unstarted_descendants_and_closes(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let (thread, root) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(outside, "Stalled", "Check the report", None, policy)
				.await
		}))
		.await
		.unwrap();
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create_task(
					outside,
					thread.id,
					&serde_json::from_value(json!({
						"title":"Check the numbers",
						"description":"Check the numbers once",
						"requirements":{},
						"parent_id":root.id
					}))
					.unwrap(),
					None,
				)
				.await
		}))
		.await
		.unwrap();
	let grandchild =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create_task(
					outside,
					thread.id,
					&serde_json::from_value(json!({
						"title":"Check one column",
						"description":"Check the totals column",
						"requirements":{},
						"parent_id":child.id
					}))
					.unwrap(),
					None,
				)
				.await
		}))
		.await
		.unwrap();
	fail_and_idle(&app, thread.id, 31).await;

	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	for task in [grandchild.id, child.id, root.id] {
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.task(outside, &scope, task)
				.await)
			.await
			.unwrap()
			.status,
			aidash_domain::TaskStatus::Abandoned,
			"Task {task} is abandoned"
		);
	}
	let (status, board) = request(
		&app,
		&token,
		"GET",
		&format!("/api/nodes/{}/kanban", thread.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		board["ended"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|card| card["thread_id"] == json!(thread.id)),
		"the Thread is closed: {board}"
	);
}

/// A direct Thread is closed by the old path, which never wrote `closed_at`
/// itself. Retention must still archive and delete it on the same rule as a
/// conducted Thread (decision 6 of #1271).
async fn set_closed_days_ago(app: &EndpointFixture, thread: uuid::Uuid, days: i32) {
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("closed_at"),
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"now() - make_interval(days => ?)".into(),
						vec![reinhardt::query::Expr::value(days).into()],
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(thread)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn archived_at(
	app: &EndpointFixture,
	thread: uuid::Uuid,
) -> Option<chrono::DateTime<chrono::Utc>> {
	sqlx::query_scalar("SELECT archived_at FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(app.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn direct_threads_are_archived_and_deleted_on_the_same_horizons(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = &app.runtime.store;
	let token = node_owner(&app).await;
	let threads = service(&app, &token).await;
	let policy = &app.runtime.config.scratch_policy;
	let archived =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create(outside, "Once direct", None, None, policy)
				.await
		}))
		.await
		.unwrap();
	let expired =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create(outside, "Long gone", None, None, policy)
				.await
		}))
		.await
		.unwrap();
	let open =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create(outside, "Still open", None, None, policy)
				.await
		}))
		.await
		.unwrap();
	set_closed_days_ago(&app, archived.id, 31).await;
	set_closed_days_ago(&app, expired.id, 400).await;
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, expired.id).await
		}))
		.await
		.is_ok(),
		"the Thread exists before the sweep"
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert!(archived_at(&app, archived.id).await.is_some());
	assert!(
		archived_at(&app, open.id).await.is_none(),
		"an open Thread is not archived"
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, archived.id).await
		}))
		.await
		.is_ok(),
		"an archived Thread is still readable"
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, expired.id).await
		}))
		.await
		.is_err(),
		"a Thread past the deletion horizon is gone"
	);
	// A Tenant may shorten the 365 days. The archived-at instant is derived
	// from closure, so a Thread already past the shorter period goes at once.
	let shortened =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.create(outside, "Tenant shortened", None, None, policy)
				.await
		}))
		.await
		.unwrap();
	set_closed_days_ago(&app, shortened.id, 32).await;
	let mut tx = begin_fixture_deployment(store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO tenant_execution_settings
		 (tenant, lease_recovery_limit, revision, updated_at, updated_by, archived_thread_retention_days)
		 VALUES ('acme', 3, 1, now(), 'test', 1)
		 ON CONFLICT (tenant) DO UPDATE SET
		 archived_thread_retention_days = 1,
		 revision = tenant_execution_settings.revision + 1,
		 updated_at = now()",
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads.snapshot(outside, shortened.id).await
		}))
		.await
		.is_err(),
		"the Tenant's shorter retention applies to a Thread already archived"
	);
}

// The caller can see the Card, so a missing Conductor Run is its state, not a refusal.
#[rstest::rstest]
#[tokio::test]
async fn a_topology_edit_without_a_conductor_run_is_a_conflict(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = tenant_token(&app.runtime.store, "acme").await;
	let threads = service(&app, &token).await;
	let (thread, _) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			threads
				.open_conducted(
					outside,
					"Trip",
					"Plan the trip",
					None,
					&app.runtime.config.scratch_policy,
				)
				.await
		}))
		.await
		.unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/topology/requests", thread.id),
		json!({"expected_revision":0,"document":{},"changes":[],"reason":"Edit","summary":"Change the team"}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(
		body.to_string()
			.contains("this Thread has no Conductor Run"),
		"{body}"
	);
}
