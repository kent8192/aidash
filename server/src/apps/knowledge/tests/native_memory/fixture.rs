//! Shared native-memory fixture; integration and repository tests use the same ownership.
use super::DatabaseFixture;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{memory::*, registry::EntityRef};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	apps::{execution::serializers::cache_salt::CacheSaltSettings, identity::models::Tenant},
	registry::{Entry, Registry},
	store::Store,
};
use reinhardt::db::orm::Model;
use rstest::fixture;
use serde_json::json;
use uuid::Uuid;

use crate::tenant_roots;

pub(super) fn reference(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
/// The built-in memory provider every Agent uses (ADR 0126); Tenants no
/// longer register their own memory, reranker or tokenizer definitions.
pub(super) fn builtin_memory() -> EntityRef {
	use aidash_domain::registry::bindings::memory_defaults;
	EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	}
}
pub(super) fn entry(kind: &str, id: &str, mut config: serde_json::Value) -> Entry {
	if kind == "agent" {
		let mut bindings = vec![];
		if let Some(provider) = config.get("memory").filter(|value| !value.is_null()) {
			bindings.push(json!({"kind":"memory","target":{"registry_deployment":"aidash://native-memory","id":provider["id"],"version":provider["version"]},"narrow":{}}));
		}
		for source in config
			.get("sources")
			.and_then(|v| v.as_array())
			.into_iter()
			.flatten()
		{
			bindings.push(json!({"kind":"source","target":{"registry_deployment":"aidash://native-memory","id":source["id"],"version":source["version"]},"narrow":{}}));
		}
		config = json!({"model":config["model"],"instructions":config["instructions"],"bindings":bindings,"remove_default":["file_search","file_read"]});
	}
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id,"ja":id},"description":{"en":"fixture"},
		"capabilities":[],"languages":["en","ja"],"config":config})).unwrap()
}
#[fixture]
pub(super) fn bounds() -> Bounds {
	Bounds {
		max_unit_bytes: 8192,
		max_input_bytes: 16384,
		max_units: 16,
		max_candidates: 8,
		max_entities: 8,
		max_evidence: 8,
		max_links: 8,
		max_graph_hops: 3,
		max_graph_visits: 32,
		max_results: 4,
		max_context_tokens: 8192,
		max_model_calls: 4,
		max_retries: 2,
		max_call_seconds: 30,
	}
}
pub(super) async fn setup(database: &DatabaseFixture, bounds: Bounds) -> (Store, Registry, Uuid) {
	setup_endpoint(database, bounds, "http://127.0.0.1:9/v1").await
}
pub(super) async fn setup_endpoint(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
) -> (Store, Registry, Uuid) {
	setup_endpoint_flags(database, bounds, endpoint, (false, false, false)).await
}
/// `setup_endpoint` with a larger model window: the default tools, including
/// the Schedule tools (#557), outgrow the default window for a delegated member.
pub(super) async fn setup_endpoint_window(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	context_window: u32,
) -> (Store, Registry, Uuid) {
	setup_endpoint_policy_with_window(
		database,
		bounds,
		endpoint,
		(
			(false, false, false),
			context_window,
			"deployment_administrator",
		),
		None,
		None,
		None,
	)
	.await
}
pub(super) async fn setup_endpoint_flags(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	flags: (bool, bool, bool),
) -> (Store, Registry, Uuid) {
	setup_endpoint_retention(database, bounds, endpoint, flags, None).await
}
/// Give the Run scenario a real Tenant starter and room for its recall envelope.
pub(super) async fn setup_endpoint_flags_with_window(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	flags: (bool, bool, bool),
	context_window: u32,
) -> (Store, Registry, Uuid) {
	setup_endpoint_policy_with_window(
		database,
		bounds,
		endpoint,
		(flags, context_window, "alice"),
		None,
		None,
		None,
	)
	.await
}
pub(super) async fn setup_endpoint_retention(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	flags: (bool, bool, bool),
	unit_max_age_days: Option<u32>,
) -> (Store, Registry, Uuid) {
	setup_endpoint_decay(database, bounds, endpoint, flags, unit_max_age_days, None).await
}
pub(super) async fn setup_endpoint_decay(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	flags: (bool, bool, bool),
	unit_max_age_days: Option<u32>,
	decay: Option<Decay>,
) -> (Store, Registry, Uuid) {
	setup_endpoint_policy(
		database,
		bounds,
		endpoint,
		flags,
		unit_max_age_days,
		decay,
		None,
	)
	.await
}
pub(super) async fn setup_endpoint_policy(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	flags: (bool, bool, bool),
	unit_max_age_days: Option<u32>,
	decay: Option<Decay>,
	diversity_lambda_millionths: Option<u32>,
) -> (Store, Registry, Uuid) {
	// The default tools, including the Schedule tools (#557), outgrow a
	// window much smaller than this.
	setup_endpoint_policy_with_window(
		database,
		bounds,
		endpoint,
		(flags, 65_536, "deployment_administrator"),
		unit_max_age_days,
		decay,
		diversity_lambda_millionths,
	)
	.await
}

