//! Fixtures create Tenants under fixed names, which the Tenant creation API
//! never does: it assigns them (ADR 0050). These write the root record a
//! Tenant needs before its first policy, as the API's creation steps would.
use aidash_domain::tenancy::TenantName;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::federation::Federation;
use aidash_server::registry::{Entry, Registry};

// Some isolated test binaries use just this fixture and others use both.
#[allow(clippy::duplicate_mod)]
#[path = "default_scratch.rs"]
mod default_scratch;

/// The default Node name fixtures give `tenant`. It is derived from the Tenant
/// name so a test can name the Node's address before the Tenant exists.
#[allow(dead_code)]
pub fn fixture_node_name(tenant: &str) -> aidash_domain::nodes::NodeName {
	aidash_domain::nodes::NodeName::derived(tenant)
}

/// The address of `tenant`'s fixture default Node in `deployment`.
#[allow(dead_code)]
pub fn fixture_node(deployment: &str, tenant: &str) -> aidash_domain::nodes::NodeAddress {
	format!("{deployment}/{}", fixture_node_name(tenant))
		.parse()
		.expect("a Node address")
}

#[allow(dead_code)]
pub async fn tenant_root(f: &Federation, name: &str) {
	tenant_root_in(f.store.pool.fixture_driver(), name).await;
	aidash_server::database::test_root(async |outside| {
		f.registry
			.seed(
				outside,
				&aidash_domain::tenancy::TenantName::new(name).unwrap(),
			)
			.await
	})
	.await
	.expect("the built-in definitions are seeded");
}

#[allow(dead_code)]
pub async fn tenant_root_in(pool: &sqlx::PgPool, name: &str) {
	use reinhardt::query::{
		Alias, Expr, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let sql = Query::insert()
		.into_table(Alias::new("tenants"))
		.columns(["name", "label", "personal", "created_at", "created_by_kind"].map(Alias::new))
		.from_subquery(
			Query::select()
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("false"))
				.expr(Expr::cust("clock_timestamp()"))
				.expr(Expr::cust("'deployment_administrator'"))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::column(Alias::new("name"))
				.do_nothing()
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&sql)
		.bind(name)
		.execute(pool)
		.await
		.expect("the Tenant root record is written");
	default_node_in(pool, name).await;
}

/// The Tenant's default Node, created like `tenants::create` does when the
/// fixture wrote the root record itself. `nodes` is Tenant-owned, so the rows
/// are written in the test-fixture Deployment Scope.
#[allow(dead_code)]
pub async fn default_node_in(pool: &sqlx::PgPool, tenant: &str) -> aidash_domain::nodes::NodeName {
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(pool)
		.await
		.expect("the fixture Deployment Scope is entered");
	let existing: Option<String> =
		sqlx::query_scalar("SELECT name FROM nodes WHERE tenant = $1 AND is_default")
			.bind(tenant)
			.fetch_optional(&mut *tx)
			.await
			.expect("the default Node is read");
	if let Some(name) = existing {
		let name = aidash_domain::nodes::NodeName::parse(&name).unwrap();
		default_scratch::seed(&mut tx, tenant, &name).await;
		tx.commit().await.expect("the default Node fixtures commit");
		return name;
	}
	let name = fixture_node_name(tenant);
	sqlx::query(
		"INSERT INTO node_names (name, tenant, created_at) VALUES ($1, $2, clock_timestamp()) \
		 ON CONFLICT (name) DO NOTHING",
	)
	.bind(name.as_str())
	.bind(tenant)
	.execute(&mut *tx)
	.await
	.expect("the Node name is claimed");
	sqlx::query(
		"INSERT INTO nodes (tenant, name, label, is_default, created_at, created_by_kind) \
		 VALUES ($1, $2, 'Default', true, clock_timestamp(), 'deployment_administrator') \
		 ON CONFLICT DO NOTHING",
	)
	.bind(tenant)
	.bind(name.as_str())
	.execute(&mut *tx)
	.await
	.expect("the default Node is written");
	default_scratch::seed(&mut tx, tenant, &name).await;
	tx.commit().await.expect("the default Node commits");
	name
}

