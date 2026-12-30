#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;

static ACME: std::sync::LazyLock<aidash_application::tenancy::TenancyScope> =
	std::sync::LazyLock::new(|| aidash_application::tenancy::TenancyScope::tenant("acme").unwrap());

use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{domain::NewTask, registry::Entry};
use common::cleanup;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, SimpleExpr};
use serde_json::{Value, json};

fn model() -> Entry {
	serde_json::from_value(json!({
		"id":"test-model", "version":"1.0.0", "kind":"model",
		"name":{"en":"Test model"}, "description":{"en":"Fixture"},
		"config":{"provider":"openai_compatible", "model_id":"vendor/model",
			"endpoint":"http://localhost:9999/v1",
			"context_window":4096, "provider_max_output_tokens":1024, "modalities":["text"], "cost":{}}
	}))
	.unwrap()
}

async fn seed_executor(f: &aidash_server::federation::Federation) {
	common::tenant_scope(&f.store, "acme").await;
	let mut definition = model();
	definition.config["context_window"] = json!(128000);
	crate::common::register_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		definition,
	)
	.await;
	crate::common::register_entry(&f.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), serde_json::from_value(json!({
		"id":"executor","version":"1.0.0","kind":"agent",
		"name":{"en":"Executor"},"description":{"en":"Run codec fixture"},
		"config":{"model":{"id":"test-model","version":"1.0.0"},"instructions":"Test persisted state","bindings":[],"remove_default":[]}
	})).unwrap()).await;
}

#[rstest::fixture]
fn executor_runtime(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> impl std::future::Future<Output = common::RuntimeFixture> {
	Box::pin(async move {
		let runtime = runtime.await;
		seed_executor(&runtime.federation).await;
		runtime
	})
}

async fn insert_entry(pool: &sqlx::PgPool, entry: &Value) -> Result<(), sqlx::Error> {
	common::tenant_root_in(pool, "acme").await;
	{
		let query_bind_1 = entry["id"].as_str().unwrap();
		let query_bind_2 = entry["version"].as_str().unwrap();
		let query_bind_3 = entry["kind"].as_str().unwrap();
		let query_bind_4 = entry;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("registry"))
				.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value("acme"))
						.expr(Expr::value(query_bind_1.to_owned()))
						.expr(Expr::value(query_bind_2.to_owned()))
						.expr(Expr::value(query_bind_3.to_owned()))
						.expr(Expr::value(query_bind_4.to_owned()))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(pool)
		.await
	}
	.map(|_| ())
}

fn check_rejected(result: Result<(), sqlx::Error>, name: &str) {
	let error = result.unwrap_err();
	let database = error
		.as_database_error()
		.expect("database constraint error");
	assert_eq!(database.code().as_deref(), Some("23514"), "{error}");
	assert_eq!(database.constraint(), Some(name), "{error}");
}

fn check_foreign_key_rejected(result: Result<(), sqlx::Error>, name: &str) {
	let error = result.unwrap_err();
	let database = error
		.as_database_error()
		.expect("database foreign-key error");
	assert_eq!(database.code().as_deref(), Some("23503"), "{error}");
	assert_eq!(database.constraint(), Some(name), "{error}");
}

async fn update(
	pool: &sqlx::PgPool,
	table: &str,
	column: &str,
	value: impl Into<SimpleExpr>,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		&Query::update()
			.table(Alias::new(table))
			.value_expr(Alias::new(column), value)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.map(|_| ())
}

async fn update_registry_config(
	pool: &sqlx::PgPool,
	id: &str,
	version: &str,
	config: Value,
) -> Result<(), sqlx::Error> {
	let select = Query::select()
		.column(Alias::new("metadata"))
		.from(Alias::new("registry"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::cust("$1")))
		.and_where(Expr::col(Alias::new("version")).eq(Expr::cust("$2")))
		.to_string(PostgresQueryBuilder);
	let (mut metadata,): (Value,) = sqlx::query_as(&select)
		.bind(id)
		.bind(version)
		.fetch_one(pool)
		.await?;
	metadata["config"] = config;
	let update = Query::update()
		.table(Alias::new("registry"))
		.value_expr(Alias::new("metadata"), Expr::cust("$1"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::cust("$2")))
		.and_where(Expr::col(Alias::new("version")).eq(Expr::cust("$3")))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&update)
		.bind(metadata)
		.bind(id)
		.bind(version)
		.execute(pool)
		.await
		.map(|_| ())
}

fn assert_app_constraint(error: aidash_server::Error, code: &str, name: &str) {
	assert!(error.has_database_code(code), "{error:?}");
	let constraint = match &error {
		aidash_server::Error::Database(error) => {
			error.as_database_error().and_then(|db| db.constraint())
		}
		aidash_server::Error::Framework(error) => {
			error.database_error().and_then(|db| db.constraint())
		}
		other => panic!("expected database error, got {other:?}"),
	};
	assert_eq!(constraint, Some(name), "{error:?}");
}

fn check_app_rejected(result: aidash_server::Result<()>, name: &str) {
	assert_app_constraint(result.unwrap_err(), "23514", name);
}

fn check_app_foreign_key_rejected(result: aidash_server::Result<()>, name: &str) {
	assert_app_constraint(result.unwrap_err(), "23503", name);
}

async fn update_run_state(
	pool: &aidash_server::database::native::Pool,
	run_id: uuid::Uuid,
	phase: &str,
	pending: Value,
) -> aidash_server::Result<()> {
	let mut tx = pool.begin(&ACME).await?;
	let result = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), phase.to_owned())
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id)));
		},
	)
	.await;
	match result {
		Ok(_) => tx.commit().await,
		Err(error) => {
			let _ = tx.rollback().await;
			Err(error)
		}
	}
}

/// #1242: `wire_api` (ADR 0103), `reasoning_passback` (#942) and
/// `provider_max_output_tokens` are ModelConfig fields, so PostgreSQL must
/// admit them with values the domain accepts and refuse any other value.
/// ADR 0245 (registry 0129): a Keyless endpoint may leave the provider output
/// maximum unknown, while a catalog-backed provider must still store it.
#[rstest::rstest]
#[tokio::test]
async fn registry_admits_model_wire_api_reasoning_passback_and_provider_output_limit(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	// Arrange
	let (f, _url, _schema) = fixture.parts();
	let pool = f.store.pool.fixture_driver();
	let good = serde_json::to_value(model()).unwrap();
	let accepted = [
		("wire_api", json!("responses")),
		("wire_api", json!("chat")),
		("reasoning_passback", json!(false)),
		("reasoning_passback", json!(true)),
		("provider_max_output_tokens", json!(1)),
		("provider_max_output_tokens", json!(4_294_967_295_u64)),
		// The fixture is a Keyless (`openai_compatible`) model.
		("provider_max_output_tokens", Value::Null),
		("model_family", json!("qwen")),
		("model_family", Value::Null),
	];
	let refused = [
		("wire_api", json!("completions"), "registry_model_wire_api"),
		("wire_api", json!(true), "registry_model_wire_api"),
		("model_family", json!("Anthropic"), "registry_model_family"),
		("model_family", json!(""), "registry_model_family"),
		("model_family", json!(123), "registry_model_family"),
		(
			"reasoning_passback",
			json!("false"),
			"registry_model_reasoning_passback",
		),
		(
			"reasoning_passback",
			json!(0),
			"registry_model_reasoning_passback",
		),
		(
			"provider_max_output_tokens",
			json!(0),
			"registry_model_provider_max_output_tokens",
		),
		(
			"provider_max_output_tokens",
			json!(-1),
			"registry_model_provider_max_output_tokens",
		),
		(
			"provider_max_output_tokens",
			json!(4096.5),
			"registry_model_provider_max_output_tokens",
		),
		(
			"provider_max_output_tokens",
			json!(4_294_967_296_u64),
			"registry_model_provider_max_output_tokens",
		),
		(
			"provider_max_output_tokens",
			json!("4096"),
			"registry_model_provider_max_output_tokens",
		),
	];

	// Act / Assert: each admitted value is stored under its own version.
	for (index, (field, value)) in accepted.into_iter().enumerate() {
		let mut entry = good.clone();
		entry["version"] = json!(format!("1.1.{index}"));
		entry["config"][field] = value.clone();
		insert_entry(pool, &entry)
			.await
			.unwrap_or_else(|error| panic!("{field} = {value} must be admitted: {error}"));
	}
	for (index, (field, value, constraint)) in refused.into_iter().enumerate() {
		let mut entry = good.clone();
		entry["version"] = json!(format!("1.2.{index}"));
		entry["config"][field] = value;
		check_rejected(insert_entry(pool, &entry).await, constraint);
	}
	// A catalog-backed provider cannot leave the fetched output maximum unknown.
	let mut catalog = good.clone();
	catalog["version"] = json!("1.4.0");
	catalog["config"]["provider"] = json!("openrouter");
	catalog["config"]["provider_max_output_tokens"] = Value::Null;
	check_rejected(
		insert_entry(pool, &catalog).await,
		"registry_model_output_spec",
	);
	let mut catalog_family = good.clone();
	catalog_family["version"] = json!("1.4.1");
	catalog_family["config"]["provider"] = json!("openrouter");
	catalog_family["config"]["model_family"] = json!("anthropic");
	check_rejected(
		insert_entry(pool, &catalog_family).await,
		"registry_model_family",
	);
	// All three together, as an OpenRouter Responses model declares them.
	let mut combined = good.clone();
	combined["version"] = json!("1.3.0");
	combined["config"]["wire_api"] = json!("responses");
	combined["config"]["reasoning_passback"] = json!(false);
	combined["config"]["provider_max_output_tokens"] = json!(128_000);
	insert_entry(pool, &combined).await.unwrap();
}

