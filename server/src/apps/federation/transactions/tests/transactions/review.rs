use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query};

pub(super) fn manifest(node: &str, thread: Uuid) -> Value {
	json!({"id":Uuid::new_v4(),"coordinator":node,"isolation":"serializable", "deadline":Utc::now()+Duration::minutes(5),
		"participants":[{"node_id":node,"mutations":[{"kind":"thread_title","thread_id":thread,"expected_revision":0,"title":"Committed"}]}]})
}

#[rstest::rstest]
#[case("coordinator")]
#[case("participants")]
#[tokio::test]
async fn abort_honors_manifest_attribute_denies(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] attribute: &str,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let manifest = manifest(node(&f).await.as_str(), thread);
	assert_eq!(
		common::post(&app, &token, "/api/transactions", manifest.clone())
			.await
			.0,
		202
	);
	let expected = if attribute == "coordinator" {
		json!(node(&f).await)
	} else {
		json!([node(&f).await])
	};
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-abort","effect":"deny","subjects":{"any":true},"actions":["transaction.abort"],"resources":{"kinds":["transaction"]},
		"condition":{"op":"eq","left":{"source":"resource","path":format!("/{attribute}")},"right":{"source":"literal","value":expected}}
	}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let id = manifest["id"].as_str().unwrap();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/transactions/{id}/abort"),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert!(
		aidash_server::database::test_root(async |outside| {
			aidash_server::transactions::coordinator::status(
				outside,
				&f,
				Uuid::parse_str(id).unwrap(),
			)
			.await
		})
		.await
		.unwrap()
		.decision
		.is_none()
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn authorization_submission_and_abort_work_with_one_control_connection(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let old_pool = f.store.control_pool.clone();
	f.store.control_pool = old_pool
		.options()
		.clone()
		.max_connections(1)
		.acquire_timeout(std::time::Duration::from_secs(2))
		.connect_with(old_pool.connect_options().as_ref().clone())
		.await
		.unwrap()
		.into();
	drop(app);
	old_pool.close().await;
	let app = common::application(f.clone()).await;
	// Each ordinary route starts its Visibility Epoch using the only Control slot.
	for path in ["catalog", "revisions", "decisions"] {
		// The catalog is the Subject's; revisions and decisions are read through
		// a Tenant Administrator Mapping.
		let (status, body) = if path == "catalog" {
			let query = format!("?node={}", aidash_domain::nodes::NodeName::derived("acme"));
			common::get(
				&app,
				&token,
				&format!("/api/authorization/acme/{path}{query}"),
			)
			.await
		} else {
			common::BrowserMapping::new(&f, "acme", "alice")
				.await
				.send(
					"GET",
					&format!("/api/authorization/acme/{path}"),
					Value::Null,
				)
				.await
		};
		assert_eq!(status, 200, "{path}: {body}");
	}
	assert_eq!(
		common::BrowserMapping::new(&f, "acme", "alice")
			.await
			.send(
				"POST",
				"/api/authorization/acme/credentials",
				json!({"subject":"alice"})
			)
			.await
			.0,
		200
	);
	let manifest = manifest(node(&f).await.as_str(), thread);
	for _ in 0..2 {
		let (status, body) =
			common::post(&app, &token, "/api/transactions", manifest.clone()).await;
		assert_eq!(
			status, 202,
			"new and retried submission must not require another control slot: {body}"
		);
	}
	let (status, rows) = common::get(&app, &token, "/api/transactions").await;
	assert_eq!(
		status, 200,
		"listing must work with one control connection: {rows}"
	);
	assert_eq!(rows.as_array().unwrap().len(), 1);
	let (status, body) = common::post(
		&app,
		&token,
		&format!(
			"/api/transactions/{}/abort",
			manifest["id"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(
		status, 200,
		"subject abort must reuse its authority connection: {body}"
	);
	assert_eq!(body["decision"], "ABORT");
	cleanup(f, &url, &schema).await;
}

async fn audit_count(f: &aidash_server::federation::Federation) -> i64 {
	sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("authorization_decisions"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn transaction_visibility_scans_past_hidden_rows_without_poll_audits(
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings{auth_burst:1000,actor_burst:1000,..Default::default()})]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let oldest = manifest(node(&f).await.as_str(), thread);
	assert_eq!(
		common::post(&app, &token, "/api/transactions", oldest.clone())
			.await
			.0,
		202
	);
	let mut hidden = Vec::new();
	for _ in 0..201 {
		let next = manifest(node(&f).await.as_str(), thread);
		hidden.push(next["id"].clone());
		let (status, body) = common::post(&app, &token, "/api/transactions", next).await;
		assert_eq!(status, 202, "{body}");
	}
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"hide-newer","effect":"deny","subjects":{"any":true},"actions":["transaction.read"],"resources":{"kinds":["transaction"],"ids":hidden}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let before = audit_count(&f).await;
	for _ in 0..2 {
		let (status, rows) = common::get(&app, &token, "/api/transactions").await;
		assert_eq!(status, 200, "{rows}");
		assert_eq!(rows.as_array().unwrap().len(), 1);
		assert_eq!(rows[0]["id"], oldest["id"]);
	}
	assert_eq!(
		audit_count(&f).await,
		before,
		"unchanged list polls must not persist per-row decisions"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn peer_mapping_writes_work_with_one_control_connection(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	bootstrap(&f, &app, "http://localhost:1").await;
	let credential = common::issued_credential(&f.store, "acme", "alice").await;
	let source = common::register_local_node(&f, &app, "acme", "remote").await;
	let node = common::default_node(&f.store, "acme").await.node;
	let old_pool = f.store.control_pool.clone();
	f.store.control_pool = old_pool
		.options()
		.clone()
		.max_connections(1)
		.acquire_timeout(std::time::Duration::from_secs(2))
		.connect_with(old_pool.connect_options().as_ref().clone())
		.await
		.unwrap()
		.into();
	drop(app);
	old_pool.close().await;
	for (revision, enabled) in [(0, true), (1, true), (2, false)] {
		let (status, body) = common::set_peer_mapping(&f, "acme", "alice", json!({"node":node,"source_node":source,"source_subject":"bob","credential_id":credential["credential"]["id"],"enabled":enabled,"expected_revision":revision})).await;
		assert_eq!(
			status, 200,
			"mapping change must not acquire a second control slot: {body}"
		);
		assert_eq!(body["revision"], revision + 1);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn subject_transaction_errors_do_not_reveal_other_owners(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) = bootstrap(&f, &app, "http://localhost:1").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let own = manifest(node(&f).await.as_str(), thread);
	assert_eq!(
		common::post(&app, &token, "/api/transactions", own.clone())
			.await
			.0,
		202
	);
	// A Deployment Administrator owns no transaction: its submission is refused
	// and leaves nothing behind (#484).
	let deployment_administrator = manifest(node(&f).await.as_str(), thread);
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/transactions",
			deployment_administrator.clone()
		)
		.await
		.0,
		403
	);
	// The foreign subject's binding is immutable fixture state. Its transaction
	// exists but must look absent to Alice.
	let foreign = manifest(node(&f).await.as_str(), thread);
	assert_eq!(
		common::post(
			&app,
			&common::tenant_token(&f.store, "acme").await,
			"/api/transactions",
			foreign.clone()
		)
		.await
		.0,
		202
	);
	{
		let query_bind_1 = Uuid::parse_str(foreign["id"].as_str().unwrap()).unwrap();
		// The submission bound the transaction to Alice; the fixture rebinds it to Bob.
		sqlx::query(
			&Query::delete()
				.from_table(Alias::new("atomic_subjects"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.control_pool.fixture_driver())
		.await
		.unwrap();
		let query_bind_2 = json!({"tenant":"acme","subject":"bob","credential_id":Uuid::new_v4()});
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("atomic_subjects"))
				.columns([Alias::new("id"), Alias::new("binding")])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.control_pool.fixture_driver())
		.await
	}
	.unwrap();
	for (method, suffix) in [("GET", ""), ("POST", "/abort")] {
		let missing = request(
			&app,
			&token,
			method,
			&format!("/api/transactions/{}{suffix}", Uuid::new_v4()),
			Value::Null,
		)
		.await;
		assert_eq!(missing.0, 404);
		for id in [&deployment_administrator["id"], &foreign["id"]] {
			let path = format!("/api/transactions/{}{suffix}", id.as_str().unwrap());
			assert_eq!(
				request(&app, &token, method, &path, Value::Null).await,
				missing
			);
		}
		assert_eq!(
			request(
				&app,
				&token,
				method,
				&format!("/api/transactions/{}{suffix}", own["id"].as_str().unwrap()),
				Value::Null
			)
			.await
			.0,
			200
		);
	}
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

#[rstest::rstest]
#[case::thread("thread_title")]
#[case::task("complete_task")]
#[case::run("finish_run")]
#[tokio::test]
async fn transaction_targets_must_belong_to_the_exact_participant_node(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] kind: &str,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task_id) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task_id).await
	})
	.await
	.unwrap()
	.thread_id;
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{task_id}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let (status, sibling) = common::BrowserMapping::new(&f, "acme", "alice")
		.await
		.send(
			"POST",
			"/api/tenants/acme/nodes",
			json!({"label":"Participant"}),
		)
		.await;
	assert_eq!(status, 201, "{sibling}");
	let mutation = match kind {
		"thread_title" => {
			json!({"kind":kind,"thread_id":thread,"expected_revision":0,"title":"Intrusion"})
		}
		"complete_task" => {
			json!({"kind":kind,"task_id":task_id,"expected_revision":1,"text":"Must not write"})
		}
		_ => {
			json!({"kind":kind,"run_id":run.id,"task_id":task_id,"expected_revision":run.revision})
		}
	};
	let input = json!({"id":Uuid::new_v4(),"coordinator":sibling["address"],"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),"participants":[{"node_id":sibling["address"],"mutations":[mutation]}]});
	// The subject preflight must refuse before reserving the visibility gate.
	let (status, body) = common::post(&app, &token, "/api/transactions", input.clone()).await;
	assert_eq!(
		status, 403,
		"a target on the default Node cannot be submitted for its sibling: {body}"
	);
	let manifest: aidash_server::transactions::Manifest = serde_json::from_value(input).unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| {
			aidash_server::transactions::coordinator::status(outside, &f, manifest.id).await
		})
		.await
		.is_err()
	);
	// Deployment Administrator participation bypasses subject preflight, but must
	// independently enforce the same stored ownership before any mutation.
	let result = {
		let before = common::share(&f, &manifest, &manifest.coordinator).await;
		aidash_server::database::test_root(async |outside| {
			aidash_server::transactions::participant::reserve(
				outside,
				&f,
				None,
				&manifest.coordinator,
				&before,
			)
			.await
		})
		.await
	};
	assert!(
		matches!(result, Err(aidash_server::Error::Forbidden)),
		"{result:?}"
	);
	// No mutation reached the Thread: its title is still its own.
	let title: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("title"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_ne!(title, "Intrusion");
	cleanup(f, &url, &schema).await;
}