/// A second Node of `tenant`, which is not its default. `pool` must hold the
/// test-fixture Deployment Scope.
#[allow(dead_code)]
pub async fn second_node_in(pool: &sqlx::PgPool, tenant: &str) -> aidash_domain::nodes::NodeName {
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(pool)
		.await
		.expect("the fixture Deployment Scope is entered");
	let name = aidash_domain::nodes::NodeName::derived(&format!("{tenant}-second"));
	sqlx::query(
		"INSERT INTO node_names (name, tenant, created_at) VALUES ($1, $2, clock_timestamp())",
	)
	.bind(name.as_str())
	.bind(tenant)
	.execute(&mut *tx)
	.await
	.expect("the Node name is claimed");
	sqlx::query(
		"INSERT INTO nodes (tenant, name, label, is_default, created_at, created_by_kind) \
		 VALUES ($1, $2, 'Second', false, clock_timestamp(), 'deployment_administrator')",
	)
	.bind(tenant)
	.bind(name.as_str())
	.execute(&mut *tx)
	.await
	.expect("the second Node is written");
	default_scratch::seed(&mut tx, tenant, &name).await;
	tx.commit().await.expect("the second Node commits");
	name
}

/// The address of `tenant`'s default Node on `store`.
#[allow(dead_code)]
pub async fn default_node(
	store: &aidash_server::store::Store,
	tenant: &str,
) -> aidash_domain::nodes::NodeAddress {
	let name = default_node_in(store.pool.fixture_driver(), tenant).await;
	store.deployment.node(name)
}

#[allow(dead_code)]
pub async fn tenant_scope(
	store: &aidash_server::store::Store,
	name: &str,
) -> aidash_application::tenancy::TenancyScope {
	tenant_root_in(store.pool.fixture_driver(), name).await;
	let tenant = aidash_domain::tenancy::TenantName::new(name).unwrap();
	let scope = aidash_application::tenancy::TenancyScope::Tenant(tenant.clone());
	let written: bool =
		sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM authorization_bundles WHERE tenant = $1)")
			.bind(name)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	if written {
		return scope;
	}
	let bundle = serde_json::json!({"tenant":name,"subjects":{"alice":{"kind":"user"}},
		"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"call-unapproved","effect":"allow","subjects":{"any":true},"actions":["tool.call_unapproved"],"resources":{"kinds":["tool"]}}]});
	aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		name,
		0,
		serde_json::from_value(bundle).unwrap(),
		"deployment_administrator",
	)
	.await
	.expect("the Tenant policy is written");
	aidash_server::database::test_root(async |outside| {
		aidash_server::registry::Registry::new(store.pool.clone(), &store.deployment)
			.unwrap()
			.seed(outside, &tenant)
			.await
	})
	.await
	.expect("the built-in definitions are seeded");
	scope
}

/// The Cache Salt Key a test Store needs before it can queue a Native Run.
#[allow(dead_code)]
pub fn cache_salt() -> aidash_integrations::inference::CacheSaltKeys {
	aidash_integrations::inference::CacheSaltKeys::new(
		&[aidash_integrations::inference::CacheSaltKey {
			version: 1,
			secret: "fixture-cache-salt-secret".into(),
		}],
		1,
	)
	.unwrap()
}

#[allow(dead_code)]
pub async fn local_run(
	store: &aidash_server::store::Store,
	scope: &aidash_application::tenancy::TenancyScope,
	task: &aidash_server::domain::Task,
	agent: &aidash_server::registry::Entry,
) -> aidash_server::domain::Run {
	let owner = aidash_server::domain::qualified_agent(
		&thread_node(store, task.thread_id).await,
		&agent.id,
		&agent.version,
	);
	if task.owner.as_deref() != Some(owner.as_str()) {
		test_root(async |outside| store
			.claim(outside, scope, task.id, task.revision, &owner, agent)
			.await).await
			.expect("the local Run is queued; build the Store with `.with_cache_salt(Some(tenant_roots::cache_salt()))`");
	}
	test_root(async |outside| store.runs(outside, scope).await)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task.id)
		.expect("the claim queues a Run")
}