/// #1242: reversing registry 0096 as the migration owner, whom row-level
/// security binds, must see every Tenant's models. A stored `wire_api` refuses
/// the rollback with SQLSTATE 55000 and its hint, not a raw CheckViolation.
#[rstest::rstest]
#[tokio::test]
async fn reversing_model_config_keys_refuses_stored_wire_api_as_the_owner(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	// Arrange: a Tenant's model declares wire_api.
	let (f, _url, _schema) = fixture.parts();
	let pool = f.store.pool.fixture_driver();
	let mut entry = serde_json::to_value(model()).unwrap();
	entry["config"]["wire_api"] = json!("responses");
	insert_entry(pool, &entry).await.unwrap();
	let owner = sqlx::PgPool::connect(fixture.owner_url()).await.unwrap();
	let mut tx = owner.begin().await.unwrap();

	// Act: the reverse SQL runs in one transaction, as the atomic migration does.
	let error = sqlx::raw_sql(include_str!(
		"../../../../migrations/registry/sql/backward/0096_model_config_keys.sql"
	))
	.execute(&mut *tx)
	.await
	.unwrap_err();
	tx.rollback().await.unwrap();
	owner.close().await;

	// Assert: the guard counted the row and refused before any DDL ran.
	let error = error.as_database_error().expect("a database error");
	assert_eq!(error.code().as_deref(), Some("55000"), "{error}");
	assert!(
		error
			.message()
			.starts_with("registry 0096_model_config_keys cannot be reversed: 1 Definitions"),
		"{error}"
	);
}