async fn setup_endpoint_policy_with_window(
	database: &DatabaseFixture,
	bounds: Bounds,
	endpoint: &str,
	settings: ((bool, bool, bool), u32, &str),
	unit_max_age_days: Option<u32>,
	decay: Option<Decay>,
	diversity_lambda_millionths: Option<u32>,
) -> (Store, Registry, Uuid) {
	let (flags, context_window, thread_owner) = settings;
	// Built-in Memory fixes its policy (ADR 0126) and Tenants can no longer
	// register their own, so these policy values configure nothing; they stay
	// only for the call sites written against Tenant memory policies.
	let _ = (
		bounds,
		flags,
		unit_max_age_days,
		decay,
		diversity_lambda_millionths,
	);
	let cache_salt = CacheSaltSettings {
		keys: Vec::new(),
		current: None,
	}
	.node_keys("native-memory-fixture")
	.unwrap();
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://native-memory").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(cache_salt);
	let store = aidash_server::semantic::services::memory_recovery::initialize(
		&store,
		database.recovery_directory.path().to_owned(),
	)
	.await
	.unwrap();
	// The model and embedding fixture is a Keyless endpoint on loopback (ADR 0036).
	store.keyless.permit_origin_of(endpoint).unwrap();
	// Every row of a Tenant references its root record (ADR 0050).
	let tenant = Tenant::build()
		.conductor_model(None)
		.goal_judge_model(None)
		.name("acme".to_owned())
		.label(Some("acme".to_owned()))
		.personal(false)
		.created_at(chrono::Utc::now())
		.created_by_kind("deployment_administrator".to_owned())
		.credential_max_seconds(None)
		.default_time_zone(None)
		.finish();
	store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			Tenant::objects().create_with_conn(tx, &tenant).await?;
			Ok(())
		})
		.await
		.unwrap();
	tenant_roots::default_node_in(store.pool.fixture_driver(), "acme").await;
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	aidash_server::database::test_root(async |outside| {
		registry
			.seed(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	// A Bank's home is a Node address, which lengthens every recalled Unit. The
	// window leaves the Run's memory budget room for the two Units the
	// provenance-bound cases read. The Agent binds no memory: every Agent uses
	// Built-in Memory.
	for (kind, id, config) in [
		(
			"model",
			"m",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":endpoint,"context_window":context_window,"provider_max_output_tokens":8192,"reasoning_effort":"high","modalities":["text"],"cost":{}}),
		),
		(
			"embedding",
			"e",
			json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3}),
		),
		(
			"agent",
			"a",
			json!({"model":reference("m"),"instructions":"Use current evidence"}),
		),
	] {
		test_root(async |outside| {
			registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					entry(kind, id, config),
				)
				.await
		})
		.await
		.unwrap();
	}
	let mut bundle: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap();
	// Like `tenants::create`, the first policy holds all built-in Agent subjects,
	// so a later `seed_system` leaves the revision alone.
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&store
			.deployment
			.node(aidash_domain::nodes::NodeName::derived("acme")),
	);
	// Written through the Authorization service so the revision history and the
	// decision log's revision reference exist, as for a real Tenant.
	aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace("acme", 0, bundle, "fixture")
	.await
	.unwrap();
	let thread = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			thread_owner,
			"Memory",
		)
		.await
		.unwrap();
	let administrator = administrator(&store).await;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside,
		&store,
		&administrator,
		thread.id,
		aidash_server::semantic::ConfigureIndex {
			expected_revision: 0,
			spec: aidash_server::semantic::IndexSpec {
				embedding: serde_json::from_value(json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3})).unwrap(),
				vector: aidash_domain::semantic::VectorConfig { provider: "postgres".into(), endpoint: "local".into(), credential_env: None },
				enabled: true, auto_context: false, max_sources: 64, max_results: 4,
				max_result_tokens: 8192, max_input_bytes: 16384, max_image_bytes: 8 * 1024 * 1024, max_images: 256,
			},
		},
	).await)).await.unwrap();
	(store, registry, thread.id)
}
pub(super) fn content(text: &str) -> Content {
	Content {
		mental_model: None,
		text: text.into(),
		kind: Kind::World,
		learning: Learning::Fact,
		verification: Verification::Unverified,
		occurred: None,
		entities: vec![],
		evidence: vec![],
		links: vec![],
	}
}
pub(super) fn mutation(bank: &Bank, change: Change) -> Mutation {
	Mutation {
		operation_id: Uuid::now_v7(),
		provider: builtin_memory(),
		bank: bank.clone(),
		changes: vec![change],
	}
}

