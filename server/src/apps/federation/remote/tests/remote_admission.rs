#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{federation::Federation, store::Store};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// A request from `a`'s default Node to `b`'s, as `a`'s subject `alice`,
/// signed with `a`'s Deployment Key.
async fn peer(
	app: &common::TestApplication,
	nodes: (&Federation, &Federation),
	path: &str,
	input: Value,
) -> (u16, Value) {
	let (from, to) = nodes;
	let receiver = default_node(&to.store, "acme").await;
	common::peer_request(app, (from, "acme"), &receiver, "alice", path, input).await
}
#[rstest::rstest]
#[case::active(false)]
#[case::retired(true)]
#[tokio::test]
async fn receiver_admission_checks_pins_and_revalidates_after_reconnect(
	#[future(awt)]
	#[from(common::native_peer)]
	first: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://admission-host")]
	second: common::PeerFixture,
	#[case] retire: bool,
) {
	let (a, au, aschema) = first.runtime.parts();
	let (b, bu, bschema) = second.runtime.parts();
	let aa = first.application;
	let ba = second.application;
	let (mut ap, at, task) =
		bootstrap_unassigned(&a, &aa, "http://localhost:1", false, false).await;
	let (_, bt, _) = bootstrap_unassigned(&b, &ba, "http://localhost:1", false, false).await;
	ap["subjects"][aidash_domain::agent_subject(
		&default_node(&b.store, "acme").await.to_string(),
		"research",
		"1.0.0",
	)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	assert_eq!(
		common::post(
			&aa,
			&common::administrator_token(&a.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":ap})
		)
		.await
		.0,
		200
	);
	common::register_pair((&a, &aa, "acme"), (&b, &ba, "acme")).await;
	let credential = common::issued_credential(&b.store, "acme", "alice").await;
	let mapping = json!({"node":default_node(&b.store,"acme").await.node,"source_node":default_node(&a.store,"acme").await,"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0});
	assert_eq!(
		common::set_peer_mapping(&b, "acme", "alice", mapping.clone())
			.await
			.0,
		200
	);
	let grant = Uuid::new_v4();
	let input = json!({"id":grant,"node_id":default_node(&b.store,"acme").await,"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300});
	let path = format!("/api/tasks/{task}/remote-grants");
	let (status, prepared) = common::post(&aa, &at, &path, input.clone()).await;
	assert_eq!(status, 200, "{prepared}");
	let admit = "/federation/v0.1/scoped/execution/admissions";
	if retire {
		use reinhardt::query::{Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query};

		let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let mut agent = aidash_server::database::test_root(async |outside| {
			b.registry.get(outside, &tenant, "research", "1.0.0").await
		})
		.await
		.unwrap();
		agent.config["projection_version"] = json!("ordered");
		let changed = sqlx::query(
			&Query::update()
				.table(Alias::new("registry"))
				.value(Alias::new("metadata"), serde_json::to_value(agent).unwrap())
				.and_where(Expr::col("tenant").eq("acme"))
				.and_where(Expr::col("id").eq("research"))
				.and_where(Expr::col("version").eq("1.0.0"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(changed.rows_affected(), 1);

		let (status, refused) = peer(&ba, (&a, &b), admit, json!({"grant_id":grant})).await;
		assert_eq!(status, 409, "{refused}");
		assert_eq!(refused["code"], "projection_retired");
		assert!(
			refused["error"]
				.as_str()
				.unwrap()
				.contains("PROJECTION_RETIRED")
		);
		let admission: Option<Uuid> = sqlx::query_scalar(
			&Query::select()
				.column("grant_id")
				.from("authorization_remote_admissions")
				.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(admission, None);
		assert!(
			aidash_server::database::test_root(async |outside| b
				.store
				.runs(outside, &TEST_FIXTURE)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
		drop(aa);
		drop(ba);
		cleanup(a, &au, &aschema).await;
		cleanup(b, &bu, &bschema).await;
		return;
	}
	let (first, second) = tokio::join!(
		peer(&ba, (&a, &b), admit, json!({"grant_id":grant})),
		peer(&ba, (&a, &b), admit, json!({"grant_id":grant}))
	);
	assert_eq!(first.0, 200, "{}", first.1);
	assert_eq!(
		first, second,
		"duplicate delivery must return the same local binding"
	);
	let source_task = aidash_server::database::test_root(async |outside| {
		a.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap();
	let receipt = first.1;
	assert_eq!(receipt["task_id"], task.to_string());
	let verification = format!("{admit}/{}/verify", receipt["id"].as_str().unwrap());
	assert_eq!(
		peer(&ba, (&a, &b), &verification, json!({})).await,
		(200, json!(true))
	);
	let mut fresh = b.clone();
	fresh.store = Store::from_pool(
		b.store
			.pool
			.options()
			.clone()
			.connect_with(b.store.pool.connect_options().as_ref().clone())
			.await
			.unwrap(),
		b.config.deployment.clone(),
	)
	.await
	.unwrap();
	common::peering::carry_over(&mut fresh, &b);
	// Act: rebuild the application after replacing the durable store connection.
	let fresh_app = common::application(fresh.clone()).await;
	assert_eq!(
		peer(&fresh_app, (&a, &b), admit, json!({"grant_id":grant})).await,
		(200, receipt.clone())
	);
	let replacement = Uuid::new_v4();
	let mut another = input.clone();
	another["id"] = json!(replacement);
	assert_eq!(common::post(&aa, &at, &path, another).await.0, 200);
	assert_eq!(
		peer(&fresh_app, (&a, &b), admit, json!({"grant_id":replacement}))
			.await
			.0,
		409,
		"another grant cannot replace the task's existing admission"
	);
	// Rebuilding the application seeds the Tenant Configurator subject (#1155),
	// so the receiver's policy writes start from its live revision.
	let b_snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: b.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	let b_revision = b_snapshot.revision;
	let bp = serde_json::to_value(b_snapshot.bundle).unwrap();
	// Receiver policy scopes a foreign thread by its qualified source ID.
	let mut denied = bp.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({"id":"deny-foreign-thread","effect":"deny","subjects":{"any":true},"actions":["thread.read"],"resources":{"kinds":["thread"]},"condition":{"op":"eq","left":{"source":"resource","path":"/source_node"},"right":{"source":"literal","value":default_node(&a.store,"acme").await}}}));
	assert_eq!(
		common::post(
			&ba,
			&common::administrator_token(&b.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":b_revision,"bundle":denied})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		403
	);
	assert_eq!(
		common::post(
			&ba,
			&common::administrator_token(&b.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":b_revision + 1,"bundle":bp})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	let mut denied_model = bp.clone();
	denied_model["policies"].as_array_mut().unwrap().push(json!({"id":"deny-model-in-thread","effect":"deny","subjects":{"any":true},"actions":["model.infer"],"resources":{"kinds":["model"]},"condition":{"op":"eq","left":{"source":"resource","path":"/source_thread_id"},"right":{"source":"literal","value":source_task.thread_id}}}));
	assert_eq!(
		common::post(
			&ba,
			&common::administrator_token(&b.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":b_revision + 2,"bundle":denied_model})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		403,
		"executor metadata checks must include the admitted thread context"
	);
	assert_eq!(
		common::post(
			&ba,
			&common::administrator_token(&b.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":b_revision + 3,"bundle":bp})
		)
		.await
		.0,
		200
	);
	// Remote reads can also seed the Configurator on the source. Keep its
	// subject and start the source policy changes from that live revision.
	let a_snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: a.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	let a_revision = a_snapshot.revision;
	let ap = serde_json::to_value(a_snapshot.bundle).unwrap();
	let mut denied = ap.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({"id":"deny-source-task","effect":"deny","subjects":{"any":true},"actions":["task.read"],"resources":{"kinds":["task"]}}));
	assert_eq!(
		common::post(
			&aa,
			&common::administrator_token(&a.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":a_revision,"bundle":denied})
		)
		.await
		.0,
		200
	);
	let denied = peer(&fresh_app, (&a, &b), &verification, json!({})).await;
	assert_ne!(denied.0, 200);
	assert!(!denied.1.to_string().contains("Research"));
	assert_eq!(
		common::post(
			&aa,
			&common::administrator_token(&a.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":a_revision + 1,"bundle":ap})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	// Source outage cannot be replaced with the previously accepted grant.
	// A stand-in that publishes `a`'s key but answers no federation route.
	let outage = common::peering::Remote::standing_in(
		a.config.deployment.as_str(),
		common::peering::key_of(&a),
	)
	.await;
	common::repoint_node((&b, &ba, "acme"), (&a, "acme"), &outage.endpoint, 1).await;
	assert_ne!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	common::repoint_node((&b, &ba, "acme"), (&a, "acme"), &a.config.endpoint, 2).await;
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	let new_credential = common::issued_credential(&b.store, "acme", "alice").await;
	let mut rotated = mapping.clone();
	rotated["expected_revision"] = json!(1);
	rotated["credential_id"] = new_credential["credential"]["id"].clone();
	assert_eq!(
		common::set_peer_mapping(&b, "acme", "alice", rotated)
			.await
			.0,
		200
	);
	assert_ne!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	let mut restored = mapping;
	restored["expected_revision"] = json!(2);
	assert_eq!(
		common::set_peer_mapping(&b, "acme", "alice", restored)
			.await
			.0,
		200
	);
	assert_eq!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	let (status, state) = request(&ba, &bt, "GET", "/api/state", json!({})).await;
	assert_eq!(status, 200);
	assert!(
		!state.to_string().contains(&task.to_string()),
		"receiver tenants must not receive unscoped source task events"
	);
	assert_eq!(
		common::post(&aa, &at, &format!("{path}/{grant}/revoke"), json!({}))
			.await
			.0,
		200
	);
	assert_ne!(
		peer(&fresh_app, (&a, &b), &verification, json!({})).await.0,
		200
	);
	assert_ne!(
		peer(&fresh_app, (&a, &b), admit, json!({"grant_id":grant}))
			.await
			.0,
		200
	);
	let count: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new(
				"authorization_remote_admissions",
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(count, 1);
	let (status, candidate) = common::post(
		&aa,
		&at,
		&format!("/api/threads/{}/tasks", source_task.thread_id),
		json!({"title":"Admission race","description":"Fixture","parent_id":source_task.id}),
	)
	.await;
	assert_eq!(status, 200);
	let candidate: aidash_server::domain::Task = serde_json::from_value(candidate).unwrap();
	let race_grant = Uuid::new_v4();
	let mut race_input = input.clone();
	race_input["id"] = json!(race_grant);
	assert_eq!(
		common::post(
			&aa,
			&at,
			&format!("/api/tasks/{}/remote-grants", candidate.id),
			race_input
		)
		.await
		.0,
		200
	);
	let scoped = peer(&fresh_app, (&a, &b), admit, json!({"grant_id":race_grant})).await;
	assert_eq!(scoped.0, 200, "{scoped:?}");
	let runs: i64 = {
		let query_bind_1 = default_node(&a.store, "acme").await.to_string();
		let query_bind_2 = candidate.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node = ? AND task_id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let admissions: i64 = {
		let query_bind_1 = default_node(&a.store, "acme").await.to_string();
		let query_bind_2 = candidate.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new(
					"authorization_remote_admissions",
				))
				.and_where(SimpleExpr::CustomWithExpr(
					"(source_node = ? AND task_id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!((runs, admissions), (0, 1));
	for f in [&a, &b] {
		let count: i64 = sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("task_executions"))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			count, 0,
			"admission may not bypass scoped worker activation"
		);
	}
	drop(fresh_app);
	fresh.store.pool.close().await;
	fresh.store.control_pool.close().await;
	drop(aa);
	drop(ba);
	cleanup(a, &au, &aschema).await;
	cleanup(b, &bu, &bschema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

use reinhardt::query::{Expr, ExprTrait as _};

#[rstest::rstest]
#[tokio::test]
async fn remote_home_child_summary_observes_terminal_transition(
	#[future(awt)]
	#[from(common::native_peer)]
	first: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://wait-host")]
	second: common::PeerFixture,
) {
	let (a, au, aschema) = first.runtime.parts();
	let (b, bu, bschema) = second.runtime.parts();
	let aa = first.application;
	let ba = second.application;
	let (mut policy, token, task) =
		bootstrap_unassigned(&a, &aa, "http://localhost:1", false, false).await;
	bootstrap_unassigned(&b, &ba, "http://localhost:1", false, false).await;
	policy["subjects"][aidash_domain::agent_subject(
		&default_node(&b.store, "acme").await.to_string(),
		"research",
		"1.0.0",
	)] = json!({"kind":"agent", "node":aidash_domain::nodes::NodeName::derived("acme")});
	assert_eq!(
		common::post(
			&aa,
			&common::administrator_token(&a.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	common::register_pair((&a, &aa, "acme"), (&b, &ba, "acme")).await;
	let credential = common::issued_credential(&b.store, "acme", "alice").await;
	assert_eq!(common::set_peer_mapping(&b, "acme", "alice", json!({"node":default_node(&b.store,"acme").await.node,"source_node":default_node(&a.store,"acme").await,"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await.0, 200);
	let grant = Uuid::new_v4();
	let path = format!("/api/tasks/{task}/remote-grants");
	let (status, prepared) = common::post(&aa, &token, &path, json!({"id":grant,"node_id":default_node(&b.store,"acme").await,"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300})).await;
	assert_eq!(status, 200, "{prepared}");
	let (status, activation) =
		common::post(&aa, &token, &format!("{path}/{grant}/activate"), json!({})).await;
	assert_eq!(status, 200, "{activation}");
	let parent = aidash_server::database::test_root(async |outside| {
		a.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap();
	let (status, child) = common::post(
		&aa,
		&token,
		&format!("/api/threads/{}/tasks", parent.thread_id),
		json!({"title":"Remote child","description":"Wait fixture","parent_id":task}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	let id = Uuid::parse_str(child["id"].as_str().unwrap()).unwrap();
	let receiver = default_node(&a.store, "acme").await;
	let command = json!({"grant_id":grant,"admission_id":activation["admission_id"],"operation":"thread_children","data":{"parent_id":task}});
	let fetch = || {
		common::peer_request(
			&aa,
			(&b, "acme"),
			&receiver,
			"",
			"/federation/v0.1/scoped/execution/commands",
			command.clone(),
		)
	};
	let (status, before) = fetch().await;
	assert_eq!(status, 200, "{before}");
	let fingerprint = before["terminal_fingerprint"].as_str().unwrap();
	assert_eq!(fingerprint.len(), 32);
	let mut tx = a
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("status"), "COMPLETED")
				.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, after) = fetch().await;
	assert_eq!(status, 200, "{after}");
	assert_ne!(after["terminal_fingerprint"], fingerprint);
	assert!(serde_json::to_vec(&after).unwrap().len() < 128);
	drop(aa);
	drop(ba);
	cleanup(a, &au, &aschema).await;
	cleanup(b, &bu, &bschema).await;
}