/// The address of the Node a Thread belongs to.
#[allow(dead_code)]
pub async fn thread_node(
	store: &aidash_server::store::Store,
	thread: uuid::Uuid,
) -> aidash_domain::nodes::NodeAddress {
	let name: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(store.pool.fixture_driver())
		.await
		.expect("the Thread's Node is read");
	store
		.deployment
		.node(aidash_domain::nodes::NodeName::parse(&name).unwrap())
}

/// An admitted remote Run on `store`, in the Tenant of its Thread when the
/// store holds that Thread and in `acme` otherwise.
#[allow(dead_code)]
pub async fn remote_run(
	store: &aidash_server::store::Store,
	task: &aidash_server::domain::Task,
	home: &str,
	agent_id: &str,
	agent_version: &str,
) -> aidash_server::domain::Run {
	let tenant: Option<String> = sqlx::query_scalar("SELECT tenant FROM threads WHERE id = $1")
		.bind(task.thread_id)
		.fetch_optional(store.pool.fixture_driver())
		.await
		.expect("the Thread's Tenant is read");
	remote_run_in(
		store,
		tenant.as_deref().unwrap_or("acme"),
		task,
		home,
		agent_id,
		agent_version,
	)
	.await
}

/// An admitted remote Run of `tenant` on `store`, whose Thread lives on the
/// Run's home Node. Writes the Tenant's root record if the store lacks it.
#[allow(dead_code)]
pub async fn remote_run_in(
	store: &aidash_server::store::Store,
	tenant: &str,
	task: &aidash_server::domain::Task,
	home: &str,
	agent_id: &str,
	agent_version: &str,
) -> aidash_server::domain::Run {
	run_with_ids(
		store,
		tenant,
		task.id,
		task.thread_id,
		home,
		agent_id,
		agent_version,
	)
	.await
}

#[allow(dead_code)]
pub async fn egress_run(store: &aidash_server::store::Store, tenant: &str) -> uuid::Uuid {
	// Local Egress fixtures have no peer admission or peer host restrictions.
	let home = fixture_node(store.deployment.as_str(), tenant).to_string();
	run_with_ids(
		store,
		tenant,
		uuid::Uuid::new_v4(),
		uuid::Uuid::new_v4(),
		&home,
		"egress-fixture",
		"1.0.0",
	)
	.await
	.id
}

async fn run_with_ids(
	store: &aidash_server::store::Store,
	tenant: &str,
	task: uuid::Uuid,
	thread: uuid::Uuid,
	home: &str,
	agent_id: &str,
	agent_version: &str,
) -> aidash_server::domain::Run {
	use reinhardt::query::{Alias, Expr, Query};
	tenant_root_in(store.pool.fixture_driver(), tenant).await;
	let id = uuid::Uuid::new_v4();
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(id),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"task_id",
						"thread_id",
						"home_node",
						"node",
						"agent_id",
						"agent_version",
						"context",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(id))
						.expr(Expr::value(task))
						.expr(Expr::value(thread))
						.expr(Expr::value(home))
						.expr(Expr::cust(format!(
							"(SELECT name FROM nodes WHERE tenant = '{}' AND is_default)",
							tenant.replace('\'', "''")
						)))
						.expr(Expr::value(agent_id))
						.expr(Expr::value(agent_version))
						.expr(Expr::value(serde_json::json!(
							aidash_server::context::Context::default()
						)))
						.expr(Expr::value(tenant))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	test_root(async |outside| {
		store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, id)
			.await
	})
	.await
	.expect("the fixture Run is readable")
}

#[allow(dead_code)]
pub async fn tenant_token(store: &aidash_server::store::Store, tenant: &str) -> String {
	tenant_scope(store, tenant).await;
	subject_credential(store, tenant, "alice").await
}