/// The Tenant Subject that carries the fixture's memory work. A Deployment
/// Administrator holds no Tenant content authority (#484), so tests act as the
/// Tenant's own Subject, "alice", whom the fixture policy defines and allows.
pub(super) async fn administrator(store: &Store) -> aidash_server::authorization::identity::Actor {
	subject_actor(store, "alice").await
}
/// Another Tenant Subject of the fixture Tenant, for tests whose policy
/// withdraws "alice"'s authority while a reader keeps its own.
pub(super) async fn subject_actor(
	store: &Store,
	subject: &str,
) -> aidash_server::authorization::identity::Actor {
	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	// The Subject uses only Catalog-approved entries (the Deployment
	// Administrator's bypass is gone, #484). A test that approved an entry
	// itself keeps its own approval, so a conflict is not an error here.
	let entries: Vec<(String, String)> =
		sqlx::query_as("SELECT id, version FROM registry WHERE tenant = 'acme'")
			.fetch_all(store.pool.fixture_driver())
			.await
			.unwrap();
	for (id, version) in entries {
		let _ = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				authorization
					.set_catalog(
						outside,
						"acme",
						&aidash_domain::nodes::NodeName::derived("acme"),
						&EntityRef { id, version },
						0,
						true,
						"fixture",
					)
					.await
			},
		))
		.await;
	}
	let issued = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", subject, 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		authorization.authenticate(outside, &issued.token).await
	})
	.await
	.unwrap()
}

/// Gives every fact the mutation adds or corrects without Journal provenance
/// a one-entry range of a completed Run in the bank's Thread, as a Run that
/// learned it would. Derived kinds and facts that cite a Journal keep theirs.
pub(super) async fn with_provenance(store: &Store, mut mutation: Mutation) -> Mutation {
	let lacks = |content: &Content| {
		!content.kind.derived()
			&& !content
				.evidence
				.iter()
				.any(|source| matches!(source, Evidence::JournalRange { .. }))
	};
	if !mutation.changes.iter().any(|change| match change {
		Change::Add { content, .. } | Change::Correct { content, .. } => lacks(content),
		Change::Delete { .. } => false,
	}) {
		return mutation;
	}
	// One Run per bank learned its facts: a replayed or identical write then
	// carries the same request and cites the same Journal range. Concurrent
	// first writes to one bank wait for the Run the first of them creates;
	// other banks do not wait.
	type Key = (Uuid, Option<Uuid>);
	type Proof = std::sync::Arc<tokio::sync::OnceCell<Evidence>>;
	type Proofs = std::sync::Mutex<std::collections::HashMap<Key, Proof>>;
	static PROOFS: std::sync::LazyLock<Proofs> = std::sync::LazyLock::new(Default::default);
	let cell = PROOFS
		.lock()
		.unwrap()
		.entry((mutation.bank.thread, mutation.bank.participant))
		.or_default()
		.clone();
	let proof = cell
		.get_or_init(|| async {
			journal_range(store, completed_run(store, &mutation.bank).await).await
		})
		.await
		.clone();
	for change in &mut mutation.changes {
		if let Change::Add { content, .. } | Change::Correct { content, .. } = change
			&& lacks(content)
		{
			content.evidence.push(proof.clone());
		}
	}
	mutation
}

/// A completed Run of Agent "a" in the bank's Thread, bound to its
/// participant when the bank has one, which recorded nothing yet.
pub(super) async fn completed_run(store: &Store, bank: &Bank) -> Uuid {
	let thread = bank.thread;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Learned facts".into(),
				description: "The Run whose Journal the facts cite".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let run = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let columns = [
		"id",
		"task_id",
		"thread_id",
		"home_node",
		"node",
		"agent_id",
		"agent_version",
		"phase",
		"pending",
		"revision",
		"tenant",
	];
	let mut row = Query::select();
	for value in [
		Expr::value(run),
		Expr::value(task.id),
		Expr::value(thread),
		Expr::value(
			aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
				.to_string(),
		),
		Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
		Expr::value("a"),
		Expr::value("1.0.0"),
		Expr::value("COMPLETED"),
		Expr::value(pending),
		Expr::value(1_i64),
		Expr::value("acme"),
	] {
		row.expr(value);
	}
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert.columns(columns.map(Alias::new)).from_subquery(row);
		},
	)
	.await
	.unwrap();
	if let Some(participant) = bank.participant {
		let mut binding = Query::select();
		for value in [
			Expr::value(run),
			Expr::value(participant),
			Expr::value(1_i64),
			Expr::value(builtin_memory().id),
			Expr::value(builtin_memory().version),
			Expr::value("acme"),
		] {
			binding.expr(value);
		}
		aidash_server::database::native::query(
			&Query::insert()
				.into_table(Alias::new("memory_run_bindings"))
				.columns(
					[
						"run_id",
						"participant_id",
						"participant_revision",
						"provider_id",
						"provider_version",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(binding)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	run
}

/// Records one Journal entry for the completed `run` and returns its range.
/// Built-in Memory admits a fact only with Journal provenance.
pub(super) async fn journal_range(store: &Store, run: Uuid) -> Evidence {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let event = json!({"source":"journal fixture"});
	let digest = aidash_domain::registry::rules::digest(&event);
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(
		&Query::insert()
			.into_table(Alias::new("run_context_events"))
			.columns(["run_id", "seq", "origin", "event", "digest", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(Expr::value(1_i64))
					.expr(Expr::value("appended"))
					.expr(Expr::value(event))
					.expr(Expr::value(digest))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	Evidence::JournalRange {
		run_id: run,
		from_seq: 1,
		through_seq: 1,
	}
}
