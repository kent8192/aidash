#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use futures_util::FutureExt;
#[path = "../../execution/tests/support/catalog_wait.rs"]
mod catalog_wait;
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_server::{
	authorization::{Authorization, policy::PolicyBundle},
	federation::Federation,
	registry::{EntityRef, Entry},
};
use common::TestApplication as Router;
use common::request;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

// Advisory locks are database-wide while the shared test service isolates
// schemas. Serialize fixtures so intentional barriers cannot block another test
// holding a different half of the lock order; requests inside each test race.
// Every test carries the whole-test backstop: besides #284's barrier test,
// `browse_pages_hidden_versions_before_returning_a_visible_package` hung for 6 h
// while its fixture resolved, before it took this lock.
static FIXTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn reference(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn tool(id: &str) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":"tool","name":{"en":id},"description":{"en":"Local tool"},"config":{"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"https://tools.example/original","replay":"read_only"}}})).unwrap()
}
fn bundle(tenant: &str, kind: &str) -> Value {
	let node = (kind != "user").then(|| aidash_domain::nodes::NodeName::derived(tenant));
	json!({"tenant":tenant,"subjects":{"viewer":{"kind":kind,"node":node,"roles":["manager"]}},"roles":{"manager":{"inherits":["reader"]},"reader":{}},"policies":[{"id":"all","effect":"allow","subjects":{"roles":["reader"]},"actions":["*"],"resources":{"kinds":["*"]}}]})
}
async fn policy(f: &Federation, tenant: &str, revision: i64, mut value: Value) {
	let authorization = Authorization {
		pool: f.store.pool.clone(),
	};
	let revision = if revision == 0 {
		common::tenant_root(f, tenant).await;
		0
	} else {
		let current = aidash_server::database::test_root(async |outside| {
			authorization.snapshot(outside, tenant).await
		})
		.await
		.unwrap();
		let existing = serde_json::to_value(&current.bundle).unwrap();
		for (name, subject) in existing["subjects"].as_object().unwrap() {
			if subject["kind"] == "agent" && value["subjects"].get(name).is_none() {
				value["subjects"][name] = subject.clone();
			}
		}
		current.revision
	};
	authorization
		.replace(
			tenant,
			revision,
			serde_json::from_value::<PolicyBundle>(value).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
}
async fn token(f: &Federation, tenant: &str, kind: &str) -> String {
	policy(f, tenant, 0, bundle(tenant, kind)).await;
	test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, tenant, "viewer", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token
}
fn trace_errors() {
	let _ = tracing_subscriber::fmt()
		.with_env_filter("aidash=error")
		.with_test_writer()
		.try_init();
}
async fn approve(f: &Federation, tenant: &str, entry: &EntityRef) {
	let name = aidash_domain::tenancy::TenantName::new(tenant).unwrap();
	if aidash_server::database::test_root(async |outside| {
		f.registry
			.get(outside, &name, &entry.id, &entry.version)
			.await
	})
	.await
	.is_err()
	{
		for source in ["a", "b", "c"] {
			let source = aidash_domain::tenancy::TenantName::new(source).unwrap();
			if let Ok(mut copy) = aidash_server::database::test_root(async |outside| {
				f.registry
					.get(outside, &source, &entry.id, &entry.version)
					.await
			})
			.await
			{
				copy.binding_normalization = None;
				test_root(async |outside| f.registry.register(outside, &name, copy).await)
					.await
					.unwrap();
				break;
			}
		}
	}
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			tenant,
			&aidash_domain::nodes::NodeName::derived(tenant),
			entry,
			0,
			true,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
}
async fn publish(app: &Router, token: &str, id: &str) -> Value {
	let result=request(app,token,"POST","/api/marketplace/packages",json!({"source":reference(id),"package_id":"shared-name","author":"display only","idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(result.0, 200, "{result:?}");
	result.1
}
fn install_input(package: &Value) -> Value {
	json!({"digest":package["digest"],"config":{},"idempotency_key":Uuid::new_v4()})
}
async fn install(app: &Router, token: &str, package: &Value, input: &Value) -> (u16, Value) {
	request(
		app,
		token,
		"POST",
		&format!(
			"/api/marketplace/packages/{}/install",
			package["key"].as_str().unwrap()
		),
		input.clone(),
	)
	.await
}
#[allow(clippy::too_many_arguments)] // Mirrors the independent approval and pointer preconditions.
async fn activate(
	app: &Router,
	f: &Federation,
	tenant: &str,
	installation: &Value,
	revision: i64,
	pointer: i64,
	catalog: i64,
	enabled: bool,
) -> (u16, Value) {
	let approver = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, tenant, "viewer", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;
	request(app,&approver,"POST",&format!("/api/marketplace/installations/{}/activation",installation["installation"]["id"].as_str().unwrap()),json!({"tenant":tenant,"revision":revision,"expected_activation_revision":pointer,"expected_catalog_revision":catalog,"enabled":enabled})).await
}
fn deny(mut value: Value, actions: Value) -> Value {
	value["policies"].as_array_mut().unwrap().push(json!({"id":"deny","effect":"deny","subjects":{"any":true},"actions":actions,"resources":{"kinds":["*"]}}));
	value
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[case("user")]
#[case("agent")]
#[case("service")]
#[tokio::test]
async fn tenant_publication_pending_installation_and_revisions(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
	#[case] kind: &str,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", kind).await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("source-a"),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("source-b"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("source-a")).await;
	approve(&f, "b", &reference("source-b")).await;
	let pa = publish(&app, &a, "source-a").await;
	let pb = publish(&app, &b, "source-b").await;
	assert_ne!(pa["key"], pb["key"]);
	let list = request(&app, &a, "GET", "/api/marketplace/packages", Value::Null).await;
	assert_eq!(list.0, 200);
	assert_eq!(list.1.as_array().unwrap().len(), 1);
	assert_eq!(list.1[0]["owner_tenant"], "a");
	let missing = request(
		&app,
		&a,
		"GET",
		"/api/marketplace/packages/missing",
		Value::Null,
	)
	.await;
	assert_eq!(
		request(
			&app,
			&a,
			"GET",
			&format!("/api/marketplace/packages/{}", pb["key"].as_str().unwrap()),
			Value::Null
		)
		.await,
		missing
	);
	let input = install_input(&pa);
	let installed = install(&app, &a, &pa, &input).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	assert_eq!(installed.1["approved"], false);
	assert_eq!(
		install(
			// Act: rebuild the application to verify the committed request can be retried.
			&common::application(f.clone()).await,
			&a,
			&pa,
			&input
		)
		.await,
		installed
	);
	let id = installed.1["installation"]["id"].as_str().unwrap();
	let entry: Entry = serde_json::from_value(installed.1["entry"].clone()).unwrap();
	assert_eq!(entry.installation.as_ref().unwrap().tenant, "a");
	// Another tenant's document must never be loaded or decoded by this list.
	// Its indexed owner remains enough to isolate even damaged foreign data.
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("marketplace_installations"))
			.columns(["key", "document", "tenant", "package_key"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value("foreign-damaged-installation"))
					.expr(Expr::value(json!({"damaged":true})))
					.expr(Expr::value("b"))
					.expr(Expr::value("foreign-package"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let listed = request(
		&app,
		&a,
		"GET",
		"/api/marketplace/installations",
		Value::Null,
	)
	.await;
	assert_eq!(
		listed.0, 200,
		"foreign data affected the tenant list: {listed:?}"
	);
	assert_eq!(listed.1.as_array().unwrap().len(), 1);
	assert_eq!(listed.1[0]["installation"]["id"], id);
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!("/api/marketplace/installations/{id}"),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Authorization {
				pool: f.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"b",
				&aidash_domain::nodes::NodeName::derived("b"),
				&EntityRef {
					id: entry.id.clone(),
					version: entry.version.clone(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.is_err()
	);
	let catalog = request(&app, &a, "GET", "/api/registry", Value::Null).await;
	assert!(!catalog.1.to_string().contains(&entry.id));
	let active = activate(&app, &f, "a", &installed.1, 1, 0, 0, true).await;
	assert_eq!(active.0, 200, "{active:?}");
	// The approval history names the subject that activated the revision.
	let approver: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("actor"))
			.from(Alias::new("authorization_catalog_history"))
			.and_where(Expr::cust(format!(
				"tenant='a' AND entry_id='{}' AND enabled",
				entry.id
			)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(approver, "viewer");
	for enabled in [false, true] {
		assert!(
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					Authorization {
						pool: f.store.pool.clone(),
					}
					.set_catalog(
						outside,
						"a",
						&aidash_domain::nodes::NodeName::derived("a"),
						&EntityRef {
							id: entry.id.clone(),
							version: entry.version.clone(),
						},
						1,
						enabled,
						"deployment_administrator",
					)
					.await
				}
			))
			.await
			.is_err(),
			"projection catalog writes must use activation"
		);
	}
	let change = json!({"expected_revision":1,"config":{"transport":{"transport":"http","endpoint":"https://tools.example/reconfigured","replay":"read_only"}},"idempotency_key":Uuid::new_v4()});
	let changed = request(
		&app,
		&a,
		"POST",
		&format!("/api/marketplace/installations/{id}"),
		change.clone(),
	)
	.await;
	assert_eq!(changed.0, 200, "{changed:?}");
	assert_eq!(changed.1["revision"], 2);
	assert_eq!(changed.1["installation"]["active_revision"], 1);
	assert_eq!(changed.1["approved"], false);
	assert_eq!(
		request(
			&app,
			&a,
			"POST",
			&format!("/api/marketplace/installations/{id}"),
			change
		)
		.await,
		changed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				&entry.id,
				&entry.version
			)
			.await)
		.await
		.unwrap()
		.config["transport"]["endpoint"],
		"https://tools.example/original"
	);
	let current = request(&app, &a, "GET", "/api/registry", Value::Null).await;
	assert!(current.1.to_string().contains(&entry.id));
	assert!(
		!current
			.1
			.to_string()
			.contains(changed.1["entry"]["id"].as_str().unwrap())
	);
	let result = activate(&app, &f, "a", &installed.1, 2, 1, 0, true).await;
	assert_eq!(result.0, 200, "{result:?}");
	let current = request(&app, &a, "GET", "/api/registry", Value::Null).await;
	assert!(!current.1.to_string().contains(&entry.id));
	assert!(
		current
			.1
			.to_string()
			.contains(changed.1["entry"]["id"].as_str().unwrap())
	);
	// Exact old reads survive activation and disappear only on explicit revocation.
	assert_eq!(
		request(
			&app,
			&a,
			"GET",
			&format!("/api/registry/{}/{}", entry.id, entry.version),
			Value::Null
		)
		.await
		.0,
		200
	);
	assert_eq!(
		activate(&app, &f, "a", &installed.1, 1, 2, 1, false)
			.await
			.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&a,
			"GET",
			&format!("/api/registry/{}/{}", entry.id, entry.version),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		activate(&app, &f, "a", &installed.1, 2, 3, 1, false)
			.await
			.0,
		200
	);
	assert!(
		!request(&app, &a, "GET", "/api/registry", Value::Null)
			.await
			.1
			.to_string()
			.contains("mkt-")
	);
	let mut replay_input = input.clone();
	replay_input["config"] = json!({"transport":{"transport":"http","endpoint":"https://tools.example/other","replay":"read_only"}});
	assert_eq!(install(&app, &a, &pa, &replay_input).await.0, 409);
	policy(
		&f,
		"a",
		1,
		deny(
			bundle("a", kind),
			json!(["marketplace.read", "marketplace.install"]),
		),
	)
	.await;
	assert_eq!(install(&app, &a, &pa, &input).await.0, 403);
	// Local committed management/configuration does not require distribution.
	assert_eq!(
		request(
			&app,
			&a,
			"GET",
			&format!("/api/marketplace/installations/{id}"),
			Value::Null
		)
		.await
		.0,
		200
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn node_resources_do_not_acquire_subject_credentials(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let agent = token(&f, "a", "agent").await;
	// A Deployment Administrator holds no Tenant credential authority (#484):
	// the host-side issuance refuses a Node name as a credential subject too.
	let node = common::default_node(&f.store, "a").await;
	let refused = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(
			outside,
			"a",
			node.node.as_str(),
			3600,
			"deployment_administrator",
		)
		.await
	})
	.await
	.err()
	.map(|error| error.to_string());
	assert!(
		refused
			.as_deref()
			.is_some_and(|error| error.contains("credential subject must exist and be enabled")),
		"{refused:?}"
	);
	assert_eq!(
		request(
			&app,
			&agent,
			"GET",
			"/api/marketplace/packages",
			Value::Null
		)
		.await
		.0,
		200
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn hidden_typed_dependency_and_denial_leave_no_installation(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	let model:Entry=serde_json::from_value(json!({"id":"hidden-model","version":"1.0.0","kind":"model","name":{"en":"Hidden model"},"description":{"en":"private"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	let agent:Entry=serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Visible agent"},"description":{"en":"Public summary"},"config":{"model":reference("hidden-model"),"instructions":"hello","bindings":[],"remove_default":[]}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				agent,
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("hidden-model")).await;
	approve(&f, "a", &reference("agent")).await;
	let package = publish(&app, &a, "agent").await;
	let key = package["key"].as_str().unwrap();
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/audience"),
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	let list = request(&app, &b, "GET", "/api/marketplace/packages", Value::Null).await;
	assert_eq!(list.0, 200);
	assert_eq!(list.1.as_array().unwrap().len(), 1);
	assert!(!list.1.to_string().contains("hidden-model"));
	assert_eq!(list.1[0]["actions"], json!([]));
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			"/api/marketplace/packages?q=hidden-model",
			Value::Null
		)
		.await
		.1,
		json!([])
	);
	let denied = request(
		&app,
		&b,
		"GET",
		&format!("/api/marketplace/packages/{key}"),
		Value::Null,
	)
	.await;
	assert_eq!(
		denied,
		request(
			&app,
			&b,
			"GET",
			"/api/marketplace/packages/missing",
			Value::Null
		)
		.await
	);
	let input = install_input(&package);
	assert_eq!(install(&app, &b, &package, &input).await.0, 403);
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			"/api/marketplace/installations",
			Value::Null
		)
		.await
		.1,
		json!([])
	);
	assert!(
		!aidash_server::database::test_root(async |outside| f
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("b").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap()
		.iter()
		.any(|e| e.installation.is_some())
	);
	approve(&f, "b", &reference("hidden-model")).await;
	let mut wrong = input.clone();
	wrong["digest"] = json!("wrong");
	assert_eq!(install(&app, &b, &package, &wrong).await.0, 409);
	let installed = install(&app, &b, &package, &input).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	// A deny overrides inherited role permission and ownership at each surface.
	policy(
		&f,
		"a",
		1,
		deny(
			bundle("a", "user"),
			json!(["marketplace.share", "registry.export"]),
		),
	)
	.await;
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/audience"),
			json!({"expected_revision":2,"tenants":[]})
		)
		.await
		.0,
		403
	);
	assert_eq!(request(&app,&a,"POST","/api/marketplace/packages",json!({"source":reference("agent"),"package_id":"second","author":"a","idempotency_key":Uuid::new_v4()})).await.0,403);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn browse_pages_hidden_versions_before_returning_a_visible_package(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("paged-source"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("paged-source")).await;
	let published = publish(&app, &a, "paged-source").await;
	let source_key = published["key"].as_str().unwrap();
	let (document, source_content): (Value, String) = {
		let query_bind_1 = source_key;
		sqlx::query_as(
			&Query::select()
				.columns(["document", "source_content"].map(Alias::new))
				.from(Alias::new("marketplace_versions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(key=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let source_id = document["source"]["id"].as_str().unwrap();
	let source_version = document["source"]["version"].as_str().unwrap();
	for i in 0..64 {
		let key = format!("!hidden-{i:03}");
		let package_id = format!("hidden-{i:03}");
		let mut hidden = document.clone();
		hidden["key"] = json!(key);
		hidden["package_id"] = json!(package_id);
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("marketplace_versions"))
				.columns(
					[
						"key",
						"document",
						"repository",
						"owner",
						"package_id",
						"version",
						"kind",
						"source_id",
						"source_version",
						"source_content",
					]
					.map(Alias::new),
				)
				.from_subquery({
					let mut values = Query::select();
					for i in 1..=10 {
						values.expr(Expr::cust(format!("${i}")));
					}
					values.to_owned()
				})
				.to_string(PostgresQueryBuilder),
		)
		.bind(key)
		.bind(hidden)
		.bind(f.store.deployment.as_str())
		.bind("a")
		.bind(package_id)
		.bind("1.0.0")
		.bind("tool")
		.bind(source_id)
		.bind(source_version)
		.bind(&source_content)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	let (status, page) = request(
		&app,
		&a,
		"GET",
		"/api/marketplace/packages?q=shared-name&limit=1",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page.as_array().unwrap().len(), 1);
	assert_eq!(page[0]["key"], source_key);
	let audit: Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("data"))
			.from(Alias::new("events"))
			.and_where(Expr::cust("kind='marketplace.audit'"))
			.order_by(Alias::new("sequence"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(audit["operation"], "marketplace.browse");
	assert_eq!(audit["resource"]["query"], "shared-name");
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn live_redistribution_consent_retains_local_copies_and_export_bytes(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	let c = token(&f, "c", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("original"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("original")).await;
	let original = publish(&app, &a, "original").await;
	let key = original["key"].as_str().unwrap();
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/audience"),
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	let mut input = install_input(&original);
	input["config"] = json!({"transport":{"transport":"http","endpoint":"https://tools.example/tenant-secret-setting","replay":"read_only"}});
	let installed = install(&app, &b, &original, &input).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	assert_eq!(
		activate(&app, &f, "b", &installed.1, 1, 0, 0, true).await.0,
		200
	);
	let source = EntityRef {
		id: installed.1["entry"]["id"].as_str().unwrap().into(),
		version: "1.0.0".into(),
	};
	let publication = json!({"source":source,"package_id":"downstream","author":"B","idempotency_key":Uuid::new_v4()});
	assert_eq!(
		request(
			&app,
			&b,
			"POST",
			"/api/marketplace/packages",
			publication.clone()
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/consents/b"),
			json!({"expected_revision":0,"tenants":["b","c"]})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&a,
			"GET",
			&format!("/api/marketplace/packages/{key}/consents/b"),
			Value::Null,
		)
		.await
		.1,
		json!({"revision":1,"tenants":["b","c"]}),
	);
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!("/api/marketplace/packages/{key}/consents/b"),
			Value::Null,
		)
		.await
		.0,
		403,
	);
	let downstream = request(
		&app,
		&b,
		"POST",
		"/api/marketplace/packages",
		publication.clone(),
	)
	.await;
	assert_eq!(downstream.0, 200, "{downstream:?}");
	let child = downstream.1["key"].as_str().unwrap();
	assert_eq!(
		request(
			&app,
			&b,
			"PUT",
			&format!("/api/marketplace/packages/{child}/audience"),
			json!({"expected_revision":1,"tenants":["b","c"]})
		)
		.await
		.0,
		200
	);
	let detail = request(
		&app,
		&c,
		"GET",
		&format!("/api/marketplace/packages/{child}"),
		Value::Null,
	)
	.await;
	assert_eq!(detail.0, 200, "{detail:?}");
	assert_eq!(
		detail.1["manifest"]["entity"]["config"]["transport"]["endpoint"],
		"https://tools.example/original"
	);
	assert!(!detail.1.to_string().contains("tenant-secret-setting"));
	let local_c = install(&app, &c, &downstream.1, &install_input(&downstream.1)).await;
	assert_eq!(local_c.0, 200, "{local_c:?}");
	// The acquisition audience remains live in known downstream provenance too.
	let audience_path = format!("/api/marketplace/packages/{key}/audience");
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience_path,
			json!({"expected_revision":2,"tenants":["a"]})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&c,
			"GET",
			&format!("/api/marketplace/packages/{child}"),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience_path,
			json!({"expected_revision":3,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	// Withdrawing the original consent blocks already-published child versions.
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/consents/b"),
			json!({"expected_revision":1,"tenants":[]})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(&app, &c, "GET", "/api/marketplace/packages", Value::Null)
			.await
			.1,
		json!([])
	);
	assert_eq!(
		request(
			&app,
			&c,
			"GET",
			&format!("/api/marketplace/packages/{child}"),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(&app, &b, "POST", "/api/marketplace/packages", publication)
			.await
			.0,
		403
	);
	let local_id = local_c.1["installation"]["id"].as_str().unwrap();
	assert_eq!(
		request(
			&app,
			&c,
			"GET",
			&format!("/api/marketplace/installations/{local_id}"),
			Value::Null
		)
		.await
		.0,
		200
	);
	assert_eq!(request(&app,&c,"POST",&format!("/api/marketplace/installations/{local_id}"),json!({"expected_revision":1,"config":{"transport":{"transport":"http","endpoint":"https://tools.example/retained","replay":"read_only"}},"idempotency_key":Uuid::new_v4()})).await.0,200);
	// Unknown event families leak nothing.
	let events = request(&app, &c, "GET", "/api/events", Value::Null).await;
	assert!(!events.1.to_string().contains(key));
	common::cleanup(f, &url, &schema).await;
}

// Both an immediate INSERT and a staged writer need ROW EXCLUSIVE on events.
// LOCK TABLE is a fixture synchronization command without a Query builder.
async fn event_barrier(tx: &mut sqlx::PgConnection) {
	sqlx::query("LOCK TABLE public.events IN SHARE MODE")
		.execute(tx)
		.await
		.unwrap();
}

async fn wait_for_event_writer(f: &Federation, barrier: &mut sqlx::PgConnection) {
	use reinhardt::query::{Expr, PostgresQueryBuilder, Query};
	let holder: i32 = sqlx::query_scalar(&catalog_wait::pid_query())
		.fetch_one(barrier)
		.await
		.unwrap();
	let sql = Query::select()
		.expr(Expr::cust("count(*)"))
		.from("pg_locks")
		.and_where(Expr::cust(
			"NOT granted AND mode = 'RowExclusiveLock' AND relation = 'public.events'::regclass",
		))
		.and_where(SimpleExpr::CustomWithExpr(
			"? = ANY(pg_blocking_pids(pid))".into(),
			vec![Expr::value(holder).into()],
		))
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(std::time::Duration::from_secs(5), async {
		while sqlx::query_scalar::<_, i64>(&sql)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap() == 0
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("no event writer waiting on this barrier");
}

/// Finds the waiter by its database: a Deployment Scope relabels
/// `application_name` for the transaction's duration.
async fn wait_for_lock(f: &Federation, schema: &str, pattern: &str) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	for _ in 0..500 {
		let count: i64 = {
			let query_bind_1 = schema;
			let query_bind_2 = pattern;
			sqlx::query_scalar(
				&Query::select()
					.expr(Expr::cust("count(*)"))
					.from(Alias::new("pg_stat_activity"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(datname=? AND wait_event_type='Lock' AND query LIKE ?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		if count > 0 {
			return;
		}
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	panic!("request did not reach its deterministic database barrier matching {pattern}");
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn audience_revocation_and_install_commit_have_a_durable_order(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	// Requests released by a barrier can wait on locks or pool connections, so
	// every later await fails with its name and the database activity (#284).
	let environment = application_fixture.runtime.environment();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("racing"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("racing")).await;
	let package = publish(&app, &a, "racing").await;
	let key = package["key"].as_str().unwrap();
	let audience_path = format!("/api/marketplace/packages/{key}/audience");
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience_path,
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	// Revocation wins: hold the same distribution lock before the installing
	// request reaches it, change the audience, then commit the barrier.
	let mut barrier = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::advisory_xact(
		barrier.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryDistribution,
		aidash_server::database::lock_order::LockKey::Int(74_003_201),
		vec![Expr::value(74_003_201_i64).into()],
	)
	.await
	.unwrap();
	{
		let query_bind_1 = key;
		let query_bind_2 = json!({"revision":3,"tenants":["a"]});
		aidash_server::database::native::query(
			&Query::update()
				.table(Alias::new("marketplace_audiences"))
				.value_expr(
					Alias::new("document"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(key=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *barrier)
		.await
	}
	.unwrap();
	let (app2, b2, package2) = (app.clone(), b.clone(), package.clone());
	let blocked =
		tokio::spawn(
			async move { install(&app2, &b2, &package2, &install_input(&package2)).await },
		);
	let stage = |step: &str| format!("audience revocation (database {schema}): {step}");
	// The barrier probe needs a pool connection too, so it is bounded as well.
	environment
		.bounded(
			stage("reach the revoking distribution barrier"),
			wait_for_lock(&f, &schema, "%74003201%"),
		)
		.await;
	environment
		.bounded(
			stage("commit the revoking distribution barrier"),
			barrier.commit(),
		)
		.await
		.unwrap();
	assert_eq!(
		environment
			.bounded(stage("finish the blocked install"), blocked)
			.await
			.unwrap()
			.0,
		403
	);
	assert_eq!(
		environment
			.bounded(
				stage("list installations after revocation"),
				request(
					&app,
					&b,
					"GET",
					"/api/marketplace/installations",
					Value::Null
				)
			)
			.await
			.1,
		json!([])
	);
	// Installation wins: block its final success-event insertion after all
	// protected reads/writes, then queue a revoker on the distribution lock.
	assert_eq!(
		environment
			.bounded(
				stage("restore the audience"),
				request(
					&app,
					&a,
					"PUT",
					&audience_path,
					json!({"expected_revision":3,"tenants":["a","b"]})
				)
			)
			.await
			.0,
		200
	);
	let mut barrier = f.store.pool.fixture_driver().begin().await.unwrap();
	event_barrier(&mut barrier).await;
	let (app2, b2, package2) = (app.clone(), b.clone(), package.clone());
	let allowed =
		tokio::spawn(
			async move { install(&app2, &b2, &package2, &install_input(&package2)).await },
		);
	environment
		.bounded(
			stage("reach the event barrier"),
			wait_for_event_writer(&f, &mut barrier),
		)
		.await;
	let (app2, a2) = (app.clone(), a.clone());
	let revoked = tokio::spawn(async move {
		request(
			&app2,
			&a2,
			"PUT",
			&audience_path,
			json!({"expected_revision":4,"tenants":["a"]}),
		)
		.await
	});
	environment
		.bounded(
			stage("queue the revocation on the distribution lock"),
			wait_for_lock(&f, &schema, "%74003201%"),
		)
		.await;
	environment
		.bounded(stage("commit the event barrier"), barrier.commit())
		.await
		.unwrap();
	let installed = environment
		.bounded(stage("finish the allowed install"), allowed)
		.await
		.unwrap();
	assert_eq!(installed.0, 200, "{installed:?}");
	assert_eq!(
		environment
			.bounded(stage("finish the queued revocation"), revoked)
			.await
			.unwrap()
			.0,
		200
	);
	assert_eq!(
		environment
			.bounded(
				stage("read the revoked package"),
				request(
					&app,
					&b,
					"GET",
					&format!("/api/marketplace/packages/{key}"),
					Value::Null
				)
			)
			.await
			.0,
		403
	);
	assert_eq!(
		environment
			.bounded(
				stage("list installations after the install commit"),
				request(
					&app,
					&b,
					"GET",
					"/api/marketplace/installations",
					Value::Null
				)
			)
			.await
			.1
			.as_array()
			.unwrap()
			.len(),
		1
	);
	environment
		.bounded(stage("clean up"), common::cleanup(f, &url, &schema))
		.await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[case("credential")]
#[case("policy")]
#[tokio::test]
async fn revoked_authority_cannot_commit_a_waiting_installation(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
	#[case] authority: &str,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("revocation"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("revocation")).await;
	let package = publish(&app, &a, "revocation").await;
	let mut barrier = f.store.pool.fixture_driver().begin().await.unwrap();
	let query = if authority == "credential" {
		Query::update()
			.table(Alias::new("authorization_credentials"))
			.value_expr(Alias::new("revoked_at"), Expr::cust("clock_timestamp()"))
			.and_where(Expr::cust("tenant='a'"))
			.to_string(PostgresQueryBuilder)
	} else {
		Query::update()
			.table(Alias::new("authorization_bundles"))
			.value_expr(Alias::new("document"), Expr::cust("$1"))
			.and_where(Expr::cust("tenant='a'"))
			.to_string(PostgresQueryBuilder)
	};
	if authority == "credential" {
		sqlx::query(&query).execute(&mut *barrier).await.unwrap();
	} else {
		sqlx::query(&query)
			.bind(deny(bundle("a", "user"), json!(["marketplace.install"])))
			.execute(&mut *barrier)
			.await
			.unwrap();
	}
	let (app2, a2, package2) = (app.clone(), a.clone(), package.clone());
	let blocked =
		tokio::spawn(
			async move { install(&app2, &a2, &package2, &install_input(&package2)).await },
		);
	wait_for_lock(
		&f,
		&schema,
		if authority == "credential" {
			"%aidash_lock_credential(%"
		} else {
			"%aidash_lock_policy(%"
		},
	)
	.await;
	barrier.commit().await.unwrap();
	let denied = blocked.await.unwrap();
	assert!(matches!(denied.0, 401 | 403), "{denied:?}");
	assert!(
		!aidash_server::database::test_root(async |outside| f
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap()
		.iter()
		.any(|e| e.installation.is_some())
	);
	assert!(
		!test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.iter()
			.any(|e| e.kind == "marketplace.installed")
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn new_runs_select_active_revision_and_restarted_runs_keep_exact_old_reference(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (mut f, url, schema) = application_fixture.runtime.parts();
	let core_storage = tempfile::tempdir().unwrap();
	// This owner exercises admitted core areas while pinning Agent revisions.
	f.store.capabilities =
		aidash_server::capabilities::Runtime::new(aidash_server::capabilities::Profile {
			admission: true,
			storage: core_storage.path().to_owned(),
			..Default::default()
		})
		.unwrap();
	let app = common::application(f.clone()).await;
	let a = token(&f, "a", "user").await;
	trace_errors();
	let model:Entry=serde_json::from_value(json!({"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"fixture"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	let agent:Entry=serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"fixture"},"config":{"model":reference("model"),"instructions":"Original instructions","bindings":[],"remove_default":[]}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				agent,
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("agent")).await;
	approve(&f, "a", &reference("model")).await;
	let package = publish(&app, &a, "agent").await;
	let original = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(original.0, 200, "{original:?}");
	assert_eq!(
		activate(&app, &f, "a", &original.1, 1, 0, 0, true).await.0,
		200
	);
	let old_ref = EntityRef {
		id: original.1["entry"]["id"].as_str().unwrap().into(),
		version: "1.0.0".into(),
	};
	let mut authority = bundle("a", "user");
	authority["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "a"),
		&old_ref.id,
		&old_ref.version,
	)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("a"),"roles":["manager"]});
	policy(&f, "a", 1, authority.clone()).await;
	let thread = request(
		&app,
		&a,
		"POST",
		"/api/threads",
		json!({
			"title":"Pinned","request":"Pinned old run","target_kind":"node",
			"target":{"id":aidash_domain::nodes::NodeName::derived("a"),"version":"1"}
		}),
	)
	.await;
	assert_eq!(thread.0, 200, "{thread:?}");
	let task_path = format!("/api/threads/{}/tasks", thread.1["id"].as_str().unwrap());
	let task = &thread.1["task"];
	let claimed = request(
		&app,
		&a,
		"POST",
		&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
		json!({"revision":0,"agent":old_ref}),
	)
	.await;
	assert_eq!(claimed.0, 200, "{claimed:?}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.agent_id, old_ref.id);
	let installed_id = original.1["installation"]["id"].as_str().unwrap();
	let changed=request(&app,&a,"POST",&format!("/api/marketplace/installations/{installed_id}"),json!({"expected_revision":1,"config":{"instructions":"Replacement instructions"},"idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(changed.0, 200, "{changed:?}");
	assert_eq!(
		activate(&app, &f, "a", &original.1, 2, 1, 0, true).await.0,
		200
	);
	let new_ref = EntityRef {
		id: changed.1["entry"]["id"].as_str().unwrap().into(),
		version: "1.0.0".into(),
	};
	authority["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "a"),
		&new_ref.id,
		&new_ref.version,
	)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("a"),"roles":["manager"]});
	policy(&f, "a", 2, authority).await;
	let task2 = request(
		&app,
		&a,
		"POST",
		&task_path,
		json!({"title":"Second","description":"Select active revision","parent_id":task["id"]}),
	)
	.await;
	let claim_path = format!("/api/tasks/{}/claim", task2.1["id"].as_str().unwrap());
	assert_eq!(
		request(
			&app,
			&a,
			"POST",
			&claim_path,
			json!({"revision":0,"agent":old_ref})
		)
		.await
		.0,
		403
	);
	let authorization = Authorization {
		pool: f.store.pool.clone(),
	};
	let area_path = format!("/api/executions/{}/execution-scope", run.id);
	let available = request(&app, &a, "GET", &area_path, Value::Null).await;
	assert_eq!(
		available.0, 200,
		"default file Tools require an admitted working area: {available:?}"
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"a",
				&aidash_domain::nodes::NodeName::derived("a"),
				&reference("model"),
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let denied = request(&app, &a, "GET", &area_path, Value::Null).await;
	assert_eq!(
		denied.0, 403,
		"a direct capability boundary must recheck pinned approvals: {denied:?}"
	);
	assert_eq!(
		request(
			&app,
			&a,
			"POST",
			&claim_path,
			json!({"revision":0,"agent":new_ref})
		)
		.await
		.0,
		403
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"a",
				&aidash_domain::nodes::NodeName::derived("a"),
				&reference("model"),
				2,
				true,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	assert_eq!(
		request(
			&app,
			&a,
			"POST",
			&claim_path,
			json!({"revision":0,"agent":new_ref})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.agent_id,
		old_ref.id
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				&old_ref.id,
				&old_ref.version
			)
			.await)
		.await
		.unwrap()
		.config["instructions"],
		"Original instructions"
	);
	// A fresh harness resumes from durable rows, not a current active alias.
	assert!(
		aidash_server::harness::Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"THINKING"
	);
	assert_eq!(
		activate(&app, &f, "a", &original.1, 1, 2, 1, false).await.0,
		200
	);
	// The worker orders both runnable revisions by their last update. The new
	// Run can precede the old Run's next boundary after its first step completes.
	for _ in 0..2 {
		assert!(
			aidash_server::harness::Harness {
				federation: f.clone()
			}
			.worker_once()
			.await
			.unwrap()
		);
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.control == aidash_server::domain::RunControl::Paused
		{
			break;
		}
	}
	let paused = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(paused.control, aidash_server::domain::RunControl::Paused);
	assert_eq!(paused.agent_id, old_ref.id);
	let active = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|current| current.agent_id == new_ref.id)
	.unwrap();
	assert_eq!(active.control, aidash_server::domain::RunControl::Active);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn policy_conditions_delegation_and_denies_apply_to_marketplace_boundaries(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "agent").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("policy-source"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("policy-source")).await;
	let package = publish(&app, &a, "policy-source").await;
	let key = package["key"].as_str().unwrap();
	let path = format!("/api/marketplace/packages/{key}");
	let installation = install(&app, &a, &package, &install_input(&package))
		.await
		.1;
	let install_path = format!(
		"/api/marketplace/installations/{}",
		installation["installation"]["id"].as_str().unwrap()
	);
	let publication = json!({"source":reference("policy-source"),"package_id":"another","author":"A","idempotency_key":Uuid::new_v4()});
	let mut revision = 1;
	for action in [
		"marketplace.browse",
		"marketplace.read",
		"marketplace.install",
		"marketplace.publish",
		"marketplace.share",
		"marketplace.redistribution.manage",
		"installation.configure",
		"registry.export",
	] {
		policy(
			&f,
			"a",
			revision,
			deny(bundle("a", "user"), json!([action])),
		)
		.await;
		revision += 1;
		let result = match action {
			"marketplace.browse" => {
				let result = request(&app, &a, "GET", "/api/marketplace/packages", Value::Null).await;
				assert_eq!(result.1, json!([]));
				continue;
			},
			"marketplace.read" => request(&app, &a, "GET", &path, Value::Null).await,
			"marketplace.install" => install(&app, &a, &package, &install_input(&package)).await,
			"marketplace.share" => request(&app, &a, "PUT", &format!("{path}/audience"), json!({"expected_revision":1,"tenants":["a","b"]})).await,
			"marketplace.redistribution.manage" => request(&app, &a, "PUT", &format!("{path}/consents/b"), json!({"expected_revision":0,"tenants":["b"]})).await,
			"installation.configure" => request(&app, &a, "POST", &install_path, json!({"expected_revision":1,"config":{"transport":{"transport":"http","endpoint":"https://tools.example/changed","replay":"read_only"}},"idempotency_key":Uuid::new_v4()})).await,
			_ => request(&app, &a, "POST", "/api/marketplace/packages", publication.clone()).await,
		};
		assert_eq!(result.0, 403, "deny {action}: {result:?}");
	}
	policy(&f, "a", revision, bundle("a", "user")).await;
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("{path}/audience"),
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	let mut conditional = bundle("b", "agent");
	conditional["policies"][0]["condition"] = json!({"op":"eq","left":{"source":"resource","path":"/owner_tenant"},"right":{"source":"literal","value":"a"}});
	policy(&f, "b", 1, conditional.clone()).await;
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 200);
	conditional["policies"][0]["condition"]["right"]["value"] = json!("b");
	policy(&f, "b", 2, conditional).await;
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 403);
	let mut delegated = bundle("b", "agent");
	delegated["subjects"]["viewer"]["delegated_by"] = json!("parent");
	delegated["subjects"]["parent"] = json!({"kind":"user"});
	policy(&f, "b", 3, delegated).await;
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 403);
	let mut disabled = bundle("b", "agent");
	disabled["subjects"]["viewer"]["enabled"] = json!(false);
	policy(&f, "b", 4, disabled).await;
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 403);
	let mut default_deny = bundle("b", "agent");
	default_deny["policies"] = json!([]);
	policy(&f, "b", 5, default_deny).await;
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 403);
	let mut spoofed = publication;
	spoofed["owner_tenant"] = json!("b");

	let rejected = app
		.clone()
		.native_oneshot(
			http::Request::post("/api/marketplace/packages")
				.header("authorization", format!("Bearer {a}"))
				.header("content-type", "application/json")
				.body(bytes::Bytes::from(spoofed.to_string()))
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(rejected.status, 422);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn readable_distribution_precedes_dependency_preparation_and_bindings_pin_revisions(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	let model: Entry = serde_json::from_value(json!({"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"fixture"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("dependency"),
			)
			.await
	})
	.await
	.unwrap();
	let agent: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"fixture"},"config":{"model":reference("model"),"bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"dependency","version":"1.0.0"},"narrow":{}}],"remove_default":[],"instructions":"Use the exact tool"}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				agent,
			)
			.await
	})
	.await
	.unwrap();
	for id in ["model", "dependency", "agent"] {
		approve(&f, "a", &reference(id)).await;
	}
	approve(&f, "b", &reference("model")).await;
	let dependency = publish(&app, &a, "dependency").await;
	let agent = request(&app, &a, "POST", "/api/marketplace/packages", json!({"source":reference("agent"),"package_id":"agent","author":"A","idempotency_key":Uuid::new_v4()})).await.1;
	let published: Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("document"))
			.from(Alias::new("marketplace_versions"))
			.and_where(Expr::col(Alias::new("key")).eq(Expr::value(agent["key"].as_str().unwrap())))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		published["dependencies"]
			.as_array()
			.unwrap()
			.iter()
			.find(|d| d["reference"]["id"] == "dependency")
			.unwrap()["package"],
		dependency["key"],
		"the published exact dependency supplies its disclosure path"
	);
	for package in [&dependency, &agent] {
		assert_eq!(
			request(
				&app,
				&a,
				"PUT",
				&format!(
					"/api/marketplace/packages/{}/audience",
					package["key"].as_str().unwrap()
				),
				json!({"expected_revision":1,"tenants":["a","b"]})
			)
			.await
			.0,
			200
		);
	}
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!(
				"/api/marketplace/packages/{}",
				agent["key"].as_str().unwrap()
			),
			Value::Null
		)
		.await
		.0,
		200,
		"a readable dependency package must not require a prior installation"
	);
	assert_eq!(
		install(&app, &b, &agent, &install_input(&agent)).await.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			"/api/marketplace/installations",
			Value::Null
		)
		.await
		.1,
		json!([])
	);
	let dep_local = install(&app, &b, &dependency, &install_input(&dependency)).await;
	assert_eq!(dep_local.0, 200, "{dep_local:?}");
	let root = install(&app, &b, &agent, &install_input(&agent)).await;
	assert_eq!(root.0, 200, "{root:?}");
	assert_eq!(
		root.1["entry"]["config"]["bindings"][0]["target"]["id"],
		dep_local.1["entry"]["id"]
	);
	assert_eq!(activate(&app, &f, "b", &root.1, 1, 0, 0, true).await.0, 403);
	assert_eq!(
		activate(&app, &f, "b", &dep_local.1, 1, 0, 0, true).await.0,
		200
	);
	assert_eq!(activate(&app, &f, "b", &root.1, 1, 0, 0, true).await.0, 200);
	let dep_changed = request(&app, &b, "POST", &format!("/api/marketplace/installations/{}",dep_local.1["installation"]["id"].as_str().unwrap()), json!({"expected_revision":1,"config":{"transport":{"transport":"http","endpoint":"https://tools.example/new","replay":"read_only"}},"idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(dep_changed.0, 200, "{dep_changed:?}");
	for config in [
		json!({"model":reference("model")}),
		json!({"tools":[]}),
		json!({"skills":[]}),
		json!({"cluster":null}),
	] {
		let mut input = install_input(&agent);
		input["config"] = config.clone();
		assert_eq!(install(&app, &b, &agent, &input).await.0, 400);
		assert_eq!(
			request(
				&app,
				&b,
				"POST",
				&format!(
					"/api/marketplace/installations/{}",
					root.1["installation"]["id"].as_str().unwrap()
				),
				json!({"expected_revision":1,"config":config,"idempotency_key":Uuid::new_v4()})
			)
			.await
			.0,
			400
		);
	}
	let root_path = format!(
		"/api/marketplace/installations/{}",
		root.1["installation"]["id"].as_str().unwrap()
	);
	let bindings = json!([{"source":reference("dependency"),"target":{"id":dep_changed.1["entry"]["id"],"version":"1.0.0"}}]);
	let next = request(
		&app,
		&b,
		"POST",
		&root_path,
		json!({"expected_revision":1,"config":{"projection_version":null,"harness_contract":null},"bindings":bindings,"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(next.0, 200, "{next:?}");
	// The installed copy names its policies even where the installer nulls them.
	assert_eq!(next.1["entry"]["config"]["projection_version"], "native");
	assert_eq!(
		next.1["entry"]["config"]["harness_contract"],
		"structured@4"
	);
	assert_eq!(next.1["revision"], 2);
	assert_eq!(next.1["approved"], false);
	assert_eq!(next.1["installation"]["active_revision"], 1);
	assert_eq!(
		root.1["entry"]["config"]["bindings"][0]["target"]["id"],
		dep_local.1["entry"]["id"]
	);
	let wrong_kind = json!([{"source":reference("dependency"),"target":reference("model")}]);
	assert_eq!(
		request(
			&app,
			&b,
			"POST",
			&root_path,
			json!({"expected_revision":2,"config":{},"bindings":wrong_kind,"idempotency_key":Uuid::new_v4()})
		)
		.await
		.0,
		403
	);
	// Pending configuration must not replace the still-authorized active
	// dependency when the publisher withdraws distribution to this recipient.
	let mut authority = bundle("b", "user");
	authority["policies"].as_array_mut().unwrap().push(json!({"id":"deny-pending","effect":"deny","subjects":{"any":true},"actions":["installation.read"],"resources":{"kinds":["installation"],"ids":[dep_local.1["installation"]["id"]]},"condition":{"op":"eq","left":{"source":"resource","path":"/installation_revision"},"right":{"source":"literal","value":2}}}));
	policy(&f, "b", 1, authority).await;
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!(
				"/api/marketplace/packages/{}/audience",
				dependency["key"].as_str().unwrap()
			),
			json!({"expected_revision":2,"tenants":["a"]})
		)
		.await
		.0,
		200
	);
	let detail = request(
		&app,
		&b,
		"GET",
		&format!(
			"/api/marketplace/packages/{}",
			agent["key"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(
		detail.0, 200,
		"the active local dependency must retain manifest access: {detail:?}"
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn response_handoff_releases_locks_before_body_drain_and_rechecks_event_replay(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use futures_util::StreamExt;
	use http::Request;

	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("handoff"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("handoff")).await;
	let package = publish(&app, &a, "handoff").await;
	let key = package["key"].as_str().unwrap();
	let audience = format!("/api/marketplace/packages/{key}/audience");
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience,
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	let state = request(&app, &b, "GET", "/api/state", Value::Null).await;
	assert_eq!(state.0, 200, "{state:?}");
	assert!(
		state.1["events"]
			.as_array()
			.unwrap()
			.iter()
			.any(|e| e["kind"] == "marketplace.published" && e["data"]["key"] == key)
	);
	assert!(!state.1["events"].to_string().contains("marketplace.audit"));
	let get = |path: &str| {
		Request::get(path)
			.header("authorization", format!("Bearer {b}"))
			.body(bytes::Bytes::new())
			.unwrap()
	};
	// The shared SSE service must include authorized global Marketplace events,
	// even though this subject has no Thread events. Audit events stay hidden.
	let mut readable = app
		.clone()
		.native_oneshot(get("/api/events/stream?after=0"))
		.await
		.unwrap();
	assert_eq!(readable.status, 200);
	let mut readable = readable.take_stream_body().unwrap();
	let frame = tokio::time::timeout(std::time::Duration::from_secs(3), readable.next())
		.await
		.expect("authorized Marketplace replay must emit a frame")
		.unwrap()
		.unwrap();
	let frame = String::from_utf8_lossy(&frame);
	assert!(frame.contains("marketplace.published"), "{frame}");
	assert!(frame.contains(key), "{frame}");
	assert!(!frame.contains("marketplace.audit"), "{frame}");
	let cursor: i64 = frame
		.lines()
		.find_map(|line| line.strip_prefix("id: "))
		.unwrap()
		.parse()
		.unwrap();
	drop(readable);

	// Disconnect in the middle of the recipient batch. The browser cursor
	// must identify the first copy, even when other Tenants interleave.
	let copies = test_root(async |outside| {
		f.store
			.events(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant("b").unwrap(),
				0,
				None,
				1000,
			)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.filter(|event| {
		event.data["key"] == key
			&& matches!(
				event.kind.as_str(),
				"marketplace.published" | "marketplace.distribution_changed"
			)
	})
	.collect::<Vec<_>>();
	assert_eq!(copies.len(), 2);
	assert_eq!(cursor, copies[0].sequence);
	assert!(frame.contains(&copies[0].id.to_string()), "{frame}");
	let mut reconnect = get("/api/events/stream?after=0");
	reconnect
		.headers_mut()
		.insert("last-event-id", cursor.to_string().parse().unwrap());
	let mut resumed = app.clone().native_oneshot(reconnect).await.unwrap();
	assert_eq!(resumed.status, 200);
	let mut resumed = resumed.take_stream_body().unwrap();
	let chunk = tokio::time::timeout(std::time::Duration::from_secs(3), resumed.next())
		.await
		.expect("recipient cursor skipped the second copy")
		.unwrap()
		.unwrap();
	let data = String::from_utf8_lossy(&chunk);
	assert_eq!(
		data.lines()
			.find_map(|line| line.strip_prefix("id: "))
			.unwrap()
			.parse::<i64>()
			.unwrap(),
		copies[1].sequence
	);
	assert!(data.contains(&copies[1].id.to_string()), "{data}");
	assert!(data.contains("marketplace.distribution_changed"), "{data}");
	assert!(!data.contains("marketplace.audit"), "{data}");
	drop(resumed);
	// Do not poll either body until the distribution has been withdrawn.
	let response = app
		.clone()
		.native_oneshot(get(&format!("/api/marketplace/packages/{key}")))
		.await
		.unwrap();
	assert_eq!(response.status, 200);
	assert_eq!(response.headers["cache-control"], "no-store");
	let mut stream = app
		.clone()
		.native_oneshot(get("/api/events/stream?after=0"))
		.await
		.unwrap();
	assert_eq!(stream.status, 200);
	let withdrawn = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		request(
			&app,
			&a,
			"PUT",
			&audience,
			json!({"expected_revision":2,"tenants":["a"]}),
		),
	)
	.await
	.expect("slow HTTP or SSE consumers must not retain database leases");
	assert_eq!(withdrawn.0, 200);
	let state = request(&app, &b, "GET", "/api/state", Value::Null).await;
	assert_eq!(state.0, 200);
	assert!(
		!state.1["events"].to_string().contains(key),
		"withdrawn package leaked through initial state"
	);

	let authorized_before_revoke = finite_body(response).await;
	assert!(String::from_utf8_lossy(&authorized_before_revoke).contains("handoff"));
	let mut frames = stream.take_stream_body().unwrap();
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(650), frames.next())
			.await
			.is_err(),
		"replay admitted before withdrawal must not newly queue a protected frame"
	);
	drop(frames);
	let polled = request(&app, &b, "GET", "/api/events", Value::Null).await;
	assert_eq!(
		polled,
		(
			200,
			json!({"cursor": 0, "partial": false, "events": [], "unconfirmed": []})
		)
	);
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!("/api/marketplace/packages/{key}"),
			Value::Null
		)
		.await
		.0,
		403
	);
	let events =
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap();
	let audit = events
		.iter()
		.find(|e| {
			e.kind == "marketplace.audit"
				&& e.data["outcome"] == "denied"
				&& e.data["tenant"] == "b"
		})
		.expect("resource denial audit survives the rolled back request");
	assert!(audit.data["request_id"].is_string());
	assert!(audit.data["policy_revision"].is_number());
	assert!(!audit.data.to_string().contains(&b));
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn each_audience_tenant_reads_its_own_copy_of_the_events_and_no_other_tenant_reads_one(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use aidash_application::tenancy::TenancyScope;
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	token(&f, "b", "user").await;
	let c = token(&f, "c", "user").await;
	token(&f, "gone", "user").await;
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("tenant_deletions"))
			.columns(
				[
					"id",
					"tenant",
					"deleted_at",
					"deleted_by_kind",
					"purge_after",
					"purge_failures",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value("gone"))
					.expr(Expr::cust("now()"))
					.expr(Expr::value("deployment_administrator"))
					.expr(Expr::cust("now() + interval '30 days'"))
					.expr(Expr::value(0_i64))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("announced"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("announced")).await;
	let package = publish(&app, &a, "announced").await;
	let key = package["key"].as_str().unwrap();
	let marketplace_events = |tenant: &'static str| {
		let store = &f.store;
		async move {
			test_root(async |outside| {
				store
					.events(
						outside,
						&TenancyScope::tenant(tenant).unwrap(),
						0,
						None,
						1000,
					)
					.await
			})
			.await
			.unwrap()
			.into_iter()
			.filter(|e| e.kind.starts_with("marketplace.") && e.data["key"] == key)
			.map(|e| e.kind)
			.collect::<Vec<_>>()
		}
	};
	assert_eq!(marketplace_events("a").await, ["marketplace.published"]);
	// Act: the audience names a Tenant with no root record and a deleted one beside a real one.
	let shared = request(
		&app,
		&a,
		"PUT",
		&format!("/api/marketplace/packages/{key}/audience"),
		json!({"expected_revision":1,"tenants":["a","b","ghost","gone"]}),
	)
	.await;
	assert_eq!(shared.0, 200, "{shared:?}");
	// Assert: the publisher keeps its own events, and b has its own copies.
	assert_eq!(
		marketplace_events("a").await,
		["marketplace.published", "marketplace.distribution_changed"]
	);
	assert_eq!(
		marketplace_events("b").await,
		["marketplace.published", "marketplace.distribution_changed"]
	);
	assert!(marketplace_events("c").await.is_empty());
	assert!(marketplace_events("ghost").await.is_empty());
	assert!(marketplace_events("gone").await.is_empty());
	// A Tenant outside the audience reads none through any surface.
	let polled = request(&app, &c, "GET", "/api/events?after=0", Value::Null).await;
	assert_eq!(polled.0, 200, "{polled:?}");
	assert!(!polled.1.to_string().contains(key), "{polled:?}");
	let state = request(&app, &c, "GET", "/api/state", Value::Null).await;
	assert_eq!(state.0, 200, "{state:?}");
	assert!(!state.1["events"].to_string().contains(key), "{state:?}");
	// A consent change is the owner's to read, so it reaches no recipient.
	let consent = request(
		&app,
		&a,
		"PUT",
		&format!("/api/marketplace/packages/{key}/consents/b"),
		json!({"expected_revision":0,"tenants":["b"]}),
	)
	.await;
	assert_eq!(consent.0, 200, "{consent:?}");
	assert_eq!(marketplace_events("a").await.len(), 3);
	assert_eq!(marketplace_events("b").await.len(), 2);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[case("dependency", false)]
#[case("dependency", true)]
#[case("consent", false)]
#[case("consent", true)]
#[tokio::test]
async fn live_dependency_and_consent_leases_order_installation_with_revocation(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
	#[case] boundary: &str,
	#[case] installation_wins: bool,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	let c = token(&f, "c", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("race-root"),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("race-dependency"),
			)
			.await
	})
	.await
	.unwrap();
	for tenant in ["a", "c"] {
		approve(&f, tenant, &reference("race-dependency")).await;
	}
	approve(&f, "a", &reference("race-root")).await;
	let publication = request(&app, &a, "POST", "/api/marketplace/packages", json!({"source":reference("race-root"),"package_id":"root","author":"A","dependencies":if boundary=="dependency" { vec![reference("race-dependency")] } else {vec![]},"idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(publication.0, 200, "{publication:?}");
	let mut package = publication.1;
	let source_key = package["key"].as_str().unwrap().to_owned();
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{source_key}/audience"),
			json!({"expected_revision":1,"tenants":["a","b","c"]})
		)
		.await
		.0,
		200
	);
	let consent_path = format!("/api/marketplace/packages/{source_key}/consents/b");
	if boundary == "consent" {
		assert_eq!(
			request(
				&app,
				&a,
				"PUT",
				&consent_path,
				json!({"expected_revision":0,"tenants":["b","c"]})
			)
			.await
			.0,
			200
		);
		let imported = install(&app, &b, &package, &install_input(&package)).await;
		assert_eq!(imported.0, 200);
		assert_eq!(
			activate(&app, &f, "b", &imported.1, 1, 0, 0, true).await.0,
			200
		);
		package = request(&app, &b, "POST", "/api/marketplace/packages", json!({"source":{"id":imported.1["entry"]["id"],"version":"1.0.0"},"package_id":"child","author":"B","idempotency_key":Uuid::new_v4()})).await.1;
		assert_eq!(
			request(
				&app,
				&b,
				"PUT",
				&format!(
					"/api/marketplace/packages/{}/audience",
					package["key"].as_str().unwrap()
				),
				json!({"expected_revision":1,"tenants":["b","c"]})
			)
			.await
			.0,
			200
		);
	}
	let mut event_barrier_tx = None;
	let mut tracked_barrier = None;
	if installation_wins {
		let mut barrier = f.store.pool.fixture_driver().begin().await.unwrap();
		event_barrier(&mut barrier).await;
		event_barrier_tx = Some(barrier);
	} else {
		let mut barrier = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		if boundary == "consent" {
			aidash_server::database::lock_order::advisory_xact(
				barrier.as_mut(),
				aidash_server::database::lock_order::LockResource::AdvisoryDistribution,
				aidash_server::database::lock_order::LockKey::Int(74_003_201),
				vec![Expr::value(74_003_201_i64).into()],
			)
			.await
			.unwrap();
		}
		if boundary == "dependency" {
			aidash_server::database::native::query(
				&Query::update()
					.table(Alias::new("authorization_catalog"))
					.value(Alias::new("enabled"), false)
					.and_where(Expr::cust("tenant='c' AND entry_id='race-dependency'"))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *barrier)
			.await
			.unwrap();
		} else {
			let consent_key = aidash_server::registry::digest(&json!([source_key, "b"]))
				.trim_start_matches("sha256:")
				.to_owned();
			{
				let query_bind_1 = consent_key;
				let query_bind_2 = json!({"revision":2,"tenants":[]});
				aidash_server::database::native::query(
					&Query::update()
						.table(Alias::new("marketplace_consents"))
						.value_expr(
							Alias::new("document"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(key=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *barrier)
				.await
			}
			.unwrap();
		}
		tracked_barrier = Some(barrier);
	}
	let (app2, c2, package2) = (app.clone(), c.clone(), package.clone());
	let installing =
		tokio::spawn(
			async move { install(&app2, &c2, &package2, &install_input(&package2)).await },
		);
	if installation_wins {
		wait_for_event_writer(&f, event_barrier_tx.as_mut().unwrap()).await;
	} else if boundary == "consent" {
		wait_for_lock(&f, &schema, "%74003201%").await;
	} else {
		let holder: i32 = aidash_server::database::native::query_scalar(&catalog_wait::pid_query())
			.scalar_one(&mut **tracked_barrier.as_mut().unwrap())
			.await
			.unwrap();
		catalog_wait::wait(f.store.pool.fixture_driver(), holder).await;
	}
	let revoking = if installation_wins {
		let (app2, a2, f2) = (app.clone(), a.clone(), f.clone());
		let dependency = boundary == "dependency";
		let task = tokio::spawn(async move {
			if dependency {
				aidash_server::database::run_owner(aidash_server::database::run_root(
					async |outside| {
						Authorization {
							pool: f2.store.pool.clone(),
						}
						.set_catalog(
							outside,
							"c",
							&aidash_domain::nodes::NodeName::derived("c"),
							&reference("race-dependency"),
							1,
							false,
							"deployment_administrator",
						)
						.await
					},
				))
				.await
				.unwrap();
			} else {
				assert_eq!(
					request(
						&app2,
						&a2,
						"PUT",
						&consent_path,
						json!({"expected_revision":1,"tenants":[]})
					)
					.await
					.0,
					200
				);
			}
		});
		wait_for_lock(
			&f,
			&schema,
			if dependency {
				// Installation may carry approvals, so it holds the Tenant policy
				// before the catalog row; withdrawal waits at that earlier lock.
				"%aidash_lock_policy(%"
			} else {
				"%74003201%"
			},
		)
		.await;
		Some(task)
	} else {
		None
	};
	if let Some(barrier) = event_barrier_tx {
		barrier.commit().await.unwrap();
	}
	if let Some(barrier) = tracked_barrier {
		barrier.commit().await.unwrap();
	}
	let result = installing.await.unwrap();
	if let Some(task) = revoking {
		task.await.unwrap();
	}
	assert_eq!(
		result.0,
		if installation_wins { 200 } else { 403 },
		"{boundary}: {result:?}"
	);
	let successes =
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.into_iter()
			.filter(|e| e.kind == "marketplace.installed" && e.data["tenant"] == "c")
			.count();
	assert_eq!(successes, usize::from(installation_wins));
	assert_eq!(
		install(&app, &c, &package, &install_input(&package))
			.await
			.0,
		403
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn immutable_versions_replays_and_recovery_keep_their_authority_boundaries(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	// Migrations run as the table owner, as a deployment's migration Job does.
	let connection = reinhardt::db::backends::DatabaseConnection::new(Arc::new(
		reinhardt::db::backends::dialect::PostgresBackend::new(
			common::owner_pool(f.store.pool.fixture_driver()).await,
		),
	));
	let migrations = reinhardt::db::migrations::FilesystemSource::new(
		std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"),
	)
	.all_migrations()
	.await
	.unwrap();
	let mut executor =
		reinhardt::db::migrations::executor::DatabaseMigrationExecutor::new(connection);
	// Replay the complete native graph; a frozen baseline is never unrecorded.
	let replay = executor.apply_migrations(&migrations).await.unwrap();
	assert!(replay.applied.is_empty());
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("immutable-source"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("immutable-source")).await;
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("published-later"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("published-later")).await;
	approve(&f, "b", &reference("published-later")).await;
	let input = json!({"source":reference("immutable-source"),"package_id":"immutable","author":"A","dependencies":[reference("published-later")],"idempotency_key":Uuid::new_v4()});
	let published = request(&app, &a, "POST", "/api/marketplace/packages", input.clone()).await;
	assert_eq!(published.0, 200, "{published:?}");
	let renewed = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, "a", "viewer", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;
	assert_eq!(
		request(
			// Act: rebuild the application to verify the committed request can be retried.
			&common::application(f.clone()).await,
			&renewed,
			"POST",
			"/api/marketplace/packages",
			input.clone()
		)
		.await,
		published
	);
	assert_eq!(
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.iter()
			.filter(|e| e.kind == "marketplace.published")
			.count(),
		1
	);
	// Publishing an already-readable dependency later must not reinterpret an
	// earlier idempotent result's immutable provenance/graph.
	publish(&app, &a, "published-later").await;
	assert_eq!(
		request(
			&app,
			&renewed,
			"POST",
			"/api/marketplace/packages",
			input.clone()
		)
		.await,
		published
	);
	let key = published.1["key"].as_str().unwrap();
	let audience = format!("/api/marketplace/packages/{key}/audience");
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience,
			json!({"expected_revision":1,"tenants":["a","b"]})
		)
		.await
		.0,
		200
	);
	let mut second = tool("immutable-source");
	second.version = "2.0.0".into();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				second,
			)
			.await
	})
	.await
	.unwrap();
	let second_ref = EntityRef {
		id: "immutable-source".into(),
		version: "2.0.0".into(),
	};
	approve(&f, "a", &second_ref).await;
	let second = request(&app,&a,"POST","/api/marketplace/packages",json!({"source":second_ref,"package_id":"immutable","author":"A","idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(second.0, 200, "{second:?}");
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!(
				"/api/marketplace/packages/{}",
				second.1["key"].as_str().unwrap()
			),
			Value::Null
		)
		.await
		.0,
		403,
		"audiences never carry to a new version"
	);
	let installed = install(&app, &a, &published.1, &install_input(&published.1)).await;
	assert_eq!(installed.0, 200);
	let protected_id = installed.1["installation"]["id"].as_str().unwrap();
	let replay_id = Uuid::new_v4();
	let mut repeated = install_input(&published.1);
	repeated["idempotency_key"] = json!(replay_id);
	assert_eq!(install(&app, &a, &published.1, &repeated).await.0, 200);
	let mut permission = bundle("a", "user");
	permission["policies"].as_array_mut().unwrap().push(json!({"id":"old-result","effect":"deny","subjects":{"any":true},"actions":["installation.read"],"resources":{"kinds":["installation"],"ids":[protected_id]}}));
	policy(&f, "a", 1, permission).await;
	let mut changed_target = install_input(&second.1);
	changed_target["idempotency_key"] = json!(replay_id);
	assert_eq!(
		install(&app, &a, &second.1, &changed_target).await.0,
		403,
		"a changed target must not probe an old now-hidden idempotency result"
	);
	policy(&f, "a", 2, bundle("a", "user")).await;
	let mut changed = input.clone();
	changed["author"] = json!("replacement");
	changed["idempotency_key"] = json!(Uuid::new_v4());
	assert_eq!(
		request(&app, &a, "POST", "/api/marketplace/packages", changed)
			.await
			.0,
		409
	);
	assert_eq!(
		request(
			&app,
			&a,
			"PUT",
			&audience,
			json!({"expected_revision":2,"tenants":["b"]})
		)
		.await
		.0,
		200
	);
	let installation_path = format!("/api/marketplace/installations/{protected_id}");
	let before_replay = request(&app, &a, "GET", &installation_path, Value::Null).await;
	assert_eq!(before_replay.0, 200, "{before_replay:?}");
	// A native baseline replay must retain populated tenant projections exactly.
	let replay = executor.apply_migrations(&migrations).await.unwrap();
	assert!(replay.applied.is_empty());
	let after_replay = request(&app, &a, "GET", &installation_path, Value::Null).await;
	assert_eq!(after_replay, before_replay);
	policy(
		&f,
		"a",
		3,
		deny(bundle("a", "user"), json!(["marketplace.read"])),
	)
	.await;
	assert_eq!(
		request(&app, &a, "POST", "/api/marketplace/packages", input)
			.await
			.0,
		403,
		"publication replay cannot recover currently denied read access"
	);

	// Even trusted SQL callers cannot overwrite immutable published bytes.
	let update = Query::update()
		.table(Alias::new("marketplace_versions"))
		.value_expr(
			Alias::new("document"),
			Expr::cust("jsonb_set(document,'{manifest_source}','\"corrupted\"'::jsonb)"),
		)
		.and_where(Expr::cust("key=$1"))
		.to_string(PostgresQueryBuilder);
	assert!(
		sqlx::query(&update)
			.bind(key)
			.execute(f.store.pool.fixture_driver())
			.await
			.is_err()
	);
	// Fault injection only: SeaQuery has no ALTER TRIGGER API. A corrupted
	// backing store must still fail digest verification before sending bytes.
	// Only the table owner can disable its trigger.
	let owner = common::owner_pool(f.store.pool.fixture_driver()).await;
	sqlx::query("ALTER TABLE marketplace_versions DISABLE TRIGGER marketplace_immutable")
		.execute(&owner)
		.await
		.unwrap();
	sqlx::query(&update)
		.bind(key)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("ALTER TABLE marketplace_versions ENABLE TRIGGER marketplace_immutable")
		.execute(&owner)
		.await
		.unwrap();
	assert_eq!(
		request(
			&app,
			&b,
			"GET",
			&format!("/api/marketplace/packages/{key}"),
			Value::Null
		)
		.await
		.0,
		409
	);
	assert_eq!(
		install(&app, &b, &published.1, &install_input(&published.1))
			.await
			.0,
		409
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn marketplace_event_polling_bounds_candidates_and_advances_past_denials(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("events"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("events")).await;
	let package = publish(&app, &a, "events").await;
	let installed = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	let after =
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.last()
			.unwrap()
			.sequence;
	let identity = match aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: f.store.pool.clone(),
		})
		.authenticate(outside, &a)
		.await
	})
	.await
	.unwrap()
	{
		aidash_server::authorization::identity::Actor::Subject(identity) => identity,
		_ => unreachable!(),
	};
	let reader = aidash_server::authorization::thread::Threads {
		store: f.store.clone(),
		identity,
	};
	// Each event is written in its own Tenant's scope, as the Marketplace does:
	// row-level security hides Tenant b's events from Tenant a outright, while
	// Tenant a's audits and removed installations stay visible to the database
	// and are denied only by the reader's authority check.
	let scope_a = aidash_application::tenancy::TenancyScope::tenant("a").unwrap();
	let scope_b = aidash_application::tenancy::TenancyScope::tenant("b").unwrap();
	// Tenant b exists, so that its events can reference its root record.
	token(&f, "b", "user").await;
	// Event sequence allocation serializes writers, so each Tenant's batch
	// commits before the next one starts.
	let mut tx_b = f.store.pool.begin(&scope_b).await.unwrap();
	for _ in 0..512 {
		f.store
			.event(
				&mut tx_b,
				None,
				"marketplace.installed",
				json!({"tenant":"b","installation":"foreign"}),
			)
			.await
			.unwrap();
	}
	tx_b.commit().await.unwrap();
	let mut tx = f.store.pool.begin(&scope_a).await.unwrap();
	for _ in 0..512 {
		f.store
			.event(
				&mut tx,
				None,
				"marketplace.audit",
				json!({"tenant":"a","installation":installed.1["installation"]["id"]}),
			)
			.await
			.unwrap();
	}
	let mut denied_id = None;
	for i in 0..4097 {
		let event = f
			.store
			.event(
				&mut tx,
				None,
				"marketplace.installed",
				json!({"tenant":"a","installation":"removed-installation","revision":1}),
			)
			.await
			.unwrap();
		if i == 4095 {
			denied_id = Some(event);
		}
	}
	tx.commit().await.unwrap();
	let denied_cursor = test_root(async |outside| {
		f.store
			.committed_event(outside, &scope_a, denied_id.unwrap())
			.await
	})
	.await
	.unwrap()
	.sequence;
	// A state snapshot must release its authority lease after bounded work,
	// even when older visible events exist behind thousands of denials.
	let state = request(&app, &a, "GET", "/api/state", Value::Null).await;
	assert_eq!(state.0, 200, "{state:?}");
	assert_eq!(state.1["events"], json!([]));
	let mut tx = f.store.pool.begin(&scope_a).await.unwrap();
	let visible = f
		.store
		.event(
			&mut tx,
			None,
			"marketplace.installed",
			json!({"tenant":"a","installation":installed.1["installation"]["id"],"revision":1}),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let visible =
		test_root(async |outside| f.store.committed_event(outside, &scope_a, visible).await)
			.await
			.unwrap();
	let response = app
		.clone()
		.native_oneshot(
			http::Request::get(format!("/api/events?after={after}"))
				.header("authorization", format!("Bearer {a}"))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(response.status, 200);
	assert_eq!(
		response.headers["x-aidash-event-cursor"],
		denied_cursor.to_string()
	);
	let first: Value = serde_json::from_slice(&finite_body(response).await).unwrap();
	assert_eq!(
		first,
		json!({"cursor": denied_cursor, "partial": true, "events": [], "unconfirmed": []})
	);
	let cursor = first["cursor"].as_i64().unwrap();
	let page = request(
		&app,
		&a,
		"GET",
		&format!("/api/events?after={cursor}"),
		Value::Null,
	)
	.await;
	assert_eq!(page.0, 200, "{page:?}");
	assert_eq!(page.1["cursor"], visible.sequence);
	assert_eq!(page.1["partial"], false);
	assert_eq!(page.1["events"][0]["sequence"], visible.sequence);
	let (events, cursor) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			reader.poll_events(outside, after, None, 1000).await
		}))
		.await
		.unwrap();
	assert!(
		events.is_empty(),
		"one poll must stop before the distant visible event"
	);
	assert_eq!(
		cursor, denied_cursor,
		"audits and foreign tenants must not consume the candidate budget"
	);
	let (events, cursor) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			reader.poll_events(outside, cursor, None, 1000).await
		}))
		.await
		.unwrap();
	assert_eq!(
		events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
		vec![visible.sequence]
	);
	assert_eq!(cursor, visible.sequence);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[case("install", "logout", false)]
#[case("install", "logout", true)]
#[case("activation", "logout", false)]
#[case("activation", "logout", true)]
#[case("administration", "logout", false)]
#[case("administration", "logout", true)]
#[case("administration", "deployment_administrator_grant", false)]
#[case("administration", "deployment_administrator_grant", true)]
#[case("administration", "expiry", false)]
#[tokio::test]
async fn browser_authority_is_ordered_with_pending_marketplace_requests(
	#[future(awt)]
	#[from(browser_oidc_application)]
	application_fixture: common::ApplicationFixture,
	#[case] operation: &str,
	#[case] revocation: &str,
	#[case] mutation_wins: bool,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	use sha2::{Digest, Sha256};

	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("browser-source"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("browser-source")).await;
	let package = publish(&app, &a, "browser-source").await;
	let identity = Uuid::new_v4();
	let session = Uuid::new_v4();
	let mapping = Uuid::new_v4();
	let issued = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, "a", "viewer", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap();
	{
		let query_bind_1 = identity;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_identities"))
				.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(Expr::cust("'https://accounts.google.com'"))
						.expr(Expr::cust("'fixture-user'"))
						.expr(Expr::cust("clock_timestamp()"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	{
		let query_bind_1 = session;
		let query_bind_2 = identity;
		let query_bind_3 = common::browser_session_digest(b"marketplace-test-session");
		let query_bind_4 = Sha256::digest(b"marketplace-test-csrf").to_vec();
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_sessions"))
				.columns(
					[
						"id",
						"identity_id",
						"token_hash",
						"csrf_hash",
						"expires_at",
						"created_at",
						"last_activity_at",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						))
						.expr(Expr::cust("clock_timestamp()+interval '1 hour'"))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::cust("clock_timestamp()"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	{
		let query_bind_1 = mapping;
		let query_bind_2 = identity;
		let query_bind_3 = issued.credential.id;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_mappings"))
				.columns(
					["id", "identity_id", "tenant", "subject", "credential_id"].map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(Expr::cust("'a'"))
						.expr(Expr::cust("'viewer'"))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();

	let deployment_administrator = operation == "administration";
	if deployment_administrator {
		{
			let query_bind_1 = identity;
			sqlx::query(
				&Query::insert()
					.into_table(Alias::new("dashboard_deployment_administrator_grants"))
					.columns(["identity_id", "enabled", "revision"].map(Alias::new))
					.from_subquery(
						Query::select()
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.expr(Expr::cust("TRUE"))
							.expr(Expr::cust("1"))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
	}
	let (method, path, input, event_kind) = match operation {
		"install" => (
			"POST",
			format!(
				"/api/marketplace/packages/{}/install",
				package["key"].as_str().unwrap()
			),
			install_input(&package),
			"marketplace.installed",
		),
		"administration" => {
			let installed = install(&app, &a, &package, &install_input(&package)).await;
			assert_eq!(installed.0, 200, "{installed:?}");
			(
				"GET",
				"/api/marketplace/administration?tenant=a".into(),
				Value::Null,
				"marketplace.installed",
			)
		}
		"activation" => {
			let installed = install(&app, &a, &package, &install_input(&package)).await;
			assert_eq!(installed.0, 200, "{installed:?}");
			(
				"POST",
				format!(
					"/api/marketplace/installations/{}/activation",
					installed.1["installation"]["id"].as_str().unwrap()
				),
				json!({"tenant":"a","revision":1,"expected_activation_revision":0,"expected_catalog_revision":0,"enabled":true}),
				"marketplace.activation_changed",
			)
		}
		_ => unreachable!(),
	};
	let before =
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.iter()
			.filter(|e| e.kind == event_kind)
			.count();
	if revocation == "expiry" {
		{
			let query_bind_1 = session;
			sqlx::query(
				&Query::update()
					.table(Alias::new("dashboard_sessions"))
					.value_expr(
						Alias::new("expires_at"),
						Expr::cust("clock_timestamp()+interval '2 seconds'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
	}
	let grant_revoke = Query::update()
		.table(Alias::new("dashboard_deployment_administrator_grants"))
		.value_expr(Alias::new("enabled"), Expr::cust("FALSE"))
		.value_expr(Alias::new("revision"), Expr::cust("revision+1"))
		.and_where(Expr::cust("identity_id=$1"))
		.to_string(PostgresQueryBuilder);
	let cookie_request = |method: &str, path: &str, value: Value| {
		http::Request::builder()
			.method(method)
			.uri(path)
			.header("cookie", "__Host-aidash-session=marketplace-test-session")
			.header("origin", "https://127.0.0.1:8080")
			.header("x-aidash-csrf", "marketplace-test-csrf")
			.header(
				"x-aidash-context",
				if deployment_administrator {
					"deployment_administrator".into()
				} else {
					format!("mapping:a:{mapping}")
				},
			)
			.header("content-type", "application/json")
			.body(bytes::Bytes::from(value.to_string()))
			.unwrap()
	};
	let mut event_barrier_tx = None;
	let mut tracked_barrier = None;
	let wait_at_commit = mutation_wins || revocation == "expiry";
	if wait_at_commit && operation != "administration" {
		let mut barrier = f.store.pool.fixture_driver().begin().await.unwrap();
		event_barrier(&mut barrier).await;
		event_barrier_tx = Some(barrier);
	} else {
		let mut barrier = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		if wait_at_commit {
			aidash_server::database::lock_order::advisory_xact(
				barrier.as_mut(),
				aidash_server::database::lock_order::LockResource::AdvisoryDistribution,
				aidash_server::database::lock_order::LockKey::Int(74_003_201),
				vec![Expr::value(74_003_201_i64).into()],
			)
			.await
			.unwrap();
		} else if revocation == "deployment_administrator_grant" {
			aidash_server::database::native::query(&grant_revoke)
				.bind(identity)
				.execute(&mut *barrier)
				.await
				.unwrap();
		} else {
			let query_bind_1 = session;
			aidash_server::database::native::query(
				&Query::update()
					.table(Alias::new("dashboard_sessions"))
					.value_expr(Alias::new("revoked_at"), Expr::cust("clock_timestamp()"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *barrier)
			.await
			.unwrap();
		}
		tracked_barrier = Some(barrier);
	}
	let request = cookie_request(method, &path, input);
	let app2 = app.clone();
	let installing = tokio::spawn(async move { app2.native_oneshot(request).await.unwrap() });
	if wait_at_commit && operation != "administration" {
		wait_for_event_writer(&f, event_barrier_tx.as_mut().unwrap()).await;
	} else {
		wait_for_lock(
			&f,
			&schema,
			if wait_at_commit {
				"%74003201%"
			} else if revocation == "deployment_administrator_grant" {
				"%dashboard_deployment_administrator_grants%"
			} else {
				"%dashboard_sessions%"
			},
		)
		.await;
	}
	let revoking = if mutation_wins {
		let task = if revocation == "deployment_administrator_grant" {
			let pool = f.store.pool.fixture_driver().clone();
			let sql = grant_revoke.clone();
			tokio::spawn(async move {
				sqlx::query(&sql)
					.bind(identity)
					.execute(&pool)
					.await
					.unwrap();
				200u16
			})
		} else {
			let request = cookie_request("POST", "/auth/logout", json!({}));
			let app2 = app.clone();
			tokio::spawn(async move { app2.native_oneshot(request).await.unwrap().status.as_u16() })
		};
		wait_for_lock(
			&f,
			&schema,
			if revocation == "deployment_administrator_grant" {
				"%dashboard_deployment_administrator_grants%"
			} else {
				"%dashboard_sessions%"
			},
		)
		.await;
		Some(task)
	} else {
		None
	};
	if revocation == "expiry" {
		tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	}
	if let Some(barrier) = event_barrier_tx {
		barrier.commit().await.unwrap();
	}
	if let Some(barrier) = tracked_barrier {
		barrier.commit().await.unwrap();
	}
	assert_eq!(
		installing.await.unwrap().status.as_u16(),
		if mutation_wins {
			200
		} else if revocation == "deployment_administrator_grant" {
			403
		} else {
			401
		}
	);
	if let Some(task) = revoking {
		assert_eq!(
			task.await.unwrap(),
			if revocation == "deployment_administrator_grant" {
				200
			} else {
				204
			}
		);
	}
	assert_eq!(
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 1000).await)
			.await
			.unwrap()
			.iter()
			.filter(|e| e.kind == event_kind)
			.count(),
		before + usize::from(mutation_wins && operation != "administration")
	);
	// The separate durable credential stays valid after logout; the browser
	// session does not become a lifetime requirement for an already admitted Run.
	assert!(
		aidash_server::database::test_root(async |outside| Authorization {
			pool: f.store.pool.clone()
		}
		.authenticate(outside, &issued.token)
		.await)
		.await
		.is_ok()
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn global_event_cursors_bound_thread_and_marketplace_candidates(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use futures_util::StreamExt;
	use http::Request;

	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let thread = request(
		&app,
		&a,
		"POST",
		"/api/threads",
		json!({
			"title":"Cursor","request":"Track event cursors","target_kind":"node",
			"target":{"id":aidash_domain::nodes::NodeName::derived("a"),"version":"1"}
		}),
	)
	.await;
	assert_eq!(thread.0, 200);
	let ws = thread.1["id"].as_str().unwrap().parse().unwrap();
	let mut after = 0;
	for i in 0..501 {
		after = test_root(async |outside| {
			f.store
				.emit(
					outside,
					&TEST_FIXTURE,
					Some(ws),
					"thread.updated",
					json!({"id":ws,"number":i}),
				)
				.await
		})
		.await
		.unwrap()
		.sequence;
	}
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("cursor-source"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("cursor-source")).await;
	let package = publish(&app, &a, "cursor-source").await;
	let newest = test_root(async |outside| {
		f.store
			.emit(
				outside,
				&TEST_FIXTURE,
				Some(ws),
				"thread.updated",
				json!({"id":ws,"number":502}),
			)
			.await
	})
	.await
	.unwrap();
	let result = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		request(
			&app,
			&a,
			"GET",
			&format!("/api/events?after={after}&limit=1000"),
			Value::Null,
		),
	)
	.await
	.expect("global polling must advance past a full page of old thread events");
	assert_eq!(result.0, 200);
	let events = result.1["events"].as_array().unwrap();
	assert!(
		events
			.iter()
			.all(|e| e["sequence"].as_i64().unwrap() > after)
	);
	assert!(events.iter().any(|e| e["data"]["key"] == package["key"]));
	assert!(events.iter().any(|e| e["sequence"] == newest.sequence));
	let mut response = app
		.clone()
		.native_oneshot(
			Request::get(format!("/api/events/stream?after={after}"))
				.header("authorization", format!("Bearer {a}"))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(response.status, 200);
	let mut frames = response.take_stream_body().unwrap();
	let frame = tokio::time::timeout(std::time::Duration::from_secs(5), frames.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let frame = String::from_utf8_lossy(&frame);
	assert!(
		frame.contains("marketplace.published"),
		"old thread frames must not replay: {frame}"
	);
	drop(frames);
	let state = request(&app, &a, "GET", "/api/state", Value::Null).await;
	assert_eq!(state.0, 200);
	assert!(
		state.1["events"]
			.as_array()
			.unwrap()
			.iter()
			.any(|e| e["data"]["key"] == package["key"])
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn transitive_bindings_cannot_claim_to_rewrite_immutable_dependencies(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	let model:Entry=serde_json::from_value(json!({"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"fixture"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	let agent:Entry=serde_json::from_value(json!({"id":"nested","version":"1.0.0","kind":"agent","name":{"en":"Nested"},"description":{"en":"fixture"},"config":{"model":reference("model"),"instructions":"Nested agent","bindings":[],"remove_default":[]}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				agent.clone(),
			)
			.await
	})
	.await
	.unwrap();
	let mut replacement = agent.clone();
	replacement.id = "replacement".into();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				replacement,
			)
			.await
	})
	.await
	.unwrap();
	let mut bridge = tool("bridge");
	bridge.config = json!({"registry_deployment":f.config.deployment,"provider":"integration.agent@1","operation":"invoke","default_alias":"delegate","tier":"integration","transport":{"transport":"agent","node_id":f.config.deployment,"agent":reference("nested")}});
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				bridge,
			)
			.await
	})
	.await
	.unwrap();
	let mut root = agent;
	root.id = "root".into();
	root.binding_normalization = None;
	root.config["bindings"] = json!([{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"bridge","version":"1.0.0"},"narrow":{}}]);
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				root,
			)
			.await
	})
	.await
	.unwrap();
	for id in ["model", "nested", "replacement", "bridge", "root"] {
		approve(&f, "a", &reference(id)).await;
	}
	let package = publish(&app, &a, "root").await;
	let mut input = install_input(&package);
	input["bindings"] = json!([{"source":reference("nested"),"target":reference("replacement")}]);
	assert_eq!(install(&app, &a, &package, &input).await.0, 403);
	let installed = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	assert_eq!(request(&app, &a, "POST", &format!("/api/marketplace/installations/{}",installed.1["installation"]["id"].as_str().unwrap()),
		json!({"expected_revision":1,"config":{},"bindings":input["bindings"],"idempotency_key":Uuid::new_v4()})).await.0, 403);
	let bridge_package = request(&app, &a, "POST", "/api/marketplace/packages", json!({"source":reference("bridge"),"package_id":"bridge","author":"A","idempotency_key":Uuid::new_v4()})).await.1;
	let mut bridge_input = install_input(&bridge_package);
	bridge_input["bindings"] = input["bindings"].clone();
	let bound = install(&app, &a, &bridge_package, &bridge_input).await;
	assert_eq!(bound.0, 200, "direct bindings must still work: {bound:?}");
	assert_eq!(
		bound.1["entry"]["config"]["transport"]["agent"],
		json!(reference("replacement"))
	);
	for config in [
		json!({"agent":reference("replacement")}),
		json!({"node_id":f.config.deployment}),
		json!({"transport":"agent"}),
	] {
		bridge_input["config"] = config;
		bridge_input["idempotency_key"] = json!(Uuid::new_v4());
		assert_eq!(
			install(&app, &a, &bridge_package, &bridge_input).await.0,
			400
		);
	}
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn installation_rejects_missing_private_knowledge(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	use sha2::{Digest, Sha256};
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	let model: Entry = serde_json::from_value(json!({"id":"private-model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"fixture"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	let documents = json!([{"name":"Note","media_type":"text/plain","text":"source"}]);
	let digest = format!("{:x}", Sha256::digest(documents.to_string().as_bytes()));
	let agent: Entry = serde_json::from_value(json!({"id":"private-agent","version":"1.0.0","kind":"source","name":{"en":"Private Source"},"description":{"en":"fixture"},"config":{"schema_version":1,"source":{"adapter":"private_references","digest":digest}}})).unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				agent,
			)
			.await
	})
	.await
	.unwrap();
	for id in ["private-model", "private-agent"] {
		approve(&f, "a", &reference(id)).await;
	}
	let package = publish(&app, &a, "private-agent").await;
	let failed = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(failed.0, 403, "{failed:?}");
	{
		let query_bind_1 = "private-agent";
		let query_bind_2 = "1.0.0";
		let query_bind_3 = json!([]);
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("agent_knowledge"))
				.columns(["tenant", "agent_id", "agent_version", "documents"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value("a"))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let mismatched = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(mismatched.0, 403, "{mismatched:?}");
	{
		let query_bind_1 = documents;
		sqlx::query(
			&Query::update()
				.table(Alias::new("agent_knowledge"))
				.value_expr(
					Alias::new("documents"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					),
				)
				.and_where(Expr::cust(
					"agent_id='private-agent' AND agent_version='1.0.0'",
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let installed = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn source_and_administration_pages_preserve_candidate_progress(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	for i in 0..5 {
		let id = format!("page-{i}");
		test_root(async |outside| {
			f.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("a").unwrap(),
					tool(&id),
				)
				.await
		})
		.await
		.unwrap();
		approve(&f, "a", &reference(&id)).await;
	}
	let mut authority = bundle("a", "user");
	authority["policies"].as_array_mut().unwrap().push(json!({"id":"hide-sources","effect":"deny","subjects":{"any":true},"actions":["registry.export"],"resources":{"kinds":["tool"],"ids":[format!("{}/tools/page-0@1.0.0",f.config.deployment),format!("{}/tools/page-2@1.0.0",f.config.deployment)]}}));
	policy(&f, "a", 1, authority).await;
	let response = app
		.clone()
		.native_oneshot(
			http::Request::get("/api/marketplace/sources?limit=2")
				.header("authorization", format!("Bearer {a}"))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(response.status, 200);
	let offset = response
		.headers
		.get("x-aidash-next-offset")
		.expect("remaining candidates have a cursor")
		.to_str()
		.unwrap()
		.to_owned();
	let bytes = finite_body(response).await;
	let first: Value = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(first.as_array().unwrap().len(), 2);
	assert_eq!(first[0]["id"], "page-1");
	assert_eq!(first[1]["id"], "page-3");
	let second = request(
		&app,
		&a,
		"GET",
		&format!("/api/marketplace/sources?limit=2&offset={offset}"),
		Value::Null,
	)
	.await;
	assert_eq!(second.0, 200, "{second:?}");
	assert_eq!(second.1.as_array().unwrap().len(), 1);
	assert_eq!(second.1[0]["id"], "page-4");
	let package = publish(&app, &a, "page-4").await;
	let installed = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(installed.0, 200, "{installed:?}");
	let id = installed.1["installation"]["id"].as_str().unwrap();
	let staged=request(&app,&a,"POST",&format!("/api/marketplace/installations/{id}"),json!({"expected_revision":1,"config":{"transport":{"transport":"http","endpoint":"https://tools.example/new","replay":"read_only"}},"idempotency_key":Uuid::new_v4()})).await;
	assert_eq!(staged.0, 200, "{staged:?}");
	let first = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"GET",
		"/api/marketplace/administration?tenant=a&limit=1",
		Value::Null,
	)
	.await;
	assert_eq!(first.0, 200, "{first:?}");
	assert_eq!(first.1.as_array().unwrap().len(), 1);
	assert_eq!(first.1[0]["revision"], 1);
	let second = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"GET",
		"/api/marketplace/administration?tenant=a&limit=1&offset=1",
		Value::Null,
	)
	.await;
	assert_eq!(second.0, 200, "{second:?}");
	assert_eq!(second.1.as_array().unwrap().len(), 1);
	assert_eq!(second.1[0]["revision"], 2);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn approval_sets_activate_only_the_exact_reviewed_tenant_revision(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("approval-set-tool"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("approval-set-tool")).await;
	let package = publish(&app, &a, "approval-set-tool").await;
	let (status, pending) = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(status, 200, "{pending}");
	assert_eq!(pending["approved"], false);
	let id = pending["installation"]["id"].as_str().unwrap();
	let detail = format!("/api/marketplace/installations/{id}");
	let path = "/api/marketplace/approval-sets";
	let reviewed = json!({
		"tenant": "a",
		"node": aidash_domain::nodes::NodeName::derived("a"),
		"installations": [{
			"installation": id,
			"revision": pending["revision"],
			"digest": pending["digest"],
			"expected_activation_revision": 0
		}],
		"approvals": [{
			"reference": {"id":pending["entry"]["id"],"version":pending["entry"]["version"]},
			"expected_catalog_revision": 0
		}]
	});
	let foreign = request(&app, &b, "POST", path, reviewed.clone()).await;
	assert_eq!(foreign.0, 403, "{foreign:?}");
	let mut stale = reviewed.clone();
	stale["installations"][0]["digest"] = json!("stale-review-digest");
	let rejected = request(&app, &a, "POST", path, stale).await;
	assert_eq!(rejected.0, 409, "{rejected:?}");
	let unchanged = request(&app, &a, "GET", &detail, Value::Null).await;
	assert_eq!(unchanged.0, 200, "{unchanged:?}");
	assert_eq!(unchanged.1["approved"], false);
	assert_eq!(unchanged.1["installation"], pending["installation"]);

	let active = request(&app, &a, "POST", path, reviewed.clone()).await;
	assert_eq!(active.0, 200, "{active:?}");
	assert_eq!(active.1.as_array().unwrap().len(), 1);
	assert_eq!(active.1[0]["id"], id);
	assert_eq!(active.1[0]["active_revision"], pending["revision"]);
	assert_eq!(active.1[0]["activation_revision"], 1);
	let replayed = request(&app, &a, "POST", path, reviewed).await;
	assert_eq!(replayed.0, 409, "{replayed:?}");
	let committed = request(&app, &a, "GET", &detail, Value::Null).await;
	assert_eq!(committed.0, 200, "{committed:?}");
	assert_eq!(committed.1["approved"], true);
	assert_eq!(committed.1["installation"], active.1[0]);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn owner_can_reload_and_restore_a_withdrawn_audience(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				tool("recover-audience"),
			)
			.await
	})
	.await
	.unwrap();
	approve(&f, "a", &reference("recover-audience")).await;
	let package = publish(&app, &a, "recover-audience").await;
	let path = format!(
		"/api/marketplace/packages/{}",
		package["key"].as_str().unwrap()
	);
	let withdrawn = request(
		&app,
		&a,
		"PUT",
		&format!("{path}/audience"),
		json!({"expected_revision":1,"tenants":[]}),
	)
	.await;
	assert_eq!(withdrawn.0, 200, "{withdrawn:?}");
	assert_eq!(withdrawn.1["tenants"], json!(["a"]));
	let reload = request(&app, &a, "GET", &path, Value::Null).await;
	assert_eq!(reload.0, 200, "{reload:?}");
	assert_eq!(reload.1["audience"]["revision"], 2);
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 403);
	let restored = request(
		&app,
		&a,
		"PUT",
		&format!("{path}/audience"),
		json!({"expected_revision":reload.1["audience"]["revision"],"tenants":["b"]}),
	)
	.await;
	assert_eq!(restored.0, 200, "{restored:?}");
	assert_eq!(restored.1["tenants"], json!(["a", "b"]));
	assert_eq!(request(&app, &b, "GET", &path, Value::Null).await.0, 200);
	common::cleanup(f, &url, &schema).await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::db::migrations::MigrationSource;

use reinhardt::query::SimpleExpr;

#[rstest::fixture]
fn browser_oidc_runtime(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut r = runtime.await;
		r.federation.config.oidc = Some(aidash_server::config::OidcConfig {
			issuer: "https://accounts.google.com".into(),
			client_id: "fixture".into(),
			client_secret: "fixture".into(),
			public_origin: "https://127.0.0.1:8080".into(),
			session_absolute_seconds: 3600,
			session_idle_seconds: 1800,
		});
		r
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn browser_oidc_application(
	#[from(browser_oidc_runtime)] runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),std::sync::Arc::new(|r|r),runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	drop(runtime);
	application
}

/// Drain the finite response only at the original Act boundary. A native JSON
/// producer can keep its bytes in a stream while the eager body field is empty.
async fn finite_body(mut response: reinhardt::Response) -> bytes::Bytes {
	use futures_util::StreamExt;
	if let Some(mut stream) = response.take_stream_body() {
		let mut body = bytes::BytesMut::new();
		while let Some(chunk) = stream.next().await {
			body.extend_from_slice(&chunk.unwrap());
		}
		body.freeze()
	} else {
		response.body
	}
}

// ------------------------------------------------------------- Playbooks

fn model_entry() -> Entry {
	serde_json::from_value(json!({"id":"writer-model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Model"},"config":{"provider":"openai_compatible","model_id":"fixture/model","endpoint":"http://localhost:9","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap()
}

fn writer_agent() -> Entry {
	serde_json::from_value(json!({"id":"writer","version":"1.0.0","kind":"agent","name":{"en":"Writer"},"description":{"en":"Writes a Skill."},"config":{"model":reference("writer-model"),"instructions":"Write one Skill.","bindings":[],"remove_default":[]}})).unwrap()
}

fn one_seat_playbook() -> Entry {
	serde_json::from_value(
		json!({"id":"books-to-skills","version":"1.0.0","kind":"playbook",
		"name":{"en":"Books to Skills"},"description":{"en":"One Skill per book."},
		"config":{"description":"Turn a book into a Skill.","tasks":[{
			"id":"write","deliverable":"One Skill.","completion_criteria":"The Skill passes the check.",
			"topology":{
				"participants":[{"id":"writer","kind":"agent","ref":"writer@1.0.0","why":"Writes the Skill."}],
				"threads":[],
				"entry_points":["writer"],"exit_points":["writer"],
				"why_entry_exit":"The writer returns the Skill."
			}}]}}),
	)
	.unwrap()
}

async fn publish_named(app: &Router, token: &str, id: &str, package_id: &str) -> Value {
	let mut input = json!({"source":reference(id), "package_id":package_id,
		"author":"display only", "idempotency_key":Uuid::new_v4()});
	let preview = request(
		app,
		token,
		"POST",
		"/api/marketplace/publication-access",
		input.clone(),
	)
	.await;
	assert_eq!(preview.0, 200, "{preview:?}");
	if let Some(digest) = preview.1.get("document_digest") {
		input["document_digest"] = digest.clone();
	}
	let result = request(app, token, "POST", "/api/marketplace/packages", input).await;
	assert_eq!(result.0, 200, "{result:?}");
	result.1
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn a_playbook_publication_refusal_carries_the_seat_violation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = fixture.runtime.parts();
	let a = token(&f, "a", "user").await;
	let mut entry = one_seat_playbook();
	let topology = &mut entry.config["tasks"][0]["topology"];
	topology["participants"][0]["ref"] = json!("aidash.writer-translator@1.0.0");
	topology["participants"].as_array_mut().unwrap().push(
		json!({"id":"reviewer","kind":"person","ref":"requester","why":"Reviews the Skill."}),
	);

	topology["threads"] = json!([{"id":"review","participants":["reviewer","writer"],"writers":["reviewer","writer"],"ask":[],"pass":[],"why":"Review the Skill."}]);
	let tenant = aidash_domain::tenancy::TenantName::new("a").unwrap();
	test_root(async |outside| f.registry.register(outside, &tenant, entry).await)
		.await
		.unwrap();
	approve(&f, "a", &reference("books-to-skills")).await;
	let (status, refused) = request(
		&fixture.application,
		&a,
		"POST",
		"/api/marketplace/publication-access",
		json!({"source":reference("books-to-skills"),"package_id":"books",
			"author":"test","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{refused}");
	assert!(
		refused["violations"]
			.as_array()
			.unwrap()
			.iter()
			.any(|violation| {
				violation["path"] == "/tasks/write/topology/participants/reviewer/ref"
					&& violation["code"] == "person_or_node_seat_filled"
					&& violation["rule"].is_string()
					&& violation["message"].is_string()
			}),
		"{refused}"
	);
	common::cleanup(f, &url, &schema).await;
}

/// A Playbook install resolves its seat's Agent Listing to the installing
/// Tenant's copy, including its Tool and nested Agent in one Approval Review.
#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn a_playbook_install_reads_its_seat_as_the_installed_agent_copy(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	let mut playbook = one_seat_playbook();
	playbook.config["tasks"][0]["topology"]["participants"][0]["ref"] = json!("writer");
	playbook.config["tasks"][0]["required_byproducts"] = json!(["audit/result.txt"]);
	let mut nested = writer_agent();
	nested.id = "nested".into();
	let mut bridge = tool("bridge");
	bridge.config = json!({
		"registry_deployment":f.config.deployment,"provider":"integration.agent@1",
		"operation":"invoke","default_alias":"delegate","tier":"integration",
		"transport":{"transport":"agent","node_id":f.config.deployment,"agent":reference("nested")}
	});
	let mut root = writer_agent();
	root.config["bindings"] = json!([{"kind":"tool","target":{
		"registry_deployment":f.config.deployment,"id":"bridge","version":"1.0.0"},"narrow":{}}]);
	for entry in [model_entry(), nested, bridge, root, playbook] {
		test_root(async |outside| {
			f.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("a").unwrap(),
					entry,
				)
				.await
		})
		.await
		.unwrap();
	}
	for id in [
		"writer-model",
		"nested",
		"bridge",
		"writer",
		"books-to-skills",
	] {
		approve(&f, "a", &reference(id)).await;
	}
	let b = token(&f, "b", "user").await;
	let tenant = aidash_domain::tenancy::TenantName::new("b").unwrap();
	test_root(async |outside| f.registry.register(outside, &tenant, model_entry()).await)
		.await
		.unwrap();
	approve(&f, "b", &reference("writer-model")).await;
	let nested = publish_named(&app, &a, "nested", "nested-package").await;
	let bridge = publish_named(&app, &a, "bridge", "bridge-package").await;
	let writer = publish_named(&app, &a, "writer", "writer-package").await;
	let books = publish_named(&app, &a, "books-to-skills", "books-package").await;
	for package in [&nested, &bridge, &writer, &books] {
		let key = package["key"].as_str().unwrap();
		let shared = request(
			&app,
			&a,
			"PUT",
			&format!("/api/marketplace/packages/{key}/audience"),
			json!({"expected_revision":1,"tenants":["a","b"]}),
		)
		.await;
		assert_eq!(shared.0, 200, "{shared:?}");
	}
	let mut invalid = install_input(&books);
	invalid["bindings"] = json!([{"source":reference("nested"),"target":reference("writer")}]);
	assert_eq!(install(&app, &b, &books, &invalid).await.0, 403);
	let input = install_input(&books);
	let (status, installed) = install(&app, &b, &books, &input).await;
	assert_eq!(status, 200, "{installed}");
	let retry = install(&app, &b, &books, &input).await;
	assert_eq!(retry.0, 200, "{retry:?}");
	assert_eq!(retry.1["entry"], installed["entry"]);
	let entry: Entry = serde_json::from_value(installed["entry"].clone()).unwrap();
	assert_eq!(
		entry.config["tasks"][0]["required_byproducts"],
		json!(["audit/result.txt"])
	);
	let seat = entry.config["tasks"][0]["topology"]["participants"][0]["ref"]
		.as_str()
		.unwrap();
	assert!(
		seat.starts_with("mkt-") && seat.ends_with("@1.0.0"),
		"{seat}"
	);
	let node = aidash_domain::nodes::NodeName::derived("b");
	let path = format!(
		"/api/authorization/b/catalog/review?node={node}&entry=playbook/{}@{}",
		entry.id, entry.version
	);
	let (status, review) = request(&app, &b, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{review}");
	let items = review["items"].as_array().unwrap();
	assert!(items.iter().any(|i| i["kind"] == "agent"
		&& format!(
			"{}@{}",
			i["reference"]["id"].as_str().unwrap(),
			i["reference"]["version"].as_str().unwrap()
		) == seat));
	assert!(
		items
			.iter()
			.any(|i| i["kind"] == "playbook" && i["playbook"] == entry.config)
	);
	let activations = items
		.iter()
		.filter_map(|item| {
			let i = &item["installation"];
			i.is_object().then(|| {
				json!({
				"installation":i["installation"],
				"revision":i["revision"],
				"digest":i["digest"],
				"expected_activation_revision":i["expected_activation_revision"]
				})
			})
		})
		.collect::<Vec<_>>();
	assert_eq!(activations.len(), 4, "{review}");
	let active = request(
		&app,
		&b,
		"POST",
		"/api/authorization/b/catalog/review",
		json!({
		"node":node,
		"root":review["root"],
		"closure_digest":review["closure_digest"],
		"installations":activations
		}),
	)
	.await;
	assert_eq!(active.0, 200, "{active:?}");
	assert_eq!(active.1["installations"].as_array().unwrap().len(), 4);
	common::cleanup(f, &url, &schema).await;
}

/// A Deployment Administrator recalls one exact Playbook version for every
/// Tenant: the package read shows it, a new install is refused, and a Tenant
/// Administrator cannot recall (contract section 8).
#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn a_recalled_playbook_version_is_shown_and_its_install_is_refused(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	trace_errors();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				model_entry(),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				writer_agent(),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("a").unwrap(),
				one_seat_playbook(),
			)
			.await
	})
	.await
	.unwrap();
	for id in ["writer-model", "writer", "books-to-skills"] {
		approve(&f, "a", &reference(id)).await;
	}
	// A seat's recommended Agent is a dependency only when it is a Listing.
	let _writer_package = publish_named(&app, &a, "writer", "writer-package").await;
	let package = publish_named(&app, &a, "books-to-skills", "books-package").await;
	let key = package["key"].as_str().unwrap();
	let path = format!("/api/marketplace/packages/{key}/recall");
	// A Tenant Administrator is not a Deployment Administrator.
	let denied = request(&app, &a, "POST", &path, json!({"reason": "Changed."})).await;
	assert_eq!(denied.0, 403, "{denied:?}");
	// The Deployment Administrator recalls it.
	let admin = &application_fixture.deployment_administrator;
	let recalled = admin
		.post(
			&path,
			&json!({"reason": "The Skill format changed."}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(recalled.status_code(), 200, "{}", recalled.text());
	let recall: Value = recalled.json_value().unwrap();
	assert_eq!(recall["reason"], "The Skill format changed.");
	// Recalling twice changes nothing and returns the first Recall.
	let again = admin
		.post(&path, &json!({"reason": "A second reason."}), "json")
		.await
		.unwrap();
	assert_eq!(again.status_code(), 200);
	let again: Value = again.json_value().unwrap();
	assert_eq!(again["reason"], "The Skill format changed.");
	// The package read shows the Recall.
	let detail = request(
		&app,
		&a,
		"GET",
		&format!("/api/marketplace/packages/{key}"),
		Value::Null,
	)
	.await;
	assert_eq!(detail.0, 200, "{detail:?}");
	assert_eq!(detail.1["recall"]["reason"], "The Skill format changed.");
	// A new install of that version is refused.
	let refused = install(&app, &a, &package, &install_input(&package)).await;
	assert_eq!(refused.0, 400, "{refused:?}");
	assert!(
		refused.1.to_string().contains("PLAYBOOK_RECALLED"),
		"{refused:?}"
	);
	common::cleanup(f, &url, &schema).await;
}

/// A Recall reaches a Tenant's Playbook only through that Tenant's own
/// publication or installation: another Tenant's local entry with the same id
/// and version is not the recalled one (contract section 8).
#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn a_recall_does_not_reach_another_tenants_playbook_with_the_same_reference(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
) {
	use aidash_application::ports::marketplace::PlaybookRecallScope;
	let _fixture = FIXTURE_LOCK.lock().await;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let a = token(&f, "a", "user").await;
	let b = token(&f, "b", "user").await;
	trace_errors();
	for tenant in ["a", "b"] {
		let name = aidash_domain::tenancy::TenantName::new(tenant).unwrap();
		test_root(async |outside| f.registry.register(outside, &name, model_entry()).await)
			.await
			.unwrap();
		test_root(async |outside| f.registry.register(outside, &name, writer_agent()).await)
			.await
			.unwrap();
		test_root(async |outside| {
			f.registry
				.register(outside, &name, one_seat_playbook())
				.await
		})
		.await
		.unwrap();
		for id in ["writer-model", "writer", "books-to-skills"] {
			approve(&f, tenant, &reference(id)).await;
		}
	}
	// Only Tenant a publishes; Tenant b keeps its own unpublished copy.
	let _writer_package = publish_named(&app, &a, "writer", "writer-package").await;
	let package = publish_named(&app, &a, "books-to-skills", "books-package").await;
	let key = package["key"].as_str().unwrap();
	let recalled = application_fixture
		.deployment_administrator
		.post(
			&format!("/api/marketplace/packages/{key}/recall"),
			&json!({"reason": "Changed."}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(recalled.status_code(), 200, "{}", recalled.text());
	let source = reference("books-to-skills");
	for (tenant, expected) in [("a", true), ("b", false)] {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant).unwrap();
		let mut tx = f.store.pool.begin(&scope).await.unwrap();
		let mut recalls = aidash_server::apps::marketplace::services::recalls::RecallScope {
			tx: &mut tx,
			tenant: Some(tenant),
		};
		let found = recalls.recall_of(&source).await.unwrap();
		assert_eq!(found.is_some(), expected, "tenant {tenant}");
		tx.rollback().await.unwrap();
	}
	// Publishing the same slug and version in Tenant b still describes a
	// different Listing. Recall must follow the canonical version key.
	publish_named(&app, &b, "writer", "writer-package").await;
	let b_package = publish_named(&app, &b, "books-to-skills", "books-package").await;
	assert_ne!(package["key"], b_package["key"]);
	let detail = request(
		&app,
		&b,
		"GET",
		&format!(
			"/api/marketplace/packages/{}",
			b_package["key"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(detail.0, 200, "{detail:?}");
	assert!(detail.1["recall"].is_null(), "{detail:?}");
	common::cleanup(f, &url, &schema).await;
}