/// A Subject Credential of `tenant` for `subject`, issued the way
/// `manage issue-subject-credential` issues it: from the host, through the
/// store, never through HTTP administrator authority (#484, #301). The Tenant's
/// policy must already define and enable `subject`.
#[allow(dead_code)]
pub async fn subject_credential(
	store: &aidash_server::store::Store,
	tenant: &str,
	subject: &str,
) -> String {
	test_root(async |outside| {
		aidash_server::apps::identity::services::subject_credential_command::issue(outside,
		&store.pool,
		tenant,
		subject,
		aidash_server::apps::identity::services::subject_credential_command::DEFAULT_LIFETIME_SECONDS,
		aidash_server::apps::identity::services::subject_credential_command::DEFAULT_LABEL,
	)
	.await
	})
	.await
	.expect("the Subject Credential is issued")
	.token
}

/// The same issuance as [`subject_credential`], returned in the JSON shape the
/// HTTP issuance route used (`{"credential": {..}, "token": ".."}`) for tests
/// that also need the credential's id or its recorded issuer.
#[allow(dead_code)]
pub async fn issued_credential(
	store: &aidash_server::store::Store,
	tenant: &str,
	subject: &str,
) -> serde_json::Value {
	let issued = test_root(async |outside| {
		aidash_server::apps::identity::services::subject_credential_command::issue(outside,
		&store.pool,
		tenant,
		subject,
		aidash_server::apps::identity::services::subject_credential_command::DEFAULT_LIFETIME_SECONDS,
		aidash_server::apps::identity::services::subject_credential_command::DEFAULT_LABEL,
	)
	.await
	})
	.await
	.expect("the Subject Credential is issued");
	serde_json::to_value(issued).expect("the issued credential serializes")
}

/// Register one definition in its own test transaction.
#[allow(dead_code)] // Only suites that publish definitions need this helper.
pub async fn register_entry(registry: &Registry, tenant: &TenantName, entry: Entry) -> Entry {
	test_root(async |outside| registry.register(outside, tenant, entry).await)
		.await
		.unwrap()
}

/// Read the exact registered version in its own test transaction.
#[allow(dead_code)] // Only suites that read definitions need this helper.
pub async fn registry_entry(
	registry: &Registry,
	tenant: &TenantName,
	id: &str,
	version: &str,
) -> Entry {
	test_root(async |outside| registry.get(outside, tenant, id, version).await)
		.await
		.unwrap()
}

#[allow(dead_code)]
pub async fn approve_agent(f: &Federation, tenant: &str, agent: &aidash_server::registry::Entry) {
	let node = default_node(&f.store, tenant).await;
	approve_agent_on(f, tenant, agent, &node).await;
}

/// Delivers Task `task` of `thread` to `run`. A Run may name only a Task that
/// reached it, and one that a person adds later has not (ADR 0221).
#[allow(dead_code)]
pub async fn deliver_task(f: &Federation, run: uuid::Uuid, thread: uuid::Uuid, task: uuid::Uuid) {
	use aidash_server::apps::identity::models::{
		AuthorizationRunInput, states::AuthorizationRunReadResourceKind,
	};
	use reinhardt::db::orm::Model as _;
	let input = AuthorizationRunInput::build()
		.run_id(run)
		.resource_kind(AuthorizationRunReadResourceKind::Task)
		.resource_id(task)
		.tenant("acme")
		.thread_id(thread)
		.walk("producer")
		.finish();
	f.store
		.pool
		.atomic(&aidash_application::tenancy::TEST_FIXTURE, async |db| {
			AuthorizationRunInput::objects()
				.create_with_conn(db, &input)
				.await
				.unwrap();
			Ok::<_, aidash_server::Error>(())
		})
		.await
		.unwrap();
}