/// ADR 0245: reversing registry 0129 as the migration owner must see every
/// Tenant's models. A stored Keyless model without the provider output maximum
/// refuses the rollback with SQLSTATE 55000 before the old constraint returns.
#[rstest::rstest]
#[tokio::test]
async fn reversing_keyless_output_refuses_models_without_the_maximum_as_the_owner(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	// Arrange: a Tenant's Keyless model leaves the maximum unknown.
	let (f, _url, _schema) = fixture.parts();
	let pool = f.store.pool.fixture_driver();
	let mut entry = serde_json::to_value(model()).unwrap();
	entry["config"]["provider_max_output_tokens"] = Value::Null;
	insert_entry(pool, &entry).await.unwrap();
	let owner = sqlx::PgPool::connect(fixture.owner_url()).await.unwrap();
	let mut tx = owner.begin().await.unwrap();

	// Act: the reverse SQL runs in one transaction, as the atomic migration does.
	let error = sqlx::raw_sql(include_str!(
		"../../../../migrations/registry/sql/backward/0129_keyless_output.sql"
	))
	.execute(&mut *tx)
	.await
	.unwrap_err();
	tx.rollback().await.unwrap();
	owner.close().await;

	// Assert: the guard counted the row and refused before any DDL ran.
	let error = error.as_database_error().expect("a database error");
	assert_eq!(error.code().as_deref(), Some("55000"), "{error}");
	assert!(
		error
			.message()
			.starts_with("registry 0129_keyless_output cannot be reversed: 1 Definitions"),
		"{error}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn registry_admits_model_compaction_threshold(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, _url, _schema) = fixture.parts();
	let pool = f.store.pool.fixture_driver();
	let mut good = serde_json::to_value(model()).unwrap();
	good["config"]["context_window"] = json!(272_000);

	for (index, value) in [Value::Null, json!("maximum"), json!(1), json!(272_000)]
		.into_iter()
		.enumerate()
	{
		let mut entry = good.clone();
		entry["version"] = json!(format!("2.1.{index}"));
		entry["config"]["compaction_threshold"] = value.clone();
		insert_entry(pool, &entry).await.unwrap_or_else(|error| {
			panic!("compaction_threshold = {value} must be admitted: {error}")
		});
	}

	for (index, value) in [
		json!(0),
		json!(-1),
		json!(272_000.5),
		json!("automatic"),
		json!("272000"),
		json!(true),
		json!(272_001),
	]
	.into_iter()
	.enumerate()
	{
		let mut entry = good.clone();
		entry["version"] = json!(format!("2.2.{index}"));
		entry["config"]["compaction_threshold"] = value;
		check_rejected(
			insert_entry(pool, &entry).await,
			"registry_model_compaction_threshold",
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn reversing_model_compaction_threshold_refuses_stored_rows_as_the_owner(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, _url, _schema) = fixture.parts();
	let pool = f.store.pool.fixture_driver();
	let mut entry = serde_json::to_value(model()).unwrap();
	entry["config"]["compaction_threshold"] = json!("maximum");
	insert_entry(pool, &entry).await.unwrap();
	let owner = sqlx::PgPool::connect(fixture.owner_url()).await.unwrap();
	let mut tx = owner.begin().await.unwrap();

	let error = sqlx::raw_sql(include_str!(
		"../../../../migrations/registry/sql/backward/0109_model_compaction_threshold.sql"
	))
	.execute(&mut *tx)
	.await
	.unwrap_err();
	tx.rollback().await.unwrap();
	owner.close().await;

	let error = error.as_database_error().expect("a database error");
	assert_eq!(error.code().as_deref(), Some("55000"), "{error}");
	assert!(
		error.message().starts_with(
			"registry 0109_model_compaction_threshold cannot be reversed: 1 Definitions"
		),
		"{error}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn registry_constraints_reject_invalid_models_without_application_validation(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	let good = serde_json::to_value(model()).unwrap();
	for (field, invalid) in [
		("provider", json!("unsupported")),
		("model_id", json!("   ")),
		("endpoint", Value::Null),
		("context_window", json!(0)),
		("context_window", json!(2048.5)),
		("context_window", json!("4096")),
		("modalities", json!(["audio"])),
		("reasoning_effort", json!("extreme")),
	] {
		let mut entry = good.clone();
		entry["config"][field] = invalid;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_model_config",
		);
	}
	for endpoint in [
		"ftp://localhost/v1",
		"http:///missing-host",
		"http://user:pass@localhost/v1",
		"https://localhost/v1?token=x",
		"https://localhost/v1#fragment",
	] {
		let mut entry = good.clone();
		entry["config"]["endpoint"] = json!(endpoint);
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_model_config",
		);
	}
	let mut missing = good.clone();
	missing["config"]
		.as_object_mut()
		.unwrap()
		.remove("model_id");
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &missing).await,
		"registry_model_config",
	);
	// ADR 0006: model configurations never name an environment key.
	let mut keyed = good.clone();
	keyed["config"]["credential_env"] = json!("AIDASH_SECRET_OPENROUTER");
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &keyed).await,
		"registry_model_provider_keys",
	);
	// ADR 0007: a `chatgpt` model is served only by a Plan Connection at
	// OpenAI's endpoint, and no other model names one.
	let mut plan = good.clone();
	plan["id"] = json!("plan-model");
	plan["config"]["provider"] = json!("chatgpt");
	plan["config"]["endpoint"] = json!("https://api.openai.com/v1");
	plan["config"]["plan_connection"] = json!("chatgpt");
	for (field, invalid) in [
		("plan_connection", Value::Null),
		("plan_connection", json!("openrouter")),
		("endpoint", json!("https://openrouter.ai/api/v1")),
		("provider_credential", json!("openrouter")),
	] {
		let mut entry = plan.clone();
		entry["config"][field] = invalid;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_plan_connection_config",
		);
	}
	let mut borrowed = good.clone();
	borrowed["config"]["plan_connection"] = json!("chatgpt");
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &borrowed).await,
		"registry_plan_connection_config",
	);
	insert_entry(f.store.pool.fixture_driver(), &plan)
		.await
		.unwrap();
	let mut malformed = good.clone();
	malformed["name"] = json!([]);
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &malformed).await,
		"registry_metadata_shape",
	);
	for version in ["latest", "01.0.0", "1.0.0-01"] {
		let mut entry = good.clone();
		entry["version"] = json!(version);
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_semver",
		);
	}
	insert_entry(f.store.pool.fixture_driver(), &good)
		.await
		.unwrap();
	let mut bounded = good.clone();
	bounded["id"] = json!("bounded-output-model");
	bounded["config"]["provider_max_output_tokens"] = json!(4096);
	insert_entry(f.store.pool.fixture_driver(), &bounded)
		.await
		.unwrap();
	// An alias and a distinct version are intentionally valid; names/config are not unique keys.
	let mut alias = good.clone();
	alias["id"] = json!("alias");
	insert_entry(f.store.pool.fixture_driver(), &alias)
		.await
		.unwrap();
	alias["version"] = json!("1.1.0-rc.1+build.01");
	insert_entry(f.store.pool.fixture_driver(), &alias)
		.await
		.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"registry",
			"id",
			Expr::value("mismatch"),
		)
		.await,
		"registry_identity",
	);
	let mut whitespace = model();
	whitespace.config["model_id"] = json!("   ");
	assert!(matches!(
		aidash_server::registry::validate(&whitespace),
		Err(aidash_server::Error::Invalid(_))
	));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn thread_task_and_run_constraints_preserve_local_and_remote_boundaries(
	#[future(awt)]
	#[from(executor_runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let other = f
		.store
		.create_thread(&ACME, "alice", "Other")
		.await
		.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let task = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let foreign = f
		.store
		.create_task(&ACME, other.id, &input, "human", None)
		.await
		.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"threads",
			"revision",
			Expr::value(-1),
		)
		.await,
		"threads_content",
	);
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"tasks",
			"title",
			Expr::value(" "),
		)
		.await,
		"tasks_content",
	);
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"tasks",
			"parent_id",
			Expr::col(Alias::new("id")),
		)
		.await,
		"tasks_no_self_reference",
	);
	let set_task_revision = async |revision: i64| -> aidash_server::Result<()> {
		let mut tx = f.store.pool.begin(&ACME).await?;
		let result = aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("revision"), revision)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task.id)));
			},
		)
		.await;
		match result {
			Ok(_) => tx.commit().await,
			Err(error) => {
				let _ = tx.rollback().await;
				Err(error)
			}
		}
	};
	check_app_rejected(set_task_revision(i64::MAX).await, "tasks_content");
	set_task_revision(i64::MAX - 1).await.unwrap();
	check_app_rejected(set_task_revision(i64::MAX).await, "tasks_content");
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"tasks",
			"dependencies",
			Expr::cust("ARRAY[id]"),
		)
		.await,
		"tasks_no_self_reference",
	);
	let mut parent_tx = f.store.pool.begin(&ACME).await.unwrap();
	let result = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *parent_tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("parent_id"), foreign.id)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task.id)));
		},
	)
	.await
	.unwrap_err();
	parent_tx.rollback().await.unwrap();
	assert_app_constraint(result, "23503", "tasks_parent_thread");
	// Remote runs are allowed even if their thread/task only exist at their home node.
	let mut remote = task.clone();
	remote.id = uuid::Uuid::new_v4();
	remote.thread_id = uuid::Uuid::new_v4();
	let run = common::remote_run(&f.store, &remote, "aidash://remote", "executor", "1.0.0").await;
	let human_request = Query::insert()
		.into_table(Alias::new("human_requests"))
		.columns(
			[
				"id",
				"thread_id",
				"run_id",
				"kind",
				"prompt",
				"request_key",
				"tenant",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::cust("gen_random_uuid()"))
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("$2"))
				.expr(Expr::value("QUESTION"))
				.expr(Expr::value("Continue?"))
				.expr(Expr::value("question-key"))
				.expr(Expr::value("acme"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	let error = sqlx::query(&human_request)
		.bind(thread.id)
		.bind(run.id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap_err();
	assert_eq!(
		error.as_database_error().unwrap().constraint(),
		Some("human_requests_run_thread")
	);
	sqlx::query(&human_request)
		.bind(remote.thread_id)
		.bind(run.id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"task_executions",
			"step",
			Expr::value(-1),
		)
		.await,
		"task_executions_counters",
	);
	// The lease clock left the Run row in execution 0311, and with it
	// `task_executions_lease`; `run_leases_until_finite` covers the clock.
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn nonblank_constraints_match_rust_unicode_whitespace(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	insert_entry(
		f.store.pool.fixture_driver(),
		&serde_json::to_value(model()).unwrap(),
	)
	.await
	.unwrap();
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	f.store
		.create_task(
			&ACME,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Task".into(),
				description: "Work".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	// Derive the complete set independently from Rust, including NBSP and separators.
	let whitespace: Vec<_> = (0..=0x10ffff)
		.filter_map(char::from_u32)
		.filter(|c| c.is_whitespace())
		.collect();
	let mut blanks: Vec<_> = whitespace.iter().map(char::to_string).collect();
	blanks.push(whitespace.iter().collect());
	blanks.push(String::new());
	for blank in blanks {
		assert!(blank.trim().is_empty());
		for (kind, field, constraint) in [
			("model", "model_id", "registry_model_config"),
			("model", "endpoint", "registry_model_config"),
			("agent", "instructions", "registry_agent_config"),
			("skill", "instructions", "registry_skill_config"),
		] {
			let mut entry = serde_json::to_value(model()).unwrap();
			entry["kind"] = json!(kind);
			entry["config"][field] = json!(blank);
			check_rejected(
				insert_entry(f.store.pool.fixture_driver(), &entry).await,
				constraint,
			);
		}
		for (table, column, constraint) in [
			("threads", "title", "threads_content"),
			("tasks", "title", "tasks_content"),
			("tasks", "description", "tasks_content"),
		] {
			check_rejected(
				update(
					f.store.pool.fixture_driver(),
					table,
					column,
					Expr::value(blank.clone()),
				)
				.await,
				constraint,
			);
		}
	}
	// Whitespace surrounding real content and non-whitespace Unicode remain valid.
	for (index, content) in ["\t\u{a0}model\u{3000}\n", "\u{200b}"].iter().enumerate() {
		assert!(!content.trim().is_empty());
		for kind in ["model", "agent", "skill"] {
			let mut entry = serde_json::to_value(model()).unwrap();
			entry["id"] = json!(format!("{kind}-{index}"));
			entry["kind"] = json!(kind);
			if kind == "model" {
				entry["config"]["model_id"] = json!(content);
			} else {
				entry["config"] = if kind == "agent" {
					json!({"instructions":content, "model":{"id":"test-model", "version":"1.0.0"},"exposure":{"version":"deferred@1"},"bindings":[],"remove_default":[]})
				} else {
					json!({"instructions":content})
				};
			}
			insert_entry(f.store.pool.fixture_driver(), &entry)
				.await
				.unwrap();
		}
		for (table, column) in [
			("threads", "title"),
			("tasks", "title"),
			("tasks", "description"),
		] {
			update(
				f.store.pool.fixture_driver(),
				table,
				column,
				Expr::value(*content),
			)
			.await
			.unwrap();
		}
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn localized_metadata_requires_string_values_for_every_locale(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	for field in ["name", "description"] {
		for invalid in [
			json!(7),
			json!(true),
			Value::Null,
			json!([]),
			json!(["text"]),
			json!({"nested":"text"}),
		] {
			let mut entry = serde_json::to_value(model()).unwrap();
			entry[field] = json!({"en":"Valid", "ja":invalid});
			check_rejected(
				insert_entry(f.store.pool.fixture_driver(), &entry).await,
				"registry_metadata_shape",
			);
		}
	}
	let mut entry = model();
	entry.name.insert("ja".into(), "モデル".into());
	entry.description.insert("ja".into(), "説明".into());
	insert_entry(
		f.store.pool.fixture_driver(),
		&serde_json::to_value(&entry).unwrap(),
	)
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&entry.id,
				&entry.version
			)
			.await)
		.await
		.unwrap(),
		entry
	);
	cleanup(f, &url, &schema).await;
}

async fn insert_values(
	pool: &sqlx::PgPool,
	table: &str,
	values: &[(&str, SimpleExpr)],
) -> Result<(), sqlx::Error> {
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new(table))
			.columns(values.iter().map(|(name, _)| Alias::new(*name)))
			.from_subquery((values.iter().map(|(_, value)| value.clone())).fold(
				Query::select(),
				|mut select, value| {
					select.expr(value);
					select
				},
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.map(|_| ())
}

#[rstest::rstest]
#[tokio::test]
async fn registry_json_shapes_remain_deserializable(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	let good = serde_json::to_value(model()).unwrap();
	for invalid_schema_shape in [json!(7), json!(true), json!("text"), json!([1, 2])] {
		let mut invalid = good.clone();
		invalid["schema"] = invalid_schema_shape;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &invalid).await,
			"registry_metadata_shape",
		);
	}
	for invalid_schema in [
		json!({"type":7}),
		json!({"items":7}),
		json!({"properties":{"count":{"required":"name"}}}),
	] {
		let mut entry = model();
		entry.schema = invalid_schema;
		assert!(
			aidash_domain::registry::rules::validate_metadata(&entry, true).is_err(),
			"Rust Registry validation must reject meta-invalid JSON Schema"
		);
	}
	for field in ["capabilities", "tags", "languages"] {
		for invalid in [
			json!(7),
			Value::Null,
			json!(true),
			json!({}),
			json!([]),
			json!(["nested"]),
		] {
			let mut entry = good.clone();
			entry[field] = json!(["valid", invalid]);
			check_rejected(
				insert_entry(f.store.pool.fixture_driver(), &entry).await,
				"registry_metadata_shape",
			);
		}
	}
	let mut unknown = good.clone();
	unknown["unexpected"] = json!(true);
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &unknown).await,
		"registry_metadata_shape",
	);
	for field in ["capabilities", "tags", "languages"] {
		unknown.as_object_mut().unwrap().remove(field);
	}
	unknown.as_object_mut().unwrap().remove("unexpected");
	insert_entry(f.store.pool.fixture_driver(), &unknown)
		.await
		.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);
	let mut full = good;
	full["id"] = json!("full");
	for field in ["capabilities", "tags", "languages"] {
		full[field] = json!(["one", "two"]);
	}
	insert_entry(f.store.pool.fixture_driver(), &full)
		.await
		.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap()
		.len(),
		2
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn model_and_agent_configs_reject_unusable_shapes(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	let good = serde_json::to_value(model()).unwrap();
	for (field, value) in [
		("unexpected", json!(true)),
		("credential_env", json!(7)),
		("modalities", json!(["text", 7])),
		("modalities", json!(["text", ["audio"]])),
		("context_window", json!(1e30)),
	] {
		let mut entry = good.clone();
		entry["config"][field] = value;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_model_config",
		);
	}
	let mut missing = good.clone();
	missing["config"].as_object_mut().unwrap().remove("cost");
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &missing).await,
		"registry_model_config",
	);
	let mut agent = good.clone();
	agent["id"] = json!("agent");
	agent["kind"] = json!("agent");
	agent["config"] = json!({"bindings":[],"remove_default":[],"instructions":"Work",
		"exposure":{"version":"deferred@1"}});
	insert_entry(f.store.pool.fixture_driver(), &good)
		.await
		.unwrap();
	// An Agent may omit its model, or name none, and use the Task Model (#1154).
	for (id, model) in [
		("modelless-agent", None),
		("null-model-agent", Some(Value::Null)),
	] {
		let mut modelless = agent.clone();
		modelless["id"] = json!(id);
		if let Some(model) = model {
			modelless["config"]["model"] = model;
		}
		insert_entry(f.store.pool.fixture_driver(), &modelless)
			.await
			.unwrap();
	}
	let mut other_kind = serde_json::to_value(model()).unwrap();
	other_kind["id"] = json!("not-a-model");
	other_kind["kind"] = json!("tool");
	other_kind["config"] = json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://localhost:9999/tool","replay":"read_only"}});
	insert_entry(f.store.pool.fixture_driver(), &other_kind)
		.await
		.unwrap();
	let mut skill = serde_json::to_value(model()).unwrap();
	skill["id"] = json!("test-skill");
	skill["kind"] = json!("skill");
	skill["config"] = json!({"instructions":"Help with a focused task"});
	insert_entry(f.store.pool.fixture_driver(), &skill)
		.await
		.unwrap();
	for invalid in [
		json!([]),
		json!({}),
		json!({"id":"m"}),
		json!({"id":7,"version":"1.0.0"}),
		json!({"id":"m","version":7}),
	] {
		agent["config"]["model"] = invalid;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &agent).await,
			"registry_agent_config",
		);
	}
	agent["config"]["model"] = json!({"id":"test-model","version":"1.0.0"});
	let mut missing_model = agent.clone();
	missing_model["id"] = json!("missing-model-agent");
	missing_model["config"]["model"] = json!({"id":"does-not-exist","version":"1.0.0"});
	check_foreign_key_rejected(
		insert_entry(f.store.pool.fixture_driver(), &missing_model).await,
		"registry_agent_model_target",
	);
	let mut wrong_kind_model = agent.clone();
	wrong_kind_model["id"] = json!("wrong-kind-model-agent");
	wrong_kind_model["config"]["model"] = json!({"id":"not-a-model","version":"1.0.0"});
	check_foreign_key_rejected(
		insert_entry(f.store.pool.fixture_driver(), &wrong_kind_model).await,
		"registry_agent_model_target",
	);
	for (field, invalid) in [
		("tools", json!([7])),
		("skills", json!([{"id":"skill"}])),
		("cluster", json!(7)),
		("unexpected", json!(true)),
	] {
		let mut malformed = agent.clone();
		malformed["config"][field] = invalid;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &malformed).await,
			"registry_agent_config",
		);
	}
	// Retired Agent fields are refused, whatever their value (#1019).
	for (field, retired) in [
		("schema_version", json!(1)),
		("max_steps", json!(1)),
		("tool_parallelism", json!(4)),
		("cluster", json!({"id":"team","version":"1.0.0"})),
	] {
		let mut malformed = agent.clone();
		malformed["id"] = json!(format!("retired-{field}"));
		malformed["config"][field] = retired;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &malformed).await,
			"registry_agent_config",
		);
	}
	let _: aidash_server::registry::AgentConfig =
		serde_json::from_value(agent["config"].clone()).unwrap();
	insert_entry(f.store.pool.fixture_driver(), &agent)
		.await
		.unwrap();
	let mut linked_agent_config = agent["config"].clone();
	linked_agent_config["bindings"] = json!([{"kind":"tool","target":{"registry_deployment":"aidash://execution-test","id":"not-a-model","version":"1.0.0"},"narrow":{}},{"kind":"skill","target":{"registry_deployment":"aidash://execution-test","id":"test-skill","version":"1.0.0"},"narrow":{}}]);
	update_registry_config(
		f.store.pool.fixture_driver(),
		"agent",
		"1.0.0",
		linked_agent_config,
	)
	.await
	.unwrap();
	for (id, field, target) in [
		(
			"missing-tool",
			"tools",
			json!({"id":"absent","version":"1.0.0"}),
		),
		(
			"wrong-kind-tool",
			"tools",
			json!({"id":"test-model","version":"1.0.0"}),
		),
		(
			"wrong-kind-skill",
			"skills",
			json!({"id":"not-a-model","version":"1.0.0"}),
		),
		(
			"missing-skill",
			"skills",
			json!({"id":"absent","version":"1.0.0"}),
		),
	] {
		let mut invalid_reference = agent.clone();
		invalid_reference["id"] = json!(id);
		invalid_reference["config"][field] = json!([target]);
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &invalid_reference).await,
			"registry_agent_config",
		);
	}
	// TRUNCATE skips row-level security, so the server role may not issue it.
	let refused = sqlx::query("TRUNCATE registry_agent_model_refs")
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap_err();
	assert_eq!(
		refused
			.as_database_error()
			.and_then(|error| error.code())
			.as_deref(),
		Some("42501"),
		"{refused}"
	);
	// Even the table owner cannot TRUNCATE past the reference triggers.
	let owner = common::owner_pool(f.store.pool.fixture_driver()).await;
	let truncate_model_refs = sqlx::query("TRUNCATE registry_agent_model_refs")
		.execute(&owner)
		.await
		.map(|_| ());
	check_rejected(truncate_model_refs, "registry_agent_model_reference");
	let truncate_resource_refs = sqlx::query("TRUNCATE registry_agent_resource_refs")
		.execute(&owner)
		.await
		.map(|_| ());
	check_rejected(truncate_resource_refs, "registry_agent_resource_reference");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn tool_configs_reject_undecodable_shapes(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	let mut tool = serde_json::to_value(model()).unwrap();
	tool["id"] = json!("tool");
	tool["kind"] = json!("tool");
	for config in [
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"not a URL","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"ftp://example.com","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http:///missing-host","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"https://user:pass@example.com","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://example.com?token=value","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"https://example.com/path#fragment","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.mcp@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"mcp","endpoint":"http://example.com?token=value","tool_name":"call","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"native","operation":"http_get","allowed_hosts":[]}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://localhost","replay":"invalid"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.mcp@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"mcp","endpoint":"http://localhost","tool_name":"call","replay":"idempotent"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.mcp@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"mcp","endpoint":"http://localhost","tool_name":"call","replay":"idempotent","idempotency_argument":" \t\n\u{2003}"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.agent@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"agent","node_id":"bad node","agent":{"id":"agent","version":"1.0.0"}}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://localhost","replay":"read_only","unexpected":true}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://localhost","credential_env":"OPENAI_API_KEY","replay":"read_only"}}),
		json!({"registry_deployment":"aidash://execution-test","provider":"integration.mcp@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{"transport":"mcp","endpoint":"http://localhost","credential_env":"SECRET_TOKEN","tool_name":"call","replay":"read_only"}}),
	] {
		tool["config"] = config;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &tool).await,
			"registry_tool_config",
		);
	}
	for (id, endpoint) in [
		("tool", "http://model_gateway:8080/v1"),
		("tool-leading-underscore", "http://_model_gateway:8080/v1"),
		("tool-underscore-label", "http://model._gateway:8080/v1"),
	] {
		reqwest::Url::parse(endpoint).unwrap();
		tool["id"] = json!(id);
		tool["config"] = json!({"registry_deployment":"aidash://execution-test","provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":{
			"transport":"http",
			"endpoint":endpoint,
			"replay":"read_only"
		}});
		insert_entry(f.store.pool.fixture_driver(), &tool)
			.await
			.unwrap();
	}
	// A Tool never names a Deployment secret, even a well-formed one (#296).
	tool["id"] = json!("secret-tool");
	for (provider, transport) in [
		(
			"integration.http@1",
			json!({"transport":"http","endpoint":"http://localhost","credential_env":"AIDASH_SECRET_TOOL_TOKEN","replay":"read_only"}),
		),
		(
			"integration.http@1",
			json!({"transport":"http","endpoint":"http://localhost","credential_env":null,"replay":"read_only"}),
		),
		(
			"integration.mcp@1",
			json!({"transport":"mcp","endpoint":"http://localhost","credential_env":"AIDASH_SECRET_TOOL_TOKEN","tool_name":"call","replay":"read_only"}),
		),
	] {
		tool["config"] = json!({"registry_deployment":"aidash://execution-test","provider":provider,"operation":"invoke","default_alias":"fixture","tier":"integration","narrow":{},"transport":transport});
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &tool).await,
			"registry_tool_config",
		);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn retired_kinds_and_undecodable_embedding_configs_are_rejected(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	let mut entry = serde_json::to_value(model()).unwrap();
	// Compactors went first; Deciders and the other retired kinds followed (#1019).
	for (kind, config) in [
		(
			"compactor",
			json!({"provider_credential":"openrouter","model":"typesafe/jev-1.13"}),
		),
		(
			"decider",
			aidash_application::registry::system::approval_decider()
				.unwrap()
				.config,
		),
		("memory", json!({})),
		("reranker", json!({})),
		("tokenizer", json!({})),
	] {
		entry["id"] = json!(kind);
		entry["kind"] = json!(kind);
		entry["config"] = config;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_active_kind",
		);
	}

	entry["id"] = json!("embedding");
	entry["kind"] = json!("embedding");
	for invalid in [
		json!({}),
		json!({"provider":"openai","endpoint":"http://localhost","credential_env":null,"model":"m","model_version":"1","dimensions":0}),
		json!({"provider":"openai","endpoint":"http://localhost","credential_env":7,"model":"m","model_version":"1","dimensions":3}),
		json!({"provider":"openai","endpoint":"http://localhost","credential_env":null,"model":"m","model_version":"1","dimensions":3,"unexpected":true}),
	] {
		entry["config"] = invalid;
		check_rejected(
			insert_entry(f.store.pool.fixture_driver(), &entry).await,
			"registry_embedding_config",
		);
	}
	entry["config"] = json!({
		"provider":"openai",
		"endpoint":"http://localhost:9999/v1",
		"model":"embedding-model",
		"model_version":"1",
		"dimensions":1536
	});
	insert_entry(f.store.pool.fixture_driver(), &entry)
		.await
		.unwrap();
	entry["id"] = json!("openrouter-embedding");
	entry["config"]["provider"] = json!("openrouter");
	entry["config"]["endpoint"] = json!("https://openrouter.ai/api/v1");
	entry["config"]["model"] = json!("google/gemini-embedding-2");
	entry["config"]["dimensions"] = json!(3072);
	insert_entry(f.store.pool.fixture_driver(), &entry)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn requirements_constraints_and_strict_run_codec_reject_wrong_shapes(
	#[future(awt)]
	#[from(executor_runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let task = f
		.store
		.create_task(
			&ACME,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Task".into(),
				description: "Work".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let mut claimed_tx = f.store.pool.begin(&ACME).await.unwrap();
	let claimed_without_owner = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *claimed_tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("status"), "CLAIMED")
				.value_expr(Alias::new("owner"), Expr::cust("NULL"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task.id)));
		},
	)
	.await
	.map(|_| ());
	claimed_tx.rollback().await.unwrap();
	check_app_rejected(claimed_without_owner, "tasks_active_owner");
	let citation = uuid::Uuid::new_v4();
	for invalid in [
		json!({"unexpected":true}),
		json!({"capability":7}),
		json!({"query":["text"]}),
		json!({"model":{}}),
		json!({"extract_external_agent_findings":null}),
		json!({"extract_external_agent_findings":{"run_id":citation}}),
		json!({"extract_external_agent_findings":{"run_id":citation,"exchange_id":7}}),
		json!({"extract_external_agent_findings":{"run_id":citation,"exchange_id":citation,"extra":true}}),
		// Task directives (#1321) are objects, never strings.
		json!({"corrects_deliverable":"text"}),
		json!({"extract_external_agent_findings":["run"]}),
	] {
		check_rejected(
			update(
				f.store.pool.fixture_driver(),
				"tasks",
				"requirements",
				Expr::value(invalid),
			)
			.await,
			"tasks_content",
		);
	}
	let valid = json!({"kind":null,"query":"text","capability":"code","language":"en","tag":"tag","model":"model"});
	let _: aidash_server::registry::Search = serde_json::from_value(valid.clone()).unwrap();
	update(
		f.store.pool.fixture_driver(),
		"tasks",
		"requirements",
		Expr::value(valid),
	)
	.await
	.unwrap();
	// Correction Requests and findings extractions store their directive object.
	for directive in [
		json!({"corrects_deliverable":{"drive_versions":[]}}),
		json!({"extract_external_agent_findings":{"run_id":uuid::Uuid::nil(),"exchange_id":uuid::Uuid::nil()}}),
	] {
		update(
			f.store.pool.fixture_driver(),
			"tasks",
			"requirements",
			Expr::value(directive),
		)
		.await
		.unwrap();
	}
	let run = common::remote_run(&f.store, &task, "aidash://remote", "executor", "1.0.0").await;
	// Storage accepts damaged machine payloads so metadata controls and the
	// fenced failure path remain available. The codec is the shape authority.
	for column in ["context", "pending"] {
		for invalid in [Value::Null, json!([]), json!(7), json!("text"), json!({})] {
			update(
				f.store.pool.fixture_driver(),
				"task_executions",
				column,
				Expr::value(invalid),
			)
			.await
			.unwrap();
			assert!(
				aidash_server::database::test_root(async |outside| f
					.store
					.run(outside, &ACME, run.id)
					.await)
				.await
				.is_err()
			);
			assert!(
				test_root(async |outside| f.store.inspect_run(outside, &ACME, run.id).await)
					.await
					.unwrap()
					.state_error
					.is_some()
			);
		}
		update(
			f.store.pool.fixture_driver(),
			"task_executions",
			column,
			Expr::value(if column == "context" {
				common::context(json!({}))
			} else {
				common::pending(aidash_server::domain::RunState::default())
			}),
		)
		.await
		.unwrap();
	}
	let human = |id| {
		common::pending(aidash_server::domain::RunState::Waiting(Box::new(
			aidash_server::domain::WaitingState::Human {
				request_id: id,
				answer_by: None,
				resume: aidash_server::domain::ResumeState::Thinking(Default::default()),
			},
		)))
	};
	check_app_foreign_key_rejected(
		update_run_state(
			&f.store.pool,
			run.id,
			"WAITING",
			human(uuid::Uuid::new_v4()),
		)
		.await,
		"task_executions_human_request_ref",
	);
	let request = f
		.store
		.human_request(&ACME, &run, "QUESTION", "Continue?", "waiting-shape-test")
		.await
		.unwrap();
	update_run_state(&f.store.pool, run.id, "WAITING", human(request.id))
		.await
		.unwrap();
	check_foreign_key_rejected(
		update(
			f.store.pool.fixture_driver(),
			"human_requests",
			"id",
			uuid_expr(uuid::Uuid::new_v4()),
		)
		.await,
		"task_executions_human_request_ref",
	);
	let other_task = f
		.store
		.create_task(
			&ACME,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Other request task".into(),
				description: "Work".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let other_run = common::remote_run(
		&f.store,
		&other_task,
		"aidash://remote",
		"executor",
		"1.0.0",
	)
	.await;
	check_foreign_key_rejected(
		update(
			f.store.pool.fixture_driver(),
			"human_requests",
			"run_id",
			uuid_expr(other_run.id),
		)
		.await,
		"task_executions_human_request_ref",
	);
	let delete_request = Query::delete()
		.from_table(Alias::new("human_requests"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::cust("$1")))
		.to_string(PostgresQueryBuilder);
	check_foreign_key_rejected(
		sqlx::query(&delete_request)
			.bind(request.id)
			.execute(f.store.pool.fixture_driver())
			.await
			.map(|_| ()),
		"task_executions_human_request_ref",
	);
	update_run_state(
		&f.store.pool,
		other_run.id,
		"COMPLETED",
		common::pending(aidash_server::domain::RunState::Completed(
			aidash_server::domain::TerminalState {},
		)),
	)
	.await
	.unwrap();
	update_run_state(
		&f.store.pool,
		run.id,
		"READY",
		common::pending(aidash_server::domain::RunState::default()),
	)
	.await
	.unwrap();
	let valid = common::tool_pending(
		json!({"response":{"text":"","tool_calls":[{"id":"call-1","name":"echo","arguments":{}}]},"cursor":1}),
	);
	update_run_state(&f.store.pool, run.id, "TOOL_CALL", valid.clone())
		.await
		.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &ACME, run.id)
			.await)
		.await
		.is_ok()
	);
	for (field, value) in [
		("cursor", json!(2)),
		("response_epoch", json!(-1)),
		("future_key", json!(true)),
	] {
		let mut invalid = valid.clone();
		invalid["data"][field] = value;
		update_run_state(&f.store.pool, run.id, "TOOL_CALL", invalid)
			.await
			.unwrap();
		assert!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &ACME, run.id)
				.await)
			.await
			.is_err()
		);
	}
	update_run_state(
		&f.store.pool,
		run.id,
		"READY",
		common::pending(aidash_server::domain::RunState::default()),
	)
	.await
	.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"task_executions",
			"revision",
			Expr::value(i64::MAX),
		)
		.await,
		"task_executions_counters",
	);
	let second_task = f
		.store
		.create_task(
			&ACME,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Second task".into(),
				description: "Work".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let second_run = common::remote_run(
		&f.store,
		&second_task,
		"aidash://remote",
		"executor",
		"1.0.0",
	)
	.await;
	let mut rev_tx = f.store.pool.begin(&ACME).await.unwrap();
	for (id, revision) in [(run.id, i64::MAX - 1), (second_run.id, i64::MAX - 2)]
		.into_iter()
		.collect::<std::collections::BTreeMap<_, _>>()
	{
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *rev_tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("revision"), revision)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			},
		)
		.await
		.unwrap();
	}
	rev_tx.commit().await.unwrap();
	let third_task = f
		.store
		.create_task(
			&ACME,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Third task".into(),
				description: "Work".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let third_run = common::remote_run(
		&f.store,
		&third_task,
		"aidash://remote",
		"executor",
		"1.0.0",
	)
	.await;
	let leased = f
		.store
		.lease_run(uuid::Uuid::new_v4(), 30)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(leased.id, third_run.id);
	for malformed in [
		json!({"summary":7}),
		json!({"history":7}),
		json!({"usage":7}),
		json!({"compactions":-1}),
		json!({"compactions":4294967296_u64}),
		common::context(json!({"history":[{"kind":"future_event"}]})),
	] {
		update(
			f.store.pool.fixture_driver(),
			"task_executions",
			"context",
			Expr::value(malformed),
		)
		.await
		.unwrap();
		assert!(
			test_root(async |outside| f.store.inspect_run(outside, &ACME, run.id).await)
				.await
				.unwrap()
				.state_error
				.is_some()
		);
	}
	update(
		f.store.pool.fixture_driver(),
		"task_executions",
		"context",
		Expr::value(common::context(json!({}))),
	)
	.await
	.unwrap();
	// The lease clock lives in run_leases (#1847); it still rejects a
	// deadline that never comes or has always passed.
	let lease_deadline_update = |deadline: &str| {
		format!(
			"INSERT INTO run_leases (run_id, tenant, owner, until) \
			 SELECT id, tenant, gen_random_uuid(), '{deadline}'::timestamptz FROM task_executions WHERE id = $1 \
			 ON CONFLICT (run_id) DO UPDATE SET until = EXCLUDED.until"
		)
	};
	for deadline in ["infinity", "-infinity"] {
		check_rejected(
			sqlx::query(&lease_deadline_update(deadline))
				.bind(run.id)
				.execute(f.store.pool.fixture_driver())
				.await
				.map(|_| ()),
			"run_leases_until_finite",
		);
	}
	sqlx::query(&lease_deadline_update("2030-01-01 00:00:00+00"))
		.bind(run.id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	// A Run's causes stay an object: JSON `null` would not decode (#1848).
	let mut causes_tx = f.store.pool.begin(&ACME).await.unwrap();
	let causes_err = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *causes_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(Alias::new("causes"), Expr::cust("'null'::jsonb"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
		},
	)
	.await
	.map(|_| ());
	causes_tx.rollback().await.unwrap();
	check_app_rejected(causes_err, "task_executions_causes_object");
	cleanup(f, &url, &schema).await;
}

fn index_spec() -> Value {
	json!({"embedding":{"provider":"openai_compatible","endpoint":"http://localhost:9999/v1","model":"embedding","model_version":"1","dimensions":3},
        "vector":{"provider":"postgres","endpoint":"local"},
        "enabled":true,"auto_context":false,"max_sources":64,"max_results":10,"max_result_tokens":4096,"max_input_bytes":8192})
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_specs_and_sources_reject_undecodable_records(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let spec = index_spec();
	let _: aidash_server::semantic::IndexSpec = serde_json::from_value(spec.clone()).unwrap();
	insert_values(
		f.store.pool.fixture_driver(),
		"semantic_indexes",
		&[
			("thread_id", uuid_expr(thread.id)),
			("tenant", Expr::value("acme").into()),
			("revision", Expr::value(1).into()),
			("spec", Expr::value(spec.clone()).into()),
			("collection", Expr::value("test").into()),
		],
	)
	.await
	.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"semantic_indexes",
			"revision",
			Expr::value(i64::MAX),
		)
		.await,
		"semantic_indexes_revision",
	);
	let mut empty_port = spec.clone();
	empty_port["embedding"]["endpoint"] = json!("http://localhost:");
	let runtime: aidash_server::semantic::IndexSpec =
		serde_json::from_value(empty_port.clone()).unwrap();
	runtime.validate().unwrap();
	update(
		f.store.pool.fixture_driver(),
		"semantic_indexes",
		"spec",
		Expr::value(empty_port),
	)
	.await
	.unwrap();
	for (field, minimum, maximum) in [
		("max_sources", 1, 1024),
		("max_results", 1, 20),
		("max_result_tokens", 128, 32768),
		("max_input_bytes", 128, 32768),
	] {
		for value in [minimum, maximum] {
			let mut boundary = spec.clone();
			boundary[field] = json!(value);
			let runtime: aidash_server::semantic::IndexSpec =
				serde_json::from_value(boundary.clone()).unwrap();
			runtime.validate().unwrap();
			update(
				f.store.pool.fixture_driver(),
				"semantic_indexes",
				"spec",
				Expr::value(boundary),
			)
			.await
			.unwrap();
		}
	}
	for value in [1, 8192] {
		let mut boundary = spec.clone();
		boundary["embedding"]["dimensions"] = json!(value);
		let runtime: aidash_server::semantic::IndexSpec =
			serde_json::from_value(boundary.clone()).unwrap();
		runtime.validate().unwrap();
		update(
			f.store.pool.fixture_driver(),
			"semantic_indexes",
			"spec",
			Expr::value(boundary),
		)
		.await
		.unwrap();
	}
	update(
		f.store.pool.fixture_driver(),
		"semantic_indexes",
		"spec",
		Expr::value(spec.clone()),
	)
	.await
	.unwrap();
	let mut invalid_specs = vec![json!({}), json!([]), Value::Null];
	for field in spec.as_object().unwrap().keys() {
		let mut missing = spec.clone();
		missing.as_object_mut().unwrap().remove(field);
		invalid_specs.push(missing);
		let mut wrong = spec.clone();
		wrong[field] = Value::Null;
		invalid_specs.push(wrong);
	}
	for (path, value) in [
		("/unexpected", json!(true)),
		("/max_results", json!(1.5)),
		("/max_sources", json!(-1)),
		("/max_input_bytes", json!("8192")),
		("/enabled", json!("true")),
		("/embedding", json!({})),
		("/vector", json!({})),
	] {
		let mut wrong = spec.clone();
		wrong[path.trim_start_matches('/')] = value;
		invalid_specs.push(wrong);
	}
	for (field, invalid) in [
		("max_sources", [0, 1025]),
		("max_results", [0, 21]),
		("max_result_tokens", [127, 32769]),
		("max_input_bytes", [127, 32769]),
	] {
		for value in invalid {
			let mut wrong = spec.clone();
			wrong[field] = json!(value);
			invalid_specs.push(wrong);
		}
	}
	for value in [0, 8193] {
		let mut wrong = spec.clone();
		wrong["embedding"]["dimensions"] = json!(value);
		invalid_specs.push(wrong);
	}
	for section in ["embedding", "vector"] {
		for field in spec[section].as_object().unwrap().keys() {
			let mut wrong = spec.clone();
			wrong[section].as_object_mut().unwrap().remove(field);
			invalid_specs.push(wrong);
			let mut wrong = spec.clone();
			wrong[section][field] = Value::Null;
			invalid_specs.push(wrong);
		}
		// An embedding credential_env is rejected by its own constraint below.
		let mut fields = vec![("unexpected", json!(true))];
		if section == "vector" {
			fields.push(("credential_env", json!(7)));
		}
		for (field, value) in fields {
			let mut wrong = spec.clone();
			wrong[section][field] = value;
			invalid_specs.push(wrong);
		}
	}
	for (section, field, value) in [
		("embedding", "provider", json!("unsupported")),
		("vector", "provider", json!("pgvector")),
		(
			"embedding",
			"endpoint",
			json!("http://user:password@localhost/v1"),
		),
		(
			"embedding",
			"endpoint",
			json!("http://localhost/v1?token=x"),
		),
		("vector", "endpoint", json!("file:///tmp/vectors")),
		(
			"vector",
			"endpoint",
			json!("http://999.999.999.999/vectors"),
		),
		("embedding", "model", json!("  ")),
		("embedding", "model", json!("m".repeat(257))),
		("embedding", "model_version", json!("v".repeat(129))),
	] {
		let mut wrong = spec.clone();
		wrong[section][field] = value;
		invalid_specs.push(wrong);
	}
	for invalid in invalid_specs {
		check_rejected(
			update(
				f.store.pool.fixture_driver(),
				"semantic_indexes",
				"spec",
				Expr::value(invalid),
			)
			.await,
			"semantic_indexes_revision",
		);
	}
	// ADR 0006: an embedding never names an environment key, even a valid one.
	let mut keyed = spec.clone();
	keyed["embedding"]["credential_env"] = json!("AIDASH_SECRET_EMBEDDING");
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"semantic_indexes",
			"spec",
			Expr::value(keyed),
		)
		.await,
		"semantic_embedding_provider_keys",
	);
	insert_values(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		&[
			("id", uuid_expr(uuid::Uuid::new_v4())),
			("tenant", Expr::value("acme").into()),
			("thread_id", uuid_expr(thread.id)),
			("key", Expr::value("entry").into()),
			(
				"source",
				Expr::value(json!({"kind":"memory","text":"text"})).into(),
			),
			("metadata", Expr::value(json!({})).into()),
			("revision", Expr::value(1).into()),
			("point_id", uuid_expr(uuid::Uuid::new_v4())),
			("index_revision", Expr::value(1).into()),
			("state", Expr::value("PENDING").into()),
			("created_by", Expr::value("human").into()),
			(
				"authority",
				Expr::value(json!({
					"credential": null,
					"tenant": "",
					"subject": "without_subject",
					"subjects": [],
				}))
				.into(),
			),
		],
	)
	.await
	.unwrap();
	for invalid in [
		json!({}),
		json!([]),
		json!({"credential":null,"tenant":"","subject":"without_subject","subjects":[7]}),
		json!({"credential":"not-a-uuid","tenant":"","subject":"without_subject","subjects":[]}),
		json!({"credential":null,"tenant":7,"subject":"without_subject","subjects":[]}),
	] {
		check_rejected(
			update(
				f.store.pool.fixture_driver(),
				"semantic_entries",
				"authority",
				Expr::value(invalid),
			)
			.await,
			"semantic_entries_authority",
		);
	}
	for invalid in [
		json!({}),
		json!([]),
		Value::Null,
		json!({"kind":"unknown"}),
		json!({"kind":"memory"}),
		json!({"kind":"memory","text":7}),
		json!({"kind":"memory","text":" \t\u{2003}"}),
		json!({"kind":"memory","text":"text","unexpected":true}),
		json!({"kind":"artifact","id":"invalid"}),
		json!({"kind":"message","id":7}),
		json!({"kind":"artifact"}),
		json!({"kind":"message","id":uuid::Uuid::new_v4(),"text":"extra"}),
		json!({"kind":"attachment_image","message_id":"invalid","attachment_id":uuid::Uuid::new_v4()}),
		json!({"kind":"attachment_image","message_id":uuid::Uuid::new_v4()}),
	] {
		check_rejected(
			update(
				f.store.pool.fixture_driver(),
				"semantic_entries",
				"source",
				Expr::value(invalid),
			)
			.await,
			"semantic_entries_counters",
		);
	}
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"deleted",
		Expr::value(true),
	)
	.await
	.unwrap();
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"source",
		Expr::value(json!({"kind":"memory","text":""})),
	)
	.await
	.unwrap();
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"source",
		Expr::value(json!({"kind":"memory","text":"text"})),
	)
	.await
	.unwrap();
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"deleted",
		Expr::value(false),
	)
	.await
	.unwrap();
	let id = uuid::Uuid::new_v4();
	for id in [
		id.to_string(),
		id.simple().to_string(),
		id.urn().to_string(),
		id.braced().to_string(),
	] {
		let source = json!({"kind":"message","id":id});
		let _: aidash_server::semantic::Source = serde_json::from_value(source.clone()).unwrap();
		update(
			f.store.pool.fixture_driver(),
			"semantic_entries",
			"source",
			Expr::value(source),
		)
		.await
		.unwrap();
	}
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"source",
		Expr::value(json!({"kind":"memory","text":"x".repeat(129)})),
	)
	.await
	.unwrap();
	let mut smaller_limit = spec.clone();
	smaller_limit["max_input_bytes"] = json!(128);
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"semantic_indexes",
			"spec",
			Expr::value(smaller_limit.clone()),
		)
		.await,
		"semantic_index_input_bytes",
	);
	update(
		f.store.pool.fixture_driver(),
		"semantic_entries",
		"source",
		Expr::value(json!({"kind":"memory","text":"short"})),
	)
	.await
	.unwrap();
	update(
		f.store.pool.fixture_driver(),
		"semantic_indexes",
		"spec",
		Expr::value(smaller_limit),
	)
	.await
	.unwrap();
	check_rejected(
		update(
			f.store.pool.fixture_driver(),
			"semantic_entries",
			"source",
			Expr::value(json!({"kind":"memory","text":"é".repeat(65)})),
		)
		.await,
		"semantic_memory_input_bytes",
	);
	cleanup(f, &url, &schema).await;
}

/// The cast gives an empty array a type, and lets text parameters reach `uuid[]`.
fn uuid_array(ids: Vec<uuid::Uuid>) -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		format!("ARRAY[{}]::uuid[]", vec!["?"; ids.len()].join(",")),
		ids.into_iter().map(|id| Expr::value(id).into()).collect(),
	)
}

async fn set_task_dependencies_in(
	tx: &mut aidash_server::database::native::Transaction,
	task_id: uuid::Uuid,
	dependencies: Vec<uuid::Uuid>,
) -> aidash_server::Result<u64> {
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut **tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(Alias::new("dependencies"), uuid_array(dependencies))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
		},
	)
	.await
}

async fn delete_task_in(
	tx: &mut aidash_server::database::native::Transaction,
	task_id: uuid::Uuid,
) -> aidash_server::Result<u64> {
	aidash_server::database::lock_order::execute_delete_for(
		&mut **tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task_id)],
		true,
		|delete| {
			delete.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
		},
	)
	.await
}

fn dependency_app_error(error: aidash_server::Error) {
	assert_app_constraint(error, "23503", "tasks_dependencies_target_thread");
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_dependency_changes_cannot_race_target_deletion(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	use std::time::Duration;
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let task = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	for deletion_first in [true, false] {
		let target = f
			.store
			.create_task(&ACME, thread.id, &input, "human", None)
			.await
			.unwrap();
		let mut transaction = f.store.pool.begin(&ACME).await.unwrap();
		if deletion_first {
			delete_task_in(&mut transaction, target.id).await.unwrap();
		} else {
			set_task_dependencies_in(&mut transaction, task.id, vec![target.id])
				.await
				.unwrap();
		}
		let pool = f.store.pool.clone();
		let mut competing = tokio::spawn(async move {
			let mut tx = pool.begin(&ACME).await.unwrap();
			let result = if deletion_first {
				set_task_dependencies_in(&mut tx, task.id, vec![target.id]).await
			} else {
				delete_task_in(&mut tx, target.id).await
			};
			match result {
				Ok(_) => tx.commit().await,
				Err(error) => {
					let _ = tx.rollback().await;
					Err(error)
				}
			}
		});
		assert!(
			tokio::time::timeout(Duration::from_millis(100), &mut competing)
				.await
				.is_err()
		);
		transaction.commit().await.unwrap();
		dependency_app_error(
			tokio::time::timeout(Duration::from_secs(5), competing)
				.await
				.unwrap()
				.unwrap()
				.unwrap_err(),
		);
	}
	cleanup(f, &url, &schema).await;
}

fn uuid_expr(id: uuid::Uuid) -> SimpleExpr {
	Expr::cust(format!("'{id}'::uuid")).into()
}

#[rstest::rstest]
#[tokio::test]
async fn task_parent_cycle_guard_rejects_direct_cycles(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let parent = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let child = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let set_parent =
		async |parent_id: uuid::Uuid, task_id: uuid::Uuid| -> aidash_server::Result<()> {
			let mut tx = f.store.pool.begin(&ACME).await?;
			let result = aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::Tasks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(task_id)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("parent_id"), parent_id)
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
				},
			)
			.await;
			match result {
				Ok(_) => tx.commit().await,
				Err(error) => {
					let _ = tx.rollback().await;
					Err(error)
				}
			}
		};
	set_parent(child.id, parent.id).await.unwrap();
	let error = set_parent(parent.id, child.id).await.unwrap_err();
	assert_app_constraint(error, "23514", "tasks_parent_cycle");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn task_dependency_cycles_include_parent_edges(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let first = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let second = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let set_deps = async |dep: uuid::Uuid, task_id: uuid::Uuid| -> aidash_server::Result<()> {
		let mut tx = f.store.pool.begin(&ACME).await?;
		let result = set_task_dependencies_in(&mut tx, task_id, vec![dep]).await;
		match result {
			Ok(_) => tx.commit().await,
			Err(error) => {
				let _ = tx.rollback().await;
				Err(error)
			}
		}
	};
	set_deps(first.id, second.id).await.unwrap();
	let error = set_deps(second.id, first.id).await.unwrap_err();
	assert_app_constraint(error, "23514", "tasks_dependency_cycle");

	let mut parent_tx = f.store.pool.begin(&ACME).await.unwrap();
	let error = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *parent_tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			second.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("parent_id"), first.id)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(second.id)));
		},
	)
	.await
	.map(|_| ());
	let error = match error {
		Ok(()) => parent_tx.commit().await.unwrap_err(),
		Err(error) => {
			let _ = parent_tx.rollback().await;
			error
		}
	};
	assert_app_constraint(error, "23514", "tasks_dependency_cycle");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn task_cycle_checks_deduplicate_diamond_reachability(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let mut levels: Vec<Vec<uuid::Uuid>> = Vec::new();
	for _ in 0..20 {
		let mut level = Vec::new();
		for _ in 0..2 {
			level.push(
				f.store
					.create_task(&ACME, thread.id, &input, "human", None)
					.await
					.unwrap()
					.id,
			);
		}
		if let Some(previous) = levels.last() {
			for task_id in &level {
				let mut tx = f.store.pool.begin(&ACME).await.unwrap();
				set_task_dependencies_in(&mut tx, *task_id, previous.clone())
					.await
					.unwrap();
				tx.commit().await.unwrap();
			}
		}
		levels.push(level);
	}
	let mut tx = f.store.pool.begin(&ACME).await.unwrap();
	let error = set_task_dependencies_in(&mut tx, levels[0][0], vec![levels.last().unwrap()[0]])
		.await
		.unwrap_err();
	tx.rollback().await.unwrap();
	assert_app_constraint(error, "23514", "tasks_dependency_cycle");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_parent_cycle_checks_are_serialized(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let first_task = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let second_task = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let mut left = f.store.pool.begin(&ACME).await.unwrap();
	let mut right = f.store.pool.begin(&ACME).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *left,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			first_task.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("parent_id"), second_task.id)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(first_task.id)));
		},
	)
	.await
	.unwrap();
	let mut right_update = Box::pin(
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *right,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				second_task.id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("parent_id"), first_task.id)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(second_task.id)));
			},
		),
	);
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(100), &mut right_update)
			.await
			.is_err()
	);
	left.commit().await.unwrap();
	right_update.await.unwrap();
	let error = right.commit().await.unwrap_err();
	assert_app_constraint(error, "23514", "tasks_parent_cycle");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn retired_kinds_and_registry_identity_constraints_match_application_bounds(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	// Clusters are no longer a Registry kind (#1019).
	let mut cluster = serde_json::to_value(model()).unwrap();
	cluster["id"] = json!("test-cluster");
	cluster["kind"] = json!("cluster");
	cluster["config"] = json!({"coordinator":{"id":"agent","version":"1.2.3+build.01"}});
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &cluster).await,
		"registry_active_kind",
	);

	let mut build_only = serde_json::to_value(model()).unwrap();
	build_only["id"] = json!("build-only");
	build_only["version"] = json!("1.2.3+build.01");
	insert_entry(f.store.pool.fixture_driver(), &build_only)
		.await
		.unwrap();
	let mut oversized = serde_json::to_value(model()).unwrap();
	oversized["id"] = json!("oversized");
	oversized["version"] = json!("18446744073709551616.0.0");
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &oversized).await,
		"registry_semver",
	);

	let mut agent = serde_json::to_value(model()).unwrap();
	agent["id"] = json!("a".repeat(100));
	agent["version"] = json!(format!("1.0.0+{}", "a".repeat(40)));
	agent["kind"] = json!("agent");
	agent["config"] = json!({
		"model":{"id":"test-model","version":"1.0.0"},
		"instructions":"Work","exposure":{"version":"deferred@1"},"bindings":[],"remove_default":[]
	});
	check_rejected(
		insert_entry(f.store.pool.fixture_driver(), &agent).await,
		"registry_identity",
	);
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