/// Approves `agent` and its dependency closure on one Node of `tenant`.
#[allow(dead_code)]
pub async fn approve_agent_on(
	f: &Federation,
	tenant: &str,
	agent: &aidash_server::registry::Entry,
	node: &aidash_domain::nodes::NodeAddress,
) {
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, tenant).await
	})
	.await
	.unwrap();
	let subject = aidash_server::domain::qualified_agent(node, &agent.id, &agent.version);
	let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
	if bundle["subjects"].get(&subject).is_none() {
		bundle["subjects"][&subject] = serde_json::json!({"kind":"agent", "node": node.node});
		authorization
			.replace(
				tenant,
				snapshot.revision,
				serde_json::from_value(bundle).unwrap(),
				"deployment_administrator",
			)
			.await
			.expect("the agent becomes a subject of the Tenant");
	}
	let name = aidash_domain::tenancy::TenantName::new(tenant).unwrap();
	let mut pending = vec![aidash_domain::registry::EntityRef {
		id: agent.id.clone(),
		version: agent.version.clone(),
	}];
	let mut order = Vec::new();
	while let Some(reference) = pending.pop() {
		if aidash_application::registry::system::builtin_reference(&reference)
			|| order.contains(&reference)
		{
			continue;
		}
		let entry = aidash_server::database::test_root(async |outside| {
			f.registry
				.get(outside, &name, &reference.id, &reference.version)
				.await
		})
		.await
		.expect("an approved graph is registered in its Tenant");
		pending.extend(
			aidash_application::authorization::catalog::approvals::dependencies(
				&entry,
				f.config.deployment.as_str(),
			)
			.unwrap(),
		);
		order.push(reference);
	}
	for reference in order.into_iter().rev() {
		let current = aidash_server::database::test_root(async |outside| {
			authorization.catalog(outside, tenant, &node.node).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|binding| {
			binding.entry_id == reference.id && binding.entry_version == reference.version
		});
		if current.as_ref().is_some_and(|binding| binding.enabled) {
			continue;
		}
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					tenant,
					&node.node,
					&reference,
					current.map_or(0, |binding| binding.revision),
					true,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.expect("the definition is approved");
	}
}

#[allow(dead_code)]
pub async fn admitted_run(
	f: &Federation,
	tenant: &str,
	task: &aidash_server::domain::Task,
	agent: &aidash_server::registry::Entry,
) -> aidash_server::domain::Run {
	approve_agent(f, tenant, agent).await;
	subject_claim(f, tenant, task, agent)
		.await
		.expect("the subject admits the Run");
	aidash_server::database::test_root(async |outside| {
		f.store
			.runs(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(tenant).unwrap(),
			)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task.id)
	.expect("admission queues a Run")
}

/// The Tenant's subject `alice` claims `task` for `agent`, as the claim route does.
#[allow(dead_code)]
pub async fn subject_claim(
	f: &Federation,
	tenant: &str,
	task: &aidash_server::domain::Task,
	agent: &aidash_server::registry::Entry,
) -> aidash_server::Result<()> {
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let token = test_root(async |outside| {
		authorization
			.issue_credential(outside, tenant, "alice", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		aidash_server::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("a Subject Credential authenticates a subject")
	};
	aidash_server::authorization::services::execution::claim(
		f,
		&identity,
		task.id,
		task.revision,
		&aidash_domain::registry::EntityRef {
			id: agent.id.clone(),
			version: agent.version.clone(),
		},
	)
	.await
	.map(|_| ())
}

#[allow(dead_code)]
pub async fn replace_policy(
	store: &aidash_server::store::Store,
	tenant: &str,
	mut bundle: serde_json::Value,
) {
	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let current = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, tenant).await
	})
	.await
	.unwrap();
	let existing = serde_json::to_value(&current.bundle).unwrap();
	for (name, subject) in existing["subjects"].as_object().unwrap() {
		if subject["kind"] == "agent" && bundle["subjects"].get(name).is_none() {
			bundle["subjects"][name] = subject.clone();
		}
	}
	authorization
		.replace(
			tenant,
			current.revision,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.expect("the Tenant policy is replaced");
}