#[rstest::rstest]
#[tokio::test]
async fn task_dependencies_enforce_existence_ownership_and_reverse_changes(
	#[future(awt)]
	#[from(common::runtime)]
	fixture: common::RuntimeFixture,
) {
	let (f, url, schema) = fixture.parts();
	common::tenant_scope(&f.store, "acme").await;
	let thread = f.store.create_thread(&ACME, "alice", "Main").await.unwrap();
	let other = f
		.store
		.create_thread(&ACME, "alice", "Other")
		.await
		.unwrap();
	let input = NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let task = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let target = f
		.store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	let foreign = f
		.store
		.create_task(&ACME, other.id, &input, "human", None)
		.await
		.unwrap();
	for dependency in [uuid::Uuid::new_v4(), foreign.id] {
		let mut tx = f.store.pool.begin(&ACME).await.unwrap();
		let error = set_task_dependencies_in(&mut tx, task.id, vec![dependency])
			.await
			.unwrap_err();
		let _ = tx.rollback().await;
		dependency_app_error(error);
	}
	// Bypassing the application on insertion must reject a foreign dependency too.
	let mut insert_tx = f.store.pool.begin(&ACME).await.unwrap();
	let direct_id = uuid::Uuid::new_v4();
	let insert_err = aidash_server::database::lock_order::execute_fresh_row(
		&mut *insert_tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(direct_id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"created_by",
					"description",
					"dependencies",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(direct_id))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread.id))
						.expr(Expr::value("Direct"))
						.expr(Expr::value("human"))
						.expr(Expr::value("Work"))
						.expr(uuid_array(vec![foreign.id]))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap_err();
	let _ = insert_tx.rollback().await;
	dependency_app_error(insert_err);
	// Duplicate array entries are compatible; the projection stores distinct edges.
	let mut dup_tx = f.store.pool.begin(&ACME).await.unwrap();
	set_task_dependencies_in(&mut dup_tx, task.id, vec![target.id, target.id])
		.await
		.unwrap();
	dup_tx.commit().await.unwrap();
	let mut del_tx = f.store.pool.begin(&ACME).await.unwrap();
	let del_err = delete_task_in(&mut del_tx, target.id).await.unwrap_err();
	let _ = del_tx.rollback().await;
	dependency_app_error(del_err);
	let mut move_tx = f.store.pool.begin(&ACME).await.unwrap();
	let move_err = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *move_tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			target.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("thread_id"), other.id)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(target.id)));
		},
	)
	.await
	.unwrap_err();
	let _ = move_tx.rollback().await;
	dependency_app_error(move_err);
	check_rejected(
		sqlx::query(
			&Query::delete()
				.from_table(Alias::new("task_dependencies"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
		.map(|_| ()),
		"tasks_dependencies_managed",
	);

	// The fresh baseline retains the same ownership and reverse-edge guards.
	let mut tx = f.store.pool.begin(&ACME).await.unwrap();
	set_task_dependencies_in(&mut tx, task.id, Vec::new())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = f.store.pool.begin(&ACME).await.unwrap();
	delete_task_in(&mut tx, target.id).await.unwrap();
	tx.commit().await.unwrap();
	cleanup(f, &url, &schema).await;
}
