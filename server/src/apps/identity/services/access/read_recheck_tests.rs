//! Read checks cost the same however much a Run has read, and a repeated allow
//! adds no Authorization Decision (ADR 0116).
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::authorization::Authorization;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::egress_tests::statements::recorded;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::identity::execution::ExecutionGrant;
use rstest::rstest;
use std::time::Duration;

const DEPLOYMENT: &str = "aidash://origin-fixture";

/// Deliver one record to `run` as a Run Input, the way the writers publish it (ADR 0221).
async fn deliver(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
	kind: &str,
	id: Uuid,
	producer: Option<Uuid>,
	run: Uuid,
) {
	use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};
	let kind = ContentKind::parse(kind).expect("a provenance content kind");
	crate::apps::identity::services::run_inputs::publish(
		tx,
		thread,
		&Publication {
			content: Content::new(kind, id),
			producer,
			audience: Audience::Run(run),
			subnode_handoff: false,
		},
	)
	.await
	.unwrap();
}

/// Record what a Run read after delivering each source to it as a Run Input,
/// as the writers do before a Run can read anything (ADR 0221).
async fn record_delivered_reads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	thread: Uuid,
	sources: &[(String, Uuid)],
) {
	for (kind, id) in sources {
		deliver(&mut *tx, thread, kind, *id, None, run).await;
	}
	crate::apps::identity::models::AuthorizationRunRead::record_sources(tx, run, thread, sources)
		.await
		.unwrap();
}

struct Fixture {
	_database: DatabaseFixture,
	store: Store,
	identity: SubjectIdentity,
	thread: Uuid,
	task: Uuid,
	run: Uuid,
}

/// Everything is allowed, except `deny` when given, as `(subject, action)`.
fn policy(deny: Option<(&str, &str)>) -> Value {
	let mut policies = vec![json!({
		"id":"everything", "effect":"allow", "subjects":{"any":true},
		"actions":["*"], "resources":{"kinds":["*"]}
	})];
	if let Some((subject, action)) = deny {
		policies.push(json!({
			"id":"revoked", "effect":"deny", "subjects":{"ids":[subject]},
			"actions":[action], "resources":{"kinds":["*"]}
		}));
	}
	json!({
		"tenant":"acme",
		"subjects":{"reader":{"kind":"user"},"helper":{"kind":"user"},"viewer":{"kind":"user"}},
		"policies":policies
	})
}

impl Fixture {
	fn driver(&self) -> &sqlx::PgPool {
		self.store.pool.fixture_driver()
	}

	fn use_runner(&mut self, runner: &aidash_integrations::runner::fixture::Fixture) {
		let mut profile = (*self.store.capabilities.0).clone();
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint": runner.endpoint,
				"image": format!("sandbox@sha256:{}", "a".repeat(64)),
				"runtime_class": "fixture",
				"namespace": "fixture"
			}))
			.unwrap(),
		);
		// Task Pod placement stores the Space Base; keep its blobs in a private directory.
		profile.storage = tempfile::tempdir().unwrap().keep();
		self.store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_runner_tls(runner.tls());
	}

	async fn set_policy(&self, expected: i64, deny: Option<(&str, &str)>) {
		self.replace_policy(expected, policy(deny)).await;
	}

	async fn replace_policy(&self, expected: i64, bundle: Value) {
		Authorization {
			pool: self.store.pool.clone(),
		}
		.replace(
			"acme",
			expected,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	}

	async fn access(&self) -> Access {
		Access::begin(&self.store, &self.identity).await.unwrap()
	}

	fn producer_grant(&self) -> aidash_domain::federation::execution::home::Grant {
		aidash_domain::federation::execution::home::Grant {
			id: Uuid::new_v4(),
			task_id: self.task,
			task_revision: 1,
			thread_id: self.thread,
			node_id: "aidash://peer".into(),
			tenant: "acme".into(),
			credential_id: self.identity.credential_id,
			root_subject: "reader".into(),
			subject_chain: vec!["reader".into()],
			inspection: json!({}),
			expires_at: chrono::Utc::now() + chrono::Duration::days(1),
			revoked: false,
			semantic: json!({}),
		}
	}

	/// A Read Recheck under the Run's two-subject chain, as the 30 second loop runs it.
	async fn recheck(&self) -> Result<()> {
		let mut access = self.access().await;
		access.subjects = vec!["reader".into(), "helper".into()];
		let result = access.recheck_run_reads(self.run).await.map(|_| ());
		access.finish(result).await
	}

	/// A person opening the Run's output.
	async fn open(&self) -> Result<()> {
		let mut access = self.access().await;
		let result = access.run_for_interaction(self.run).await.map(|_| ());
		access.finish(result).await
	}

	async fn rows(&self, filter: &str) -> i64 {
		sqlx::query_scalar(&format!(
			"SELECT count(*) FROM authorization_decisions WHERE {filter}"
		))
		.fetch_one(self.driver())
		.await
		.unwrap()
	}

	/// Holds this Tenant's audit lock until the transaction ends.
	async fn hold_audit_lock(&self, tenant: &str) -> crate::database::native::Transaction {
		let mut tx = self
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::advisory_xact(
			tx.as_mut(),
			crate::database::lock_order::LockResource::AdvisoryAuthorizationDecision,
			crate::database::lock_order::LockKey::Text(tenant.to_owned()),
			vec![
				Expr::value(71003202_i32).cast_as("int4").into(),
				reinhardt::query::SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtext"),
					vec![Expr::value(tenant).into()],
				),
			],
		)
		.await
		.unwrap();
		tx
	}
}

/// A Run that read `reads` Messages and one of each other kind of record.
async fn fixture(database: DatabaseFixture, reads: usize) -> Fixture {
	// Memory with sources is readable only next to the withdrawal ledger.
	let ledger = crate::apps::knowledge::repositories::recovery::FileRecovery::new(
		database.recovery_directory.path().join("read-recheck"),
		DEPLOYMENT.into(),
	)
	.unwrap();
	ledger.initialize().await.unwrap();
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap()
	.with_memory_recovery(Some(std::sync::Arc::new(ledger)));
	let driver = store.pool.fixture_driver().clone();
	let home = aidash_domain::nodes::NodeAddress::derived(DEPLOYMENT, "acme");
	let node = home.node.to_string();
	sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ('acme',false,clock_timestamp(),'deployment_administrator')").execute(&driver).await.unwrap();
	sqlx::query(
		"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',clock_timestamp())",
	)
	.bind(&node)
	.execute(&driver)
	.await
	.unwrap();
	sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Default',true,clock_timestamp(),'deployment_administrator')").bind(&node).execute(&driver).await.unwrap();
	Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		"acme",
		0,
		serde_json::from_value(policy(None)).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let thread = Uuid::new_v4();
	let scratch = crate::apps::execution::test_database::fixture_scratch_space(
		&driver, "acme", &node, "reader",
	)
	.await;
	let mut seed_tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(thread),
					Expr::value("acme"),
					Expr::value(node.as_str()),
					Expr::value("Fixture"),
					Expr::value(1_i64),
					Expr::value(scratch),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads (thread_id,tenant,owner_subject) VALUES ($1,'acme','reader')",
	)
	.bind(thread)
	.execute(&driver)
	.await
	.unwrap();
	let credential = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,'acme','reader',$2,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')").bind(credential).bind(vec![1u8;32]).execute(&driver).await.unwrap();
	let task = Uuid::new_v4();
	let read_task = Uuid::new_v4();
	let mut seed_tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	for id in crate::database::lock_order::SortedIds::new([task, read_task])
		.iter()
		.copied()
	{
		crate::database::lock_order::execute_insert_for_mode(
			seed_tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			true,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"thread_id",
							"title",
							"description",
							"status",
							"revision",
							"created_by",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(id),
						Expr::value("acme"),
						Expr::value(thread),
						Expr::value("Fixture"),
						Expr::value("Fixture"),
						Expr::value("COMPLETED"),
						Expr::value(1_i64),
						Expr::value("reader"),
					]);
			},
		)
		.await
		.unwrap();
	}
	let run = Uuid::new_v4();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"pending",
						"revision",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run),
					Expr::value("acme"),
					Expr::value(task),
					Expr::value(thread),
					Expr::value(node.as_str()),
					Expr::value(home.to_string()),
					Expr::value("fixture"),
					Expr::value("1.0.0"),
					Expr::value("COMPLETED"),
					Expr::value(pending),
					Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	let source = Uuid::new_v4();
	sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content) VALUES ($1,'acme',$2,'reader','Fixture')").bind(source).bind(thread).execute(&driver).await.unwrap();
	let mut sources = vec![
		("task".to_owned(), read_task),
		("message".to_owned(), source),
	];
	for _ in 0..reads {
		let message = Uuid::new_v4();
		sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content) VALUES ($1,'acme',$2,'reader','Fixture')").bind(message).bind(thread).execute(&driver).await.unwrap();
		sources.push(("message".to_owned(), message));
	}
	let mut tx = store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::identity::repositories::admission::persist_grant_in(
		&mut *tx,
		&ExecutionGrant {
			run_id: run,
			task_id: task,
			thread_id: thread,
			tenant: "acme".into(),
			credential_id: credential,
			root_subject: "reader".into(),
			subject_chain: vec!["reader".into(), "helper".into()],
		},
	)
	.await
	.unwrap();
	record_delivered_reads(&mut *tx, run, thread, &sources).await;
	tx.commit().await.unwrap();
	Fixture {
		_database: database,
		store,
		identity: SubjectIdentity {
			http_session: None,
			credential_id: credential,
			tenant: "acme".into(),
			subject: "reader".into(),
		},
		thread,
		task,
		run,
	}
}

#[rstest]
#[case::few(10)]
#[case::many(200)]
#[tokio::test]
async fn a_repeated_recheck_writes_nothing_and_takes_no_audit_lock(
	#[future] database: DatabaseFixture,
	#[case] reads: usize,
) {
	// Arrange
	let fixture = fixture(database.await, reads).await;
	fixture.recheck().await.unwrap();
	let written = fixture.rows("coalesced").await;
	assert!(
		written >= 2 * reads as i64,
		"each subject's read of each Message is recorded once: {written}"
	);
	assert_eq!(fixture.rows("NOT coalesced").await, 0);
	let held = fixture.hold_audit_lock("acme").await;

	// Act: the audit lock is taken, so this would wait if it wrote or locked.
	let repeat = tokio::time::timeout(Duration::from_secs(30), fixture.recheck()).await;

	// Assert
	repeat.expect("no audit lock is needed").unwrap();
	held.rollback().await.unwrap();
	assert_eq!(fixture.rows("coalesced").await, written);
}

async fn insert_fixture_model(fixture: &Fixture) {
	let model = json!({
		"id":"model", "version":"1.0.0", "kind":"model",
		"name":{"en":"Model"}, "description":{"en":"Fixture"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','model','1.0.0','model',$1)")
		.bind(model)
		.execute(fixture.driver())
		.await
		.unwrap();
}

/// An unreadable Run or a busy Journal must remain retryable. Once the
/// authorized lookup proves there is no binding, no extraction can start.
#[rstest]
#[tokio::test]
async fn closing_extraction_releases_only_an_ineligible_pending_journal(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::engine_jobs::closing;
	let fx = fixture(database.await, 0).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let settle = async |expire_before_commit: bool| {
		let mut access = fx.access().await;
		access.worker();
		access.use_node(node.clone()).await.unwrap();
		closing::settle_unbound_run(&fx.store, access, fx.run, &node, expire_before_commit).await
	};
	let journal = async || {
		sqlx::query_as::<_, (String, String, bool)>(
			"SELECT journal_state, extraction_outcome, EXISTS (
			    SELECT 1 FROM memory_engine_jobs
			    WHERE input->>'kind'='closing_run' AND input->>'run'=j.run_id::text
			 ) FROM run_context_journals j WHERE run_id=$1",
		)
		.bind(fx.run)
		.fetch_one(fx.driver())
		.await
		.unwrap()
	};
	let expected = |outcome: &str| ("Closed".to_owned(), outcome.to_owned(), false);
	assert_eq!(journal().await, expected("pending"));
	fx.set_policy(1, Some(("reader", "message.read"))).await;
	let (refused, started) = settle(false).await;
	assert!(
		matches!(
			refused,
			Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		),
		"{refused:?}"
	);
	assert!(!started, "authorization must precede the write deadline");
	assert_eq!(journal().await, expected("pending"));
	fx.set_policy(2, None).await;

	let mut held = fx
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::apps::execution::models::context_journal::RunContextJournal::require_events(
		held.as_mut(),
		fx.run,
		crate::database::lock_order::LockMode::Update,
	)
	.await
	.unwrap();
	let (contended, started) = tokio::time::timeout(Duration::from_secs(5), settle(false))
		.await
		.expect("a busy Journal must not hold the worker");
	held.rollback().await.unwrap();
	assert!(
		started,
		"Journal contention must be inside the write deadline"
	);
	let busy = contended.unwrap_err();
	assert!(
		busy.is_transient_database() || matches!(busy, crate::Error::SweepBusy(_)),
		"{busy}"
	);
	assert_eq!(journal().await, expected("pending"));

	// The guarded update succeeded in the transaction, but its clock ran
	// out before commit. A fresh reader must still see a retryable Journal.
	let (expired, started) = settle(true).await;
	assert!(started);
	let error = expired.unwrap_err();
	assert!(error.is_transient_database(), "{error}");
	assert_eq!(journal().await, expected("pending"));

	let (released, started) = settle(false).await;
	released.unwrap();
	assert!(started, "a successful write must be inside the deadline");
	assert_eq!(journal().await, expected("not_applicable"));
	settle(false).await.0.unwrap();
	assert_eq!(journal().await, expected("not_applicable"));
	// A stale scheduling attempt cannot erase Phase 1 progress.
	for outcome in ["partial", "complete"] {
		sqlx::query("UPDATE run_context_journals SET extraction_outcome=$2 WHERE run_id=$1")
			.bind(fx.run)
			.bind(outcome)
			.execute(fx.driver())
			.await
			.unwrap();
		settle(false).await.0.unwrap();
		assert_eq!(journal().await, expected(outcome));
	}
}

/// A closing settlement must retain the same round-trip cost even for a
/// Run that recorded a large binding closure (#2298).
#[rstest]
#[tokio::test]
async fn closing_extraction_statement_count_is_independent_of_registry_pins(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::engine_jobs::closing;
	let fx = fixture(database.await, 0).await;
	insert_fixture_model(&fx).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let measure = async || {
		let mut access = fx.access().await;
		access.worker();
		access.use_node(node.clone()).await.unwrap();
		let ((result, _started), statements) = recorded(closing::settle_unbound_run(
			&fx.store, access, fx.run, &node, false,
		))
		.await;
		result.map(|_| statements)
	};
	let add = async |first: i32, last: i32| {
		for n in first..=last {
			let id = format!("recorded-{n}");
			let entry = json!({
				"id":id, "version":"1.0.0", "kind":"agent",
				"name":{"en":"Fixture"}, "description":{"en":"Fixture"},
				"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"Work","bindings":[],"remove_default":[]}
			});
			sqlx::query(
				"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0','agent',$2)",
			)
			.bind(&id)
			.bind(entry)
			.execute(fx.driver())
			.await
			.unwrap();
			sqlx::query("INSERT INTO authorization_run_registry_reads (tenant,run_id,entry_id,entry_version) VALUES ('acme',$1,$2,'1.0.0')")
				.bind(fx.run).bind(&id).execute(fx.driver()).await.unwrap();
		}
	};
	add(1, 2).await;
	// Compare warm checks so the first audit write cannot mask a new read.
	measure().await.unwrap();
	let few = measure().await.unwrap();
	add(3, 42).await;
	measure().await.unwrap();
	let many = measure().await.unwrap();
	assert!(!few.is_empty());
	assert_eq!(few.len(), many.len(), "{many:#?}");
	let batch = crate::database::lock_order::GatewayLock::Definitions(Default::default());
	assert_eq!(
		many.iter().filter(|s| batch.appears_in(s)).count(),
		1,
		"{many:#?}",
	);
	// Preloading the rows grants no authority to the next reader.
	fx.set_policy(1, Some(("reader", "registry.read"))).await;
	assert!(matches!(
		measure().await,
		Err(crate::Error::ForbiddenBecause(_))
	));
	fx.set_policy(2, None).await;
	measure().await.unwrap();
	// A different version of an existing definition cannot fill a missing pin.
	sqlx::query("UPDATE authorization_run_registry_reads SET entry_version='9.9.9' WHERE run_id=$1 AND entry_id='recorded-2'")
		.bind(fx.run).execute(fx.driver()).await.unwrap();
	assert!(matches!(
		measure().await,
		Err(crate::Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[case::read_recheck(false)]
#[case::person(true)]
#[tokio::test]
async fn the_statement_count_does_not_grow_with_the_reads(
	#[future] database: DatabaseFixture,
	#[case] person: bool,
) {
	// Arrange
	let fixture = fixture(database.await, 10).await;
	let check = async |fixture: &Fixture| {
		let mut access = fixture.access().await;
		if !person {
			access.subjects = vec!["reader".into(), "helper".into()];
		}
		let (result, statements) = recorded(async {
			let result = if person {
				access.run_for_interaction(fixture.run).await
			} else {
				access.recheck_run_reads(fixture.run).await
			};
			result.map(|_| ())
		})
		.await;
		result.unwrap();
		access.finish(Ok(())).await.unwrap();
		statements
	};
	// The first check writes its rows, in batches, and later ones do not.
	check(&fixture).await;
	let few = check(&fixture).await;

	// Act: the same Run with 190 more recorded reads.
	let mut sources = vec![];
	for _ in 0..190 {
		let message = Uuid::new_v4();
		sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content) VALUES ($1,'acme',$2,'reader','Fixture')").bind(message).bind(fixture.thread).execute(fixture.driver()).await.unwrap();
		sources.push(("message".to_owned(), message));
	}
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	record_delivered_reads(&mut *tx, fixture.run, fixture.thread, &sources).await;
	tx.commit().await.unwrap();
	check(&fixture).await;
	let many = check(&fixture).await;

	// Assert
	assert!(!few.is_empty(), "the counter sees statements");
	assert_eq!(few.len(), many.len(), "{many:#?}");
	assert!(many.len() <= 60, "{} statements: {many:#?}", many.len());
}

#[rstest]
#[tokio::test]
async fn publication_reads_the_producer_only_on_conflict(#[future] database: DatabaseFixture) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::{Content, ContentKind};

	let f = fixture(database.await, 0).await;
	let first = finished_run(&f).await;
	let later = finished_run(&f).await;
	let other = private_fixture_thread(&f).await;
	let message = Content::new(ContentKind::Message, Uuid::new_v4());
	let scope = TenancyScope::tenant("acme").unwrap();
	for (thread, producer, reads) in [
		(f.thread, first, 0),
		(f.thread, first, 1),
		// Only the event stream is new. That must not make this Run the producer.
		(other, later, 1),
	] {
		let mut tx = f.store.pool.begin(&scope).await.unwrap();
		let ((), statements) = recorded(deliver(
			&mut *tx,
			thread,
			"message",
			message.id,
			Some(producer),
			f.run,
		))
		.await;
		assert_eq!(
			statements
				.iter()
				.filter(|sql| sql.contains("SELECT") && sql.contains("authorization_publications"))
				.count(),
			reads,
			"{statements:#?}"
		);
		tx.commit().await.unwrap();
	}

	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	let original = run_inputs::ledger(&mut *tx, first).await.unwrap();
	let republisher = run_inputs::ledger(&mut *tx, later).await.unwrap();
	let stream = Content::new(ContentKind::WorkspaceEvents, other);
	assert!(original.outputs.contains(&message));
	assert!(!republisher.outputs.contains(&message));
	assert!(
		run_inputs::published(&mut *tx, stream)
			.await
			.unwrap()
			.is_some()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_delivered_message_event_is_visible_but_an_unaddressed_one_is_not(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 1).await;
	let reader = finished_run(&f).await;
	let mut access = f.access().await;
	let messages: Vec<_> =
		crate::apps::identity::models::AuthorizationRunRead::for_run(&mut **access.tx, f.run)
			.await
			.unwrap()
			.into_iter()
			.filter(|(_, kind, _)| kind == "message")
			.map(|(_, _, id)| id)
			.collect();
	assert_eq!(messages.len(), 2);
	deliver(
		&mut **access.tx,
		f.thread,
		"message",
		messages[0],
		None,
		reader,
	)
	.await;
	for id in &messages {
		crate::apps::execution::models::event_records::append(
			&mut **access.tx,
			Some(f.thread),
			"message.created",
			json!({"id":id}),
		)
		.await
		.unwrap();
	}
	access.finish(Ok(())).await.unwrap();
	let mut access = f.access().await;
	access.read_run = Some(reader);
	let snapshot = access.thread_snapshot(f.thread).await.unwrap();
	let visible: Vec<_> = snapshot
		.events
		.iter()
		.filter(|event| event.kind == "message.created")
		.map(|event| event.data["id"].clone())
		.collect();
	assert_eq!(visible, vec![json!(messages[0])]);
	access.finish(Ok(())).await.unwrap();
	let (allowed, access) = walk_as(&f, reader, reader).await;
	assert!(allowed);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_disclosed_run_is_rechecked_under_the_readers_authority(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let reader = finished_run(&f).await;
	let mut access = f.access().await;
	crate::apps::identity::services::run_inputs::record_run_read(
		&mut **access.tx,
		reader,
		f.thread,
		f.run,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	let (visible, access) = walk_as(&f, reader, reader).await;
	assert!(visible);
	access.finish(Ok(())).await.unwrap();
	f.set_policy(1, Some(("reader", "message.read"))).await;
	let (visible, access) = walk_as(&f, reader, reader).await;
	assert!(!visible);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn direct_task_reads_require_delivery_and_current_producer_authority(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let reader = finished_run(&f).await;
	let mut access = f.access().await;
	access.read_run = Some(reader);
	assert!(
		access
			.task_read(f.task)
			.await
			.is_err_and(|error| error.is_forbidden())
	);
	assert!(access.own_task_read(f.task).await.unwrap().is_err());
	deliver(
		&mut **access.tx,
		f.thread,
		"task",
		f.task,
		Some(f.run),
		reader,
	)
	.await;
	assert_eq!(access.task_read(f.task).await.unwrap().id, f.task);
	access.finish(Ok(())).await.unwrap();

	f.set_policy(1, Some(("reader", "message.read"))).await;
	let mut access = f.access().await;
	access.read_run = Some(reader);
	assert!(
		access
			.task_read(f.task)
			.await
			.is_err_and(|error| error.is_forbidden())
	);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_policy_change_records_once_more(#[future] database: DatabaseFixture) {
	// Arrange
	let fixture = fixture(database.await, 5).await;
	fixture.recheck().await.unwrap();
	let first = fixture.rows("coalesced").await;

	// Act
	fixture.set_policy(1, None).await;
	fixture.recheck().await.unwrap();
	fixture.recheck().await.unwrap();

	// Assert
	assert_eq!(fixture.rows("coalesced").await, first * 2);
	assert_eq!(fixture.rows("coalesced AND revision = 2").await, first);
}

#[rstest]
#[tokio::test]
async fn a_revoked_read_is_refused_and_each_denial_is_recorded(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 5).await;
	fixture.recheck().await.unwrap();

	// Act
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	let first = fixture.recheck().await;
	let second = fixture.recheck().await;

	// Assert
	assert!(
		first.as_ref().is_err_and(|error| error.is_forbidden()),
		"{first:?}"
	);
	assert!(
		second.as_ref().is_err_and(|error| error.is_forbidden()),
		"{second:?}"
	);
	assert_eq!(
		fixture
			.rows(
				"NOT (decision->>'allowed')::boolean AND action = 'message.read' AND NOT coalesced"
			)
			.await,
		// The walk stops at the first denied Message, in each refused request.
		2
	);
}

#[rstest]
#[tokio::test]
async fn a_person_opening_a_run_twice_records_what_they_opened_both_times(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 5).await;

	// Act
	fixture.open().await.unwrap();
	let dependencies = fixture.rows("coalesced").await;
	let opened = fixture.rows("NOT coalesced").await;
	fixture.open().await.unwrap();

	// Assert
	assert!(
		dependencies >= 5,
		"the Messages the Run read: {dependencies}"
	);
	assert!(opened > 0, "what the person opened");
	assert_eq!(fixture.rows("coalesced").await, dependencies);
	assert_eq!(fixture.rows("NOT coalesced").await, opened * 2);
	assert_eq!(
		fixture
			.rows(&format!("coalesced AND run_id = '{}'", fixture.run))
			.await,
		dependencies,
		"a dependency row names the Run whose output was opened"
	);
	assert_eq!(
		fixture.rows("NOT coalesced AND run_id IS NOT NULL").await,
		0
	);
}

#[rstest]
#[tokio::test]
async fn one_request_records_a_hidden_item_once(#[future] database: DatabaseFixture) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	fixture.set_policy(1, Some(("reader", "note.read"))).await;
	let mut access = fixture.access().await;
	let resource = access.resource("note", "hidden", json!({}));

	// Act: a list that filters the same item out twice.
	assert!(!access.decide(&resource, "note.read").await.unwrap());
	assert!(!access.decide(&resource, "note.read").await.unwrap());
	access.finish(Ok(())).await.unwrap();

	// Assert
	assert_eq!(fixture.rows("action = 'note.read'").await, 1);
}

#[rstest]
#[tokio::test]
async fn a_worker_records_its_reads_once_and_every_call_it_starts(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let mut access = fixture.access().await;
	access.read_run = Some(fixture.run);
	access.durable_audit = true;
	let message = access.resource("message", Uuid::new_v4(), json!({}));
	let tool = access.resource("tool", "search", json!({}));

	// Act: the same read in two steps, around two tool calls.
	for _ in 0..2 {
		assert!(access.decide(&message, "message.read").await.unwrap());
		assert!(access.decide(&tool, "tool.invoke").await.unwrap());
	}

	// Assert: each row committed before the effect that the tool call starts.
	assert_eq!(
		fixture.rows("action = 'message.read' AND coalesced").await,
		1
	);
	assert_eq!(
		fixture
			.rows(&format!(
				"action = 'tool.invoke' AND NOT coalesced AND run_id = '{}'",
				fixture.run
			))
			.await,
		2
	);
	access.finish(Ok(())).await.unwrap();
	assert_eq!(fixture.rows("action = 'message.read'").await, 1);
}

#[rstest]
#[tokio::test]
async fn two_simultaneous_checks_write_each_row_once(#[future] database: DatabaseFixture) {
	// Arrange: both find the row missing before either writes it.
	let fixture = fixture(database.await, 1).await;
	let mut first = fixture.access().await;
	let mut second = fixture.access().await;
	let resource = first.resource("message", "shared", json!({}));
	let row = DecisionRow {
		input: first.evaluation("reader", &resource, "message.read"),
		decision: Decision {
			allowed: true,
			reason: "allow".into(),
			matched_policies: vec![],
			effective_roles: Default::default(),
			revision: first.snapshot.revision,
		},
		owner: Some(DecisionOwner::Run(fixture.run)),
		coalesced: true,
	};
	let first_rows = AuthorizationDecision::unrecorded(&mut **first.tx, "acme", vec![row.clone()])
		.await
		.unwrap();
	let second_rows = AuthorizationDecision::unrecorded(&mut **second.tx, "acme", vec![row])
		.await
		.unwrap();
	assert_eq!((first_rows.len(), second_rows.len()), (1, 1));

	// Act
	AuthorizationDecision::append_rows(&mut **first.tx, "acme", &first_rows)
		.await
		.unwrap();
	first.finish(Ok(())).await.unwrap();
	AuthorizationDecision::append_rows(&mut **second.tx, "acme", &second_rows)
		.await
		.unwrap();
	second.finish(Ok(())).await.unwrap();

	// Assert
	assert_eq!(fixture.rows("coalesced").await, 1);
}

#[rstest]
#[tokio::test]
async fn other_tenants_do_not_wait_for_a_tenants_audit_writer(#[future] database: DatabaseFixture) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let held = fixture.hold_audit_lock("another-tenant").await;

	// Act: the writer's own Tenant is free.
	let free = tokio::time::timeout(Duration::from_secs(30), fixture.recheck()).await;
	held.rollback().await.unwrap();

	// Assert
	free.expect("another Tenant's lock does not block this one")
		.unwrap();

	// Arrange: the same Tenant still waits, so a cursor never skips a writer.
	let held = fixture.hold_audit_lock("acme").await;
	fixture.set_policy(1, None).await;

	// Act
	let blocked = tokio::time::timeout(Duration::from_millis(500), fixture.recheck()).await;

	// Assert
	assert!(blocked.is_err(), "a new row waits for the Tenant's lock");
	held.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn the_continuation_check_never_reads_what_the_run_has_read(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 20).await;
	let mut access = fixture.access().await;

	// Act
	let (run, statements) = recorded(access.run_for_continuation(fixture.run)).await;

	// Assert
	assert_eq!(run.unwrap().task_id, fixture.task);
	assert_eq!(access.context["thread_id"], json!(fixture.thread));
	assert!(
		statements
			.iter()
			.all(|statement| !statement.contains("authorization_run_reads")),
		"{statements:#?}"
	);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn the_decision_page_names_the_run(#[future] database: DatabaseFixture) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	fixture.recheck().await.unwrap();

	// Act
	let page = test_root(async |outside| {
		Authorization {
			pool: fixture.store.pool.clone(),
		}
		.decisions(outside, "acme", 0, 5)
		.await
	})
	.await
	.unwrap();

	// Assert
	assert!(!page.is_empty());
	assert!(
		page.iter()
			.all(|row| row["run"] == json!(fixture.run) && row["remote_grant"].is_null()),
		"{page:#?}"
	);
}

/// Adds what the 30 second loop covers for this Run: a command not yet dispatched
/// and a serving Live preview.
async fn running_targets(fixture: &Fixture) -> (Uuid, Uuid) {
	let driver = fixture.driver();
	let area = Uuid::new_v4();
	sqlx::query("INSERT INTO core_execution_scopes (id,tenant,home_node,agent_id,owner,thread_id,state) VALUES ($1,'acme',$2,'fixture','reader',$3,'running')")
		.bind(area).bind(DEPLOYMENT).bind(fixture.thread)
		.execute(driver).await.unwrap();
	let operation = Uuid::new_v4();
	sqlx::query("INSERT INTO core_operations (id,area_id,run_id,tenant,principal,credential_id,subjects,request_key,digest,kind,state,epoch,generation,revision,policy_revision,input,result) VALUES ($1,$2,$3,'acme','reader',$4,$5,$1::text,'digest','shell','prepared',1,1,1,1,'{}','{}')")
		.bind(operation).bind(area).bind(fixture.run).bind(fixture.identity.credential_id).bind(json!(["reader","helper"]))
		.execute(driver).await.unwrap();
	let preview = Uuid::new_v4();
	let now = chrono::Utc::now();
	sqlx::query("INSERT INTO core_live_previews (id,tenant,run_id,port,state,idle_seconds,absolute_seconds,started_at,last_request_at,expires_at) VALUES ($1,'acme',$2,3000,'running',900,7200,$3,$3,$4)")
		.bind(preview).bind(fixture.run).bind(now).bind(now + chrono::Duration::hours(2))
		.execute(driver).await.unwrap();
	(operation, preview)
}

#[rstest]
#[tokio::test]
async fn preview_targets_use_one_read_and_keep_legacy_previews_last(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::capabilities::models::CoreLivePreviews;
	use aidash_application::ports::capabilities::read_recheck::{ReadRecheckRepository, Target};
	use reinhardt::db::orm::Model;

	let fixture = fixture(database.await, 1).await;
	let stale_run = finished_run(&fixture).await;
	let starting_run = finished_run(&fixture).await;
	let [stale, running] = [Uuid::new_v4(), Uuid::new_v4()];
	let now = chrono::Utc::now();
	let mut tx = fixture._database.begin_fixture().await;
	for (id, run, state, reason) in [
		(stale, stale_run, "stale", None),
		(Uuid::new_v4(), fixture.run, "stopped", Some("replaced")),
		(running, fixture.run, "running", None),
		(Uuid::new_v4(), starting_run, "starting", None),
	] {
		let row = CoreLivePreviews::build()
			.id(id)
			.tenant("acme".to_owned())
			.run(run)
			.port(3000)
			.state(state.to_owned())
			.stop_reason(reason.map(str::to_owned))
			.idle_seconds(900)
			.absolute_seconds(7200)
			.started_at(now)
			.last_request_at(now)
			.expires_at(now + chrono::Duration::hours(2))
			.pod_host(None)
			.termination_confirmed(reason.is_some())
			.unconfirmed_since(None)
			.updated_at(now)
			.finish();
		CoreLivePreviews::objects()
			.insert_with_executor(&mut *tx, &row)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let (targets, statements) = recorded(repository.targets()).await;
	assert_eq!(
		targets.unwrap(),
		[Target::LivePreview(running), Target::LivePreview(stale)]
	);
	assert_eq!(
		statements
			.iter()
			.filter(|s| s.contains("core_live_previews"))
			.count(),
		1
	);
}

async fn operation_state(fixture: &Fixture, id: Uuid) -> (String, Value) {
	sqlx::query_as("SELECT state, result FROM core_operations WHERE id=$1")
		.bind(id)
		.fetch_one(fixture.driver())
		.await
		.unwrap()
}

async fn preview_stop(fixture: &Fixture, id: Uuid) -> (String, Option<String>) {
	sqlx::query_as("SELECT state, stop_reason FROM core_live_previews WHERE id=$1")
		.bind(id)
		.fetch_one(fixture.driver())
		.await
		.unwrap()
}

/// The Home a Remote Grant Run came from: a Node on another Deployment.
const HOME_DEPLOYMENT: &str = "aidash://home-fixture";
/// The Home subject the receiver's Peer Mapping maps to the chain root.
const SOURCE_SUBJECT: &str = "home-reader";

fn home_node() -> String {
	aidash_domain::nodes::DeploymentId::parse(HOME_DEPLOYMENT)
		.unwrap()
		.node(aidash_domain::nodes::NodeName::derived("home"))
		.to_string()
}

/// A Remote Grant Run as the receiver holds it.
struct RemoteRun {
	/// The Home's Thread, which has no row on the receiver (#904).
	thread: Uuid,
	/// What the receiver pinned at admission.
	description: aidash_domain::federation::execution::Description,
}

impl RemoteRun {
	/// Rewrites the pinned Description, as if the receiver had admitted this one.
	async fn pin(&self, fixture: &Fixture) {
		sqlx::query("UPDATE authorization_remote_admissions SET description = $1 WHERE id = $2")
			.bind(serde_json::to_value(&self.description).unwrap())
			.bind(fixture.run)
			.execute(fixture.driver())
			.await
			.unwrap();
	}
}

/// The Description a receiver pins when it admits `fixture.run` from the Home.
/// It names no dependency definitions, so the catalog checks are not exercised.
fn admission_description(
	fixture: &Fixture,
	thread: Uuid,
) -> aidash_domain::federation::execution::Description {
	use aidash_domain::{
		federation::execution::{Description, Inspection},
		registry::bindings::{BindingSnapshot, QualifiedRef},
	};
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let now = chrono::Utc::now();
	Description {
		node_handoff: None,
		authorization_details: Vec::new(),
		grant_id: Uuid::new_v4(),
		source_node: home_node(),
		target_node: format!("{DEPLOYMENT}/{node}"),
		source_tenant: "home".into(),
		source_subject: SOURCE_SUBJECT.into(),
		task: aidash_domain::Task {
			id: fixture.task,
			thread_id: thread,
			title: "Fixture".into(),
			description: "Fixture".into(),
			status: aidash_domain::TaskStatus::Running,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "reader".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: now,
		},
		inspection: Inspection {
			task_model: None,
			binding_snapshot: BindingSnapshot {
				task_model: None,
				schema_version: 1,
				agent: QualifiedRef {
					registry_deployment: HOME_DEPLOYMENT.into(),
					id: "fixture".into(),
					version: "1.0.0".into(),
				},
				remote: true,
				bindings: vec![],
				definitions: vec![],
				agent_plugins: vec![],
			},
			generation: None,
			lineage: vec![],
			node_id: format!("{DEPLOYMENT}/{node}"),
			authority_digest: format!("sha256:{}", "a".repeat(64)),
			agent: serde_json::from_value(json!({
				"id":"fixture", "version":"1.0.0", "kind":"agent",
				"name":{"en":"Fixture"}, "description":{"en":"Fixture"}
			}))
			.unwrap(),
			definitions: vec![],
			semantic_memory: 0,
		},
		expires_at: now + chrono::Duration::hours(1),
		semantic: aidash_domain::semantic::remote::Binding::Disabled {},
	}
}

/// Turns `fixture.run` into a Remote Grant Run as the receiver admitted it: its
/// Home is a Node on another Deployment, its Thread exists only there, it has
/// an admission instead of a local grant, and the Peer Mapping its admission
/// came through is enabled. The read journal stays local.
async fn remote_preview(fixture: &Fixture) -> RemoteRun {
	let driver = fixture.driver();
	sqlx::query("DELETE FROM authorization_execution WHERE run_id = $1")
		.bind(fixture.run)
		.execute(driver)
		.await
		.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let thread = Uuid::new_v4();
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(fixture.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("home_node"), home_node())
				.value(Alias::new("thread_id"), thread)
				.and_where(Expr::col("id").eq(Expr::value(fixture.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// Both Federation tool lists name the Live preview tools, so only reads decide here (ADR 0139).
	sqlx::query("INSERT INTO node_registrations (tenant,node,source_node,atomic_transactions,enabled,revision,actor,tool_allowance) VALUES ('acme',$1,$2,false,true,1,'fixture','[\"live_preview_*\"]'::jsonb)")
		.bind(&node).bind(home_node())
		.execute(driver).await.unwrap();
	sqlx::query("INSERT INTO authorization_peer_mappings (tenant,node,source_node,source_subject,credential_id,enabled,revision,actor) VALUES ('acme',$1,$2,$3,$4,true,1,'fixture')")
		.bind(&node).bind(home_node()).bind(SOURCE_SUBJECT).bind(fixture.identity.credential_id)
		.execute(driver).await.unwrap();
	let mut description = admission_description(fixture, thread);
	description.authorization_details = vec![
		aidash_domain::federation::tool_lists::ToolAuthorizationDetail::new(
			&aidash_domain::federation::tool_lists::FederationToolRequest {
				tools: aidash_domain::federation::tool_lists::ToolList::new([
					aidash_domain::federation::tool_lists::ToolPattern::new("live_preview_*")
						.unwrap(),
				])
				.unwrap(),
				hosts: Vec::new(),
			},
		),
	];
	sqlx::query("INSERT INTO authorization_remote_admissions (id,node,source_node,grant_id,task_id,tenant,credential_id,subject_chain,description) VALUES ($1,$2,$3,$4,$5,'acme',$6,$7,$8)")
		.bind(fixture.run).bind(&node).bind(home_node()).bind(description.grant_id).bind(fixture.task)
		.bind(fixture.identity.credential_id).bind(vec!["reader", "helper"])
		.bind(serde_json::to_value(&description).unwrap())
		.execute(driver).await.unwrap();
	RemoteRun {
		thread,
		description,
	}
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_without_receiver_thread(#[future] database: DatabaseFixture) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	let remote = remote_preview(&fixture).await;
	let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id = $1)")
		.bind(remote.thread)
		.fetch_one(fixture.driver())
		.await
		.unwrap();
	assert!(!exists);
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::LivePreview(preview);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	fixture
		.set_policy(1, Some(("helper", "message.read")))
		.await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_stops_when_a_chain_member_loses_read(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::LivePreview(preview);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	fixture
		.set_policy(1, Some(("helper", "message.read")))
		.await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
	assert!(
		test_root(async |outside| repository.stop_refused(outside, target).await)
			.await
			.is_err(),
		"no Runner is configured"
	);
	assert_eq!(
		preview_stop(&fixture, preview).await,
		("stopped".into(), Some("run_authority_revoked".into()))
	);
}

/// The Read Recheck of a Remote Grant Run's preview still judges the Run itself
/// through its admission (#904 drops only the local Thread step): what the
/// receiver revokes there stops the preview.
#[rstest]
#[tokio::test]
async fn remote_preview_recheck_stops_when_the_peer_mapping_is_disabled(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::LivePreview(preview);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	sqlx::query("UPDATE authorization_peer_mappings SET enabled = false, revision = revision + 1 WHERE tenant = 'acme' AND source_node = $1")
		.bind(home_node())
		.execute(fixture.driver())
		.await
		.unwrap();
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
	// The Pod stop of the Run's processes needs a Runner (ADR 0136); the preview row
	// stops regardless.
	assert!(
		test_root(async |outside| repository.stop_refused(outside, target).await)
			.await
			.is_err(),
		"no Runner is configured"
	);
	assert_eq!(
		preview_stop(&fixture, preview).await,
		("stopped".into(), Some("run_authority_revoked".into()))
	);
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_stops_when_the_admission_expires(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	let mut remote = remote_preview(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::LivePreview(preview);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	remote.description.expires_at = chrono::Utc::now() - chrono::Duration::minutes(1);
	remote.pin(&fixture).await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
}

#[rstest]
#[case::run("run.read")]
#[case::task("task.read")]
#[case::memory("memory.read")]
#[tokio::test]
async fn remote_preview_recheck_stops_when_a_chain_member_loses_the_run(
	#[future] database: DatabaseFixture,
	#[case] action: &str,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::LivePreview(preview);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	fixture.set_policy(1, Some(("helper", action))).await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_without_admission_is_unconfirmed(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	sqlx::query("DELETE FROM authorization_remote_admissions WHERE id = $1")
		.bind(fixture.run)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	assert_eq!(
		test_root(async |outside| repository
			.check(outside, Target::LivePreview(preview))
			.await)
		.await
		.unwrap(),
		Outcome::Unconfirmed
	);
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_without_admission_is_withheld_then_stops_at_the_bound(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::{
		capabilities::read_recheck::{self, PERIOD, Schedule},
		ports::capabilities::read_recheck::{Outcome, ReadRecheckRepository, Target},
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	sqlx::query("DELETE FROM authorization_remote_admissions WHERE id = $1")
		.bind(fixture.run)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	assert_eq!(
		test_root(async |outside| repository
			.check(outside, Target::LivePreview(preview))
			.await)
		.await
		.unwrap(),
		Outcome::Unconfirmed
	);
	// Unanswered checks withhold the preview's responses but keep it (ADR 0129).
	let mut schedule = Schedule::default();
	let now = std::time::Instant::now();
	for count in 0..6 {
		test_root(async |outside| {
			read_recheck::pass(outside, &repository, &mut schedule, now + PERIOD * count).await
		})
		.await
		.unwrap();
	}
	let (state, unconfirmed): (String, Option<chrono::DateTime<chrono::Utc>>) =
		sqlx::query_as("SELECT state, unconfirmed_since FROM core_live_previews WHERE id=$1")
			.bind(preview)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	assert_eq!(state, "running");
	assert!(unconfirmed.is_some());
	// Once the wait reaches its bound, the preview stops as `node_unreachable`.
	sqlx::query(
		"UPDATE core_live_previews SET unconfirmed_since = now() - interval '25 hours' WHERE id=$1",
	)
	.bind(preview)
	.execute(fixture.driver())
	.await
	.unwrap();
	test_root(async |outside| {
		read_recheck::pass(outside, &repository, &mut schedule, now + PERIOD * 7).await
	})
	.await
	.unwrap();
	assert_eq!(
		preview_stop(&fixture, preview).await,
		("stopped".into(), Some("node_unreachable".into()))
	);
}

#[rstest]
#[tokio::test]
async fn remote_preview_recheck_with_an_empty_chain_is_unconfirmed(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	remote_preview(&fixture).await;
	sqlx::query("UPDATE authorization_remote_admissions SET subject_chain = '{}' WHERE id = $1")
		.bind(fixture.run)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	assert_eq!(
		test_root(async |outside| repository
			.check(outside, Target::LivePreview(preview))
			.await)
		.await
		.unwrap(),
		Outcome::Unconfirmed
	);
}

#[rstest]
#[case::the_person("reader")]
#[case::only_someone_else_on_the_chain("helper")]
#[tokio::test]
async fn the_loop_stops_what_is_running_when_a_read_is_revoked(
	#[future] database: DatabaseFixture,
	#[case] subject: &str,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	// Arrange: the Run has finished, and its Live preview keeps serving.
	let fixture = fixture(database.await, 3).await;
	let (operation, preview) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert!(
		targets.contains(&Target::Operation(operation)),
		"{targets:?}"
	);
	assert!(
		targets.contains(&Target::LivePreview(preview)),
		"{targets:?}"
	);
	for target in [Target::Operation(operation), Target::LivePreview(preview)] {
		assert_eq!(
			test_root(async |outside| repository.check(outside, target).await)
				.await
				.unwrap(),
			Outcome::Allowed
		);
	}

	// Act
	fixture.set_policy(1, Some((subject, "message.read"))).await;
	let targets = [Target::Operation(operation), Target::LivePreview(preview)];
	for target in targets {
		assert_eq!(
			test_root(async |outside| repository.check(outside, target).await)
				.await
				.unwrap(),
			Outcome::Refused
		);
		assert!(
			test_root(async |outside| repository.stop_refused(outside, target).await)
				.await
				.is_err(),
			"no Runner is configured"
		);
	}

	// Assert
	let (state, result) = operation_state(&fixture, operation).await;
	assert_eq!(state, "withdrawn");
	assert_eq!(result["error"], "AUTHORITY_WITHDRAWN");
	assert_eq!(
		preview_stop(&fixture, preview).await,
		(
			"stopped".to_owned(),
			Some("run_authority_revoked".to_owned())
		)
	);
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert_eq!(targets, vec![Target::RevokedRun(fixture.run)]);
}

#[rstest]
#[tokio::test]
async fn a_run_whose_command_left_background_processes_is_still_rechecked(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	// Arrange: the command ended and left a Background process running in the Pod.
	let fixture = fixture(database.await, 3).await;
	let (operation, _) = running_targets(&fixture).await;
	sqlx::query("UPDATE core_operations SET state='completed', input='{\"runtime\":\"pod\"}', result='{\"left_running\":\"x.left\"}' WHERE id=$1")
		.bind(operation)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert!(
		targets.contains(&Target::Operation(operation)),
		"{targets:?}"
	);

	// Act
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	let checked = test_root(async |outside| {
		repository
			.check(outside, Target::Operation(operation))
			.await
	})
	.await
	.unwrap();
	let stopped = test_root(async |outside| {
		repository
			.stop_refused(outside, Target::Operation(operation))
			.await
	})
	.await;

	// Assert: the refusal marks the Run, which ends the target.
	assert_eq!(checked, Outcome::Refused);
	assert!(stopped.is_err(), "no Runner is configured");
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert!(
		!targets.contains(&Target::Operation(operation)),
		"{targets:?}"
	);
	assert!(
		targets.contains(&Target::RevokedRun(fixture.run)),
		"{targets:?}"
	);
}

/// Place the fixture Task's Pod in its Thread's Scratch Space and return that Space.
async fn task_pod_space(fixture: &Fixture) -> Uuid {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut tx = fixture
		.store
		.control_pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let space = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("scratch_space_id")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(fixture.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let settings = aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings {
		fallback_images: Vec::new(),
		scratch_space_id: space.to_string(),
		image: format!("sandbox@sha256:{}", "a".repeat(64)),
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 2 << 30,
		capacity_bytes: 20 << 30,
		command_slots: 8,
		docker_enabled: false,
		tenant_id: Some("acme".to_string()),
	};
	tx.commit().await.unwrap();
	test_root(async |outside| {
		crate::apps::execution::repositories::task_pods::ensure_base(
			outside,
			&fixture.store,
			"acme",
			space,
		)
		.await
	})
	.await;
	let mut tx = fixture
		.store
		.control_pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::execution::repositories::task_pods::place(
		&fixture.store,
		&mut tx,
		"acme",
		space,
		fixture.task,
		&settings,
	)
	.await
	.unwrap()
	.unwrap();
	tx.commit().await.unwrap();
	space
}

#[rstest]
#[tokio::test]
async fn background_targets_retire_after_runner_proof_and_keep_the_background_id(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let mut fixture = fixture(database.await, 1).await;
	let (operation, _) = running_targets(&fixture).await;
	// Background proof goes to the Run's Task Pod, so place one in the Thread's Space.
	let runner = MockServiceWorker::new();
	runner.start().await;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&runner.url()).await;
	fixture.use_runner(&secure);
	let space = task_pod_space(&fixture).await;
	let pod_uid = Uuid::new_v4();
	let left = format!("{operation}.left");
	sqlx::query("UPDATE core_operations SET state='completed', input=$2, result=$3 WHERE id=$1")
		.bind(operation)
		.bind(json!({"runtime":"pod","scratch_space_id":space}))
		.bind(json!({"left_running":left,"pod_uid":pod_uid}))
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	let expected = json!({"scratch_space_id":space,"run_id":fixture.run,
		"operation_id":operation,"pod_uid":pod_uid});
	let evidence = || {
		let expected = expected.clone();
		rest::post(format!("/v3/tasks/{}/background/ended", fixture.task)).matching(
			move |request| {
				request.body_json::<Value>().is_ok_and(|actual| {
					expected
						.as_object()
						.unwrap()
						.iter()
						.all(|(key, value)| actual.get(key) == Some(value))
				})
			},
		)
	};

	// The first answer is checked and removed before the second is registered.
	runner.handle(
		evidence()
			.expect(1)
			.respond(MockResponse::json(json!({"ended":false}))),
	);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	assert!(runner.all_calls().is_empty());
	test_root(async |outside| repository.maintain_read_recheck_targets(outside).await)
		.await
		.unwrap();
	assert!(
		crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);
	runner.verify();
	runner.reset_handlers();
	runner.handle(
		evidence()
			.expect(1)
			.respond(MockResponse::json(json!({"ended":true}))),
	);
	test_root(async |outside| repository.maintain_read_recheck_targets(outside).await)
		.await
		.unwrap();
	assert!(
		!crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);
	assert_eq!(
		operation_state(&fixture, operation).await.1["left_running"],
		left
	);
}

#[rstest]
#[tokio::test]
async fn a_finished_python_cell_leaves_its_session_in_read_recheck(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 1).await;
	let (operation, _) = running_targets(&fixture).await;
	sqlx::query("UPDATE core_operations SET state='completed', kind='code_interpreter', input='{\"runtime\":\"pod\",\"scratch_space_id\":\"fixture\"}' WHERE id=$1")
		.bind(operation)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	assert!(
		crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);

	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
	assert!(
		test_root(async |outside| repository.stop_refused(outside, target).await)
			.await
			.is_err()
	);
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert!(!targets.contains(&target));
	assert!(targets.contains(&Target::RevokedRun(fixture.run)));
}

/// A handoff carries its Message provenance. The producer's discovery is
/// checked only when the producer itself resumes (#1468 decision 12).
#[rstest]
#[tokio::test]
async fn a_worker_keeps_its_command_after_the_conductor_discovers_a_sibling(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	use aidash_application::ports::federation::registry_reads::RemoteReads;
	let fixture = fixture(database.await, 1).await;
	// Arrange: the Conductor discovered an Agent on a sibling Node of the same
	// Tenant, and the worker read the handoff Message that the Conductor produced.
	let conductor = Uuid::new_v4();
	let conductor_task = Uuid::new_v4();
	let message = Uuid::new_v4();
	let entity = serde_json::from_value(json!({
		"id":"research","version":"1.0.0","kind":"agent",
		"name":{"en":"Research"},"description":{"en":"fixture"},
		"schema":{},"config":{}
	}))
	.unwrap();
	let mut seed = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::database::lock_order::execute_fresh_row(
		&mut *seed,
		crate::database::lock_order::LockResource::Tasks,
		crate::database::lock_order::LockKey::Uuid(conductor_task),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"revision",
					"created_by",
				])
				.values_panic([
					reinhardt::query::Expr::value(conductor_task),
					reinhardt::query::Expr::value("acme"),
					reinhardt::query::Expr::value(fixture.thread),
					reinhardt::query::Expr::value("Conductor"),
					reinhardt::query::Expr::value("Handoff"),
					reinhardt::query::Expr::value("COMPLETED"),
					reinhardt::query::Expr::value(1_i64),
					reinhardt::query::Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	let source = reinhardt::query::Query::select()
		.expr(reinhardt::query::Expr::value(conductor))
		.column("tenant")
		.expr(reinhardt::query::Expr::value(conductor_task))
		.column("thread_id")
		.column("node")
		.column("home_node")
		.expr(reinhardt::query::Expr::value(
			aidash_domain::tool::conductor::ID,
		))
		.expr(reinhardt::query::Expr::value(
			aidash_domain::tool::conductor::VERSION,
		))
		.column("phase")
		.column("pending")
		.column("revision")
		.from("task_executions")
		.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(fixture.run)))
		.to_owned();
	crate::database::lock_order::execute_fresh_row(
		&mut *seed,
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(conductor),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"pending",
					"revision",
				])
				.from_subquery(source);
		},
	)
	.await
	.unwrap();
	seed.commit().await.unwrap();
	sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content) VALUES ($1,'acme',$2,'conductor','Handoff')")
		.bind(message)
		.bind(fixture.thread)
		.execute(fixture.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_run_outputs (run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,'acme',$2,'message',$3)")
		.bind(conductor)
		.bind(fixture.thread)
		.bind(message)
		.execute(fixture.driver())
		.await
		.unwrap();
	let sibling = aidash_domain::nodes::NodeAddress::derived(DEPLOYMENT, "sibling").to_string();
	let mut producer = fixture.access().await;
	producer.read_run = Some(conductor);
	producer
		.track_discovery(
			&[crate::federation::DiscoveredAgent {
				node_id: sibling.clone(),
				entity,
			}],
			&[sibling].into_iter().collect(),
			true,
		)
		.await
		.unwrap();
	producer.finish(Ok(())).await.unwrap();
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	// The Conductor handed the Message to the worker.
	deliver(
		&mut *tx,
		fixture.thread,
		"message",
		message,
		Some(conductor),
		fixture.run,
	)
	.await;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		fixture.run,
		fixture.thread,
		&[("message".to_owned(), message)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// The recipient's chain may not discover that sibling Node.
	fixture
		.set_policy(1, Some(("helper", "federation.discover")))
		.await;
	let mut access = fixture.access().await;
	access.subjects.push("helper".into());
	assert_eq!(
		access
			.rechecking(conductor)
			.remote_reads(conductor)
			.await
			.unwrap(),
		RemoteReads::Unconfirmed,
		"the recorded discovery still gates its own Run"
	);
	access.finish(Ok(())).await.unwrap();

	// Act: the Read Recheck of the worker's running command.
	let (operation, _) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	test_root(async |outside| repository.maintain_read_recheck_targets(outside).await)
		.await
		.unwrap();
	let (state, result) = operation_state(&fixture, operation).await;
	assert_eq!(state, "prepared");
	assert_eq!(result, json!({}));
}

#[rstest]
#[tokio::test]
async fn stdio_sessions_stay_in_read_recheck_until_the_runner_acknowledges_the_stop(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let mut fixture = fixture(database.await, 1).await;
	let runner = MockServiceWorker::new();
	runner.start().await;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&runner.url()).await;
	fixture.use_runner(&secure);
	let mut tx = fixture
		.store
		.control_pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let space_id = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("scratch_space_id")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(fixture.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let space = space_id.to_string();
	let settings = aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings {
		fallback_images: Vec::new(),
		scratch_space_id: space.clone(),
		image: format!("sandbox@sha256:{}", "a".repeat(64)),
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 2 << 30,
		capacity_bytes: 20 << 30,
		command_slots: 8,
		docker_enabled: false,
		tenant_id: Some("acme".to_string()),
	};
	tx.commit().await.unwrap();
	test_root(async |outside| {
		crate::apps::execution::repositories::task_pods::ensure_base(
			outside,
			&fixture.store,
			"acme",
			space_id,
		)
		.await
	})
	.await;
	let mut tx = fixture
		.store
		.control_pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let binding = crate::apps::execution::repositories::task_pods::place(
		&fixture.store,
		&mut tx,
		"acme",
		space_id,
		fixture.task,
		&settings,
	)
	.await
	.unwrap()
	.unwrap();
	tx.commit().await.unwrap();
	let phase = |phase: &'static str| {
		let pool = fixture.store.pool.clone();
		let run = fixture.run;
		async move {
			let mut tx = pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(run)],
				crate::database::lock_order::LockMode::Update,
				true,
				|update| {
					update
						.value(Alias::new("phase"), phase)
						.and_where(Expr::col("id").eq(Expr::value(run)));
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
	};
	phase("READY").await;
	let mut access = fixture.access().await;
	access.subjects = vec!["reader".into(), "helper".into()];
	crate::apps::execution::repositories::operations::pod_sessions::register_stdio(
		&mut access,
		fixture.run,
		&space,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();

	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::StdioSession(fixture.run);
	assert!(
		crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);

	phase("COMPLETED").await;
	let expected = json!({"scratch_space_id": &space, "run_id": fixture.run, "placement": binding});
	let stop = || {
		let expected = expected.clone();
		rest::post(format!("/v3/tasks/{}/runs/stop_sessions", fixture.task)).matching(
			move |request| {
				request.body_json::<Value>().is_ok_and(|actual| {
					expected
						.as_object()
						.unwrap()
						.iter()
						.all(|(key, value)| actual.get(key) == Some(value))
				})
			},
		)
	};
	// The failure is checked and removed before the success is registered.
	runner.handle(
		stop()
			.expect(1)
			.respond(MockResponse::json(json!({"code":"stop_failed"})).with_status(503)),
	);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	assert!(runner.all_calls().is_empty());
	test_root(async |outside| repository.maintain_read_recheck_targets(outside).await)
		.await
		.unwrap();
	runner.verify();
	runner.reset_handlers();
	let restarted = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	assert!(
		crate::database::test_root(async |outside| restarted.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);
	runner.handle(
		stop()
			.expect(1)
			.respond(MockResponse::json(json!({"stopped":[]}))),
	);
	test_root(async |outside| restarted.maintain_read_recheck_targets(outside).await)
		.await
		.unwrap();
	assert!(
		!crate::database::test_root(async |outside| restarted.targets(outside).await)
			.await
			.unwrap()
			.contains(&target)
	);
}

#[rstest]
#[tokio::test]
async fn a_live_preview_that_cannot_be_confirmed_stops_without_blaming_authority(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::capabilities::models::CoreLivePreviews;
	use aidash_application::ports::capabilities::read_recheck::ReadRecheckRepository;
	use chrono::{DateTime, Utc};
	use reinhardt::db::orm::Model;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

	// Arrange
	let fixture = fixture(database.await, 1).await;
	let (_, preview) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	// Hold the gateway's activity update open until the Read Recheck tries to
	// stop this row. A plain read sees the old timestamp while this lock is held.
	let mut gateway = fixture.driver().begin().await.unwrap();
	let pid: i32 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("pg_backend_pid()"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *gateway)
	.await
	.unwrap();
	let activity = Query::update()
		.table(Alias::new("core_live_previews"))
		.value_expr(
			Alias::new("last_request_at"),
			Expr::cust("last_request_at + INTERVAL '60 seconds'"),
		)
		.and_where(Expr::col("id").eq(Expr::value(preview)))
		.returning([Alias::new("last_request_at")])
		.to_string(PostgresQueryBuilder);
	let last_request_at: DateTime<Utc> = sqlx::query_scalar(&activity)
		.fetch_one(&mut *gateway)
		.await
		.unwrap();

	// Act
	let stop = test_root(async |outside| repository.stop_unconfirmed(outside, preview).await);
	tokio::pin!(stop);
	let blocked = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::cust(format!("{pid} = ANY(pg_blocking_pids(pid))")))
		.to_string(PostgresQueryBuilder);
	tokio::select! {
		result = &mut stop => panic!("stop completed while the gateway held the row: {result:?}"),
		result = tokio::time::timeout(Duration::from_secs(10), async {
			loop {
				let waiting: i64 = sqlx::query_scalar(&blocked)
					.fetch_one(fixture.driver())
					.await
					.unwrap();
				if waiting > 0 {
					break;
				}
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		}) => result.expect("the Read Recheck must wait for the gateway"),
	}
	gateway.commit().await.unwrap();
	stop.await.unwrap();

	// Assert
	assert_eq!(
		preview_stop(&fixture, preview).await,
		("stopped".to_owned(), Some("node_unreachable".to_owned()))
	);
	let mut tx = fixture._database.begin_fixture().await;
	let saved = CoreLivePreviews::objects()
		.filter(CoreLivePreviews::field_id().eq(preview))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(saved.last_request_at, last_request_at);
}

struct SuspensionAuthority {
	source: Uuid,
	suspended: bool,
}

#[async_trait::async_trait]
impl aidash_application::ports::accounts::Authority for SuspensionAuthority {
	async fn validate_interactive(&self, _: Uuid, _: Uuid) -> aidash_application::Result<()> {
		panic!("a Task execution uses its original credential")
	}

	async fn validate_origin(&self, source: Uuid) -> aidash_application::Result<()> {
		assert_eq!(source, self.source);
		if self.suspended {
			return Err(aidash_application::Error::AccountSuspended { epoch: 1 });
		}
		Ok(())
	}

	async fn origin_binding(
		&self,
		source: Uuid,
	) -> aidash_application::Result<aidash_domain::accounts::DurableOrigin> {
		self.validate_origin(source).await?;
		Ok(aidash_domain::accounts::DurableOrigin {
			identity_id: source,
			account_id: Some(source),
			suspension_epoch: Some(1),
			source_disable_epoch: Some(0),
		})
	}

	async fn validate_bound_origin(
		&self,
		origin: &aidash_domain::accounts::DurableOrigin,
	) -> aidash_application::Result<()> {
		self.validate_origin(origin.identity_id).await
	}

	async fn resume_suspended_origin(
		&self,
		origin: &aidash_domain::accounts::DurableOrigin,
		epoch: u64,
	) -> aidash_application::Result<Option<aidash_domain::accounts::DurableOrigin>> {
		assert_eq!(epoch, 1);
		self.origin_binding(origin.identity_id).await.map(Some)
	}
}

async fn bind_common_account(fixture: &mut Fixture, suspended: bool) -> Uuid {
	use aidash_application::ports::authorization::dashboard::{AccountPolicy, Issuer};
	use std::sync::Arc;

	let source = Uuid::new_v4();
	let mapping = Uuid::new_v4();
	let issuer = "https://upstream.example.test";
	sqlx::query("INSERT INTO dashboard_identities (id,issuer,subject,last_valid_at) VALUES ($1,$2,'reader',clock_timestamp())")
		.bind(source).bind(issuer).execute(fixture.driver()).await.unwrap();
	sqlx::query("INSERT INTO dashboard_mappings (id,identity_id,tenant,subject,credential_id) VALUES ($1,$2,'acme','reader',$3)")
		.bind(mapping).bind(source).bind(fixture.identity.credential_id)
		.execute(fixture.driver()).await.unwrap();
	sqlx::query("INSERT INTO dashboard_execution_origins (run_id,tenant,identity_id,mapping_id,account_id,suspension_epoch,source_disable_epoch) VALUES ($1,'acme',$2,$3,$2,0,0)")
		.bind(fixture.run).bind(source).bind(mapping).execute(fixture.driver()).await.unwrap();
	fixture.store.pool = fixture
		.store
		.pool
		.clone()
		.with_dashboard_policy(Some(AccountPolicy {
			authority: Some(Arc::new(SuspensionAuthority { source, suspended })),
			issuers: Arc::new(Issuer(issuer.into())),
			personal_tenants: false,
			demo_data: false,
		}));
	source
}

#[rstest]
#[tokio::test]
async fn sign_in_refreshes_identity_and_starts_session_during_run_authority_lease(
	#[future] database: DatabaseFixture,
) {
	use std::sync::{Arc, Mutex};
	use tracing::{Instrument as _, instrument::WithSubscriber as _};

	#[derive(Clone, Default)]
	struct Trace(Arc<Mutex<Vec<u8>>>);

	impl std::io::Write for Trace {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let fixture = fixture(database.await, 1).await;
	let trace = Trace::default();
	let writer = trace.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_max_level(tracing::Level::DEBUG)
		.with_writer(move || writer.clone())
		.finish();
	async {
		sign_in_under_lease(fixture)
			.instrument(tracing::info_span!(
				"http.request",
				request_id = "sign-in-test"
			))
			.await
	}
	.with_subscriber(subscriber)
	.await;

	let log = trace.0.lock().unwrap();
	let log = String::from_utf8_lossy(&log);
	for mode in ["KeyShare", "NoKeyUpdate", "Share"] {
		assert!(
			log.lines().any(|line| {
				line.contains("sign-in-test")
					&& line.contains("dashboard identity lock")
					&& line.contains(&format!("mode={mode}"))
					&& line.contains("wait_us=")
					&& line.contains("held_us=")
			}),
			"missing request timing for {mode}"
		);
	}
}

async fn sign_in_under_lease(mut fixture: Fixture) {
	use crate::apps::identity::models::{DashboardIdentity, DashboardSession};
	use aidash_domain::identity::dashboard::SignIn;

	let identity = bind_common_account(&mut fixture, false).await;
	let mut access = fixture.access().await;
	let run: Uuid = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(fixture.run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	assert_eq!(run, fixture.run);

	let now = chrono::Utc::now();
	let sign_in = SignIn {
		issuer: "https://upstream.example.test".into(),
		subject: "reader".into(),
		auth_time: now,
		verified_email: Some("reader@example.test".into()),
		display_name: Some("Current reader".into()),
	};
	let pool = &fixture.store.pool;
	let registered = tokio::time::timeout(Duration::from_secs(5), async {
		let registered =
			test_root(async |outside| DashboardIdentity::register(outside, pool, &sign_in).await)
				.await?;
		test_root(async |outside| {
			DashboardIdentity::record_valid(outside, pool, registered.id, now, Some(now)).await
		})
		.await?;
		test_root(async |outside| {
			DashboardSession::start(
				outside,
				pool,
				registered.id,
				(vec![1; 32], vec![2; 32]),
				None,
				now,
				3_600,
				None,
			)
			.await
		})
		.await?;
		Ok::<_, crate::Error>(registered)
	})
	.await
	.expect("sign-in must complete while the Run's authority lease is open")
	.unwrap();
	assert_eq!(registered.id, identity);
	assert_eq!(registered.display_name.as_deref(), Some("Current reader"));

	let mut disabling = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let blocked = crate::database::lock_order::query_optional(
		disabling.as_mut(),
		crate::database::lock_order::LockResource::DashboardIdentities,
		vec![crate::database::lock_order::LockKey::Uuid(identity)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("dashboard_identities"))
			.and_where(Expr::col("id").eq(Expr::value(identity)))
			.to_owned(),
		None,
	)
	.await
	.map(|row| row.is_some())
	.unwrap_err();
	assert!(
		blocked.has_database_code("55P03"),
		"expected 55P03, got {blocked:?}"
	);
	disabling.rollback().await.unwrap();
	access.finish(Ok(())).await.unwrap();
	assert!(
		test_root(async |outside| DashboardIdentity::disable_if_current(
			outside, pool, identity, None
		)
		.await)
		.await
		.unwrap()
	);
	let revoked: bool = sqlx::query_scalar(
		"SELECT revoked_at IS NOT NULL FROM dashboard_sessions WHERE identity_id = $1",
	)
	.bind(identity)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	assert!(revoked);
}

/// A request that works in several transactions keeps its browser sign-in. A
/// sign-out between two of them refuses the next one. A durable job outlives
/// the sign-in that started it.
#[rstest]
#[tokio::test]
async fn a_sign_out_between_the_phases_of_a_request_refuses_the_next_phase(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::models::{DashboardIdentity, DashboardSession};
	use crate::apps::knowledge::repositories::access::Lease;
	use crate::semantic::native_memory::SavedLease;

	// Arrange
	let fixture = fixture(database.await, 1).await;
	let now = chrono::Utc::now();
	let pool = &fixture.store.pool;
	let registered = test_root(async |outside| {
		DashboardIdentity::register(
			outside,
			pool,
			&aidash_domain::identity::dashboard::SignIn {
				issuer: "https://upstream.example.test".into(),
				subject: "reader".into(),
				auth_time: now,
				verified_email: None,
				display_name: None,
			},
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		DashboardSession::start(
			outside,
			pool,
			registered.id,
			(vec![1; 32], vec![2; 32]),
			None,
			now,
			3_600,
			None,
		)
		.await
	})
	.await
	.unwrap();
	let session: Uuid =
		sqlx::query_scalar("SELECT id FROM dashboard_sessions WHERE identity_id = $1")
			.bind(registered.id)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	let mut identity = fixture.identity.clone();
	identity.http_session = Some(crate::authorization::identity::HttpSession {
		id: session,
		recheck: aidash_application::ports::accounts::Recheck::Online,
		provider_session: None,
		common_authority: None,
		identity_id: registered.id,
		idle_seconds: 1_800,
		access_expires_at: None,
	});
	let actor = crate::authorization::identity::Actor::Subject(identity);
	let store = &fixture.store;
	let thread = fixture.thread;

	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let saved = Lease::scoped(outside, store, &actor, thread, async |lease| {
				SavedLease::from_scoped(lease)
			})
			.await
			.unwrap();
			saved
				.scoped_boxed(outside, store, thread, |_, _| Box::pin(async { Ok(()) }))
				.await
				.expect("the sign-in is current");

			// Act
			sqlx::query("UPDATE dashboard_sessions SET revoked_at=clock_timestamp() WHERE id=$1")
				.bind(session)
				.execute(fixture.driver())
				.await
				.unwrap();

			// Assert
			let refused = saved
				.scoped_boxed(outside, store, thread, |_, _| Box::pin(async { Ok(()) }))
				.await;
			assert!(
				matches!(refused, Err(crate::Error::Unauthorized)),
				"{refused:?}"
			);
			Lease::scoped_restore(
				outside,
				store,
				saved.authority.clone(),
				thread,
				async |_| Ok(()),
			)
			.await
			.expect("a durable job does not need the sign-in");
		},
	))
	.await;
}

#[rstest]
#[tokio::test]
async fn account_suspension_refuses_running_commands_and_previews(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let mut fixture = fixture(database.await, 1).await;
	bind_common_account(&mut fixture, true).await;
	let (operation, preview) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	for target in [Target::Operation(operation), Target::LivePreview(preview)] {
		assert_eq!(
			test_root(async |outside| repository.check(outside, target).await)
				.await
				.unwrap(),
			Outcome::Refused
		);
	}
}

#[rstest]
#[tokio::test]
async fn memory_maintenance_skips_a_completed_run_whose_identity_was_disabled(
	#[future] database: DatabaseFixture,
) {
	let mut fixture = fixture(database.await, 1).await;
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(fixture.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("home_node"),
					Expr::cust_with_values("? || '/' || node", [Expr::value(DEPLOYMENT)]),
				)
				.and_where(Expr::col("id").eq(Expr::value(fixture.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let source = bind_common_account(&mut fixture, false).await;
	sqlx::query("UPDATE dashboard_identities SET disabled_at=clock_timestamp() WHERE id=$1")
		.bind(source)
		.execute(fixture.driver())
		.await
		.unwrap();
	for (id, kind, config) in [
		(
			"model",
			"model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"fixture",
			"agent",
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work","bindings":[],"remove_default":[]}),
		),
	] {
		sqlx::query(
			"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0',$2,$3)",
		)
		.bind(id)
		.bind(kind)
		.bind(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"config":config}))
		.execute(fixture.driver())
		.await
		.unwrap();
	}
	let participant = Uuid::new_v4();
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::MemoryParticipants,
		vec![crate::database::lock_order::LockKey::Uuid(participant)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"home",
						"tenant",
						"thread_id",
						"principal",
						"agent_id",
						"agent_version",
						"revision",
						"deleted",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(participant),
					Expr::value(DEPLOYMENT),
					Expr::value("acme"),
					Expr::value(fixture.thread),
					Expr::value("reader"),
					Expr::value("fixture"),
					Expr::value("1.0.0"),
					Expr::value(1_i64),
					Expr::value(false),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query("INSERT INTO memory_run_bindings (run_id,tenant,participant_id,provider_id,provider_version,participant_revision) VALUES ($1,'acme',$2,'aidash.memory','1.0.0',1)")
		.bind(fixture.run).bind(participant).execute(fixture.driver()).await.unwrap();
	let run = crate::database::test_root(async |outside| {
		fixture
			.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), fixture.run)
			.await
	})
	.await
	.unwrap();
	let agent =
		aidash_domain::entities::agent_subject(&run.home_node, &run.agent_id, &run.agent_version);
	sqlx::query(
		"UPDATE authorization_execution SET subject_chain=ARRAY['reader',$2] WHERE run_id=$1",
	)
	.bind(run.id)
	.bind(agent)
	.execute(fixture.driver())
	.await
	.unwrap();
	assert!(matches!(
		crate::database::test_root(async |outside| {
			crate::authorization::execution::access_for_run(
				outside,
				&fixture.store,
				&run.metadata(),
				true,
			)
			.await
			.map(|_| ())
		})
		.await,
		Err(Error::CredentialForbidden(
			crate::error::CredentialReason::IdentityDisabled
		))
	));

	crate::semantic::worker::sweep(&fixture.store)
		.await
		.unwrap();

	let scheduled: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM memory_engine_jobs WHERE id=$1)")
			.bind(fixture.run)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	assert!(!scheduled);
	let extracted: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM memory_sources WHERE id=$1)")
			.bind(fixture.run)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	assert!(!extracted);
}

#[rstest]
#[tokio::test]
async fn account_suspension_resume_audits_a_repeated_owner_refusal_once(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::authorization::dashboard::Accounts;
	let mut fixture = fixture(database.await, 1).await;
	let source = bind_common_account(&mut fixture, false).await;
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(fixture.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("control"), "PAUSED")
				.value_expr(
					Alias::new("causes"),
					Expr::cust("jsonb_set(causes,'{current_wait}',jsonb_build_object('kind','account_suspended','detail','account_suspended'),true)"),
				)
				.value_expr(
					Alias::new("pending"),
					Expr::cust("jsonb_set(pending,'{recovery}','{\"account_suspension_epoch\":1}')"),
				)
				.and_where(Expr::col("id").eq(Expr::value(fixture.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	fixture.set_policy(1, Some(("reader", "run.control"))).await;
	let config = crate::config::runtime::Config {
		smtp: None,
		scratch_policy: Default::default(),
		egress_prices: Default::default(),
		deployment: fixture.store.deployment.clone(),
		endpoint: String::new(),
		database_url: fixture._database.url.clone(),
		database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
		expected_database_role: None,
		nats_url: String::new(),

		web_dir: String::new(),
		lease_seconds: 30,
		tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
			aidash_domain::offering::Offering::SelfHosted,
		),
		credential_max_seconds: 90 * 24 * 60 * 60,
		federation: false,
		deployment_key: None,
		demo_data: false,
		oidc: None,
		marketplace: crate::config::marketplace::MarketplaceSettings {
			endpoint: None,
			connections: Vec::new(),
			poll_seconds: 60,
		},
		common_auth: None,
		common_issuers: None,
		sign_in: None,
		tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
		preview: None,
		dashboard_origin: String::new(),
		transaction_seed_key: [7; 32],
		upload_expiry_seconds: 86_400,
	};
	let repository = crate::apps::identity::repositories::dashboard::Repository(
		crate::federation::Federation {
			sandbox: Default::default(),
			registry: crate::registry::Registry::new(
				fixture
					._database
					.connection
					.clone()
					.into_postgres()
					.unwrap(),
				&config.deployment,
			)
			.unwrap(),
			store: fixture.store.clone(),
			config,
			client: reqwest::Client::new(),
			notify: Default::default(),
		},
		None,
	);
	let denials = "action='run.control' AND decision->>'allowed'='false'";
	let check = async |expected_denials| {
		let mut recovery = repository.recovery().await.unwrap();
		assert!(!recovery.resume_original(source, fixture.run).await.unwrap());
		assert_eq!(fixture.rows(denials).await, expected_denials);
		let decisions = fixture.rows("tenant='acme'").await;

		let mut next_pass = repository.recovery().await.unwrap();
		assert!(
			test_root(async |outside| next_pass.waiting(outside, source).await)
				.await
				.unwrap()
				.contains(&fixture.run)
		);
		assert!(
			!next_pass
				.resume_original(source, fixture.run)
				.await
				.unwrap()
		);
		assert_eq!(fixture.rows("tenant='acme'").await, decisions);
	};
	check(1).await;

	let mut bundle = policy(Some(("reader", "run.control")));
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"unrelated", "effect":"deny", "subjects":{"ids":["viewer"]},
		"actions":["run.control"], "resources":{"kinds":["*"]}
	}));
	fixture.replace_policy(2, bundle.clone()).await;
	check(1).await;

	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(fixture.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(fixture.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	check(1).await;

	bundle["policies"][1]["id"] = json!("new-revocation");
	fixture.replace_policy(3, bundle).await;
	check(2).await;
}

#[rstest]
#[tokio::test]
async fn a_recheck_that_only_repeats_adds_no_rows_for_a_running_command(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	// Arrange
	let fixture = fixture(database.await, 3).await;
	let (operation, _) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);
	let written = fixture.rows("true").await;
	assert_eq!(
		fixture.rows("NOT coalesced").await,
		0,
		"every row of a Read Recheck is coalesced"
	);

	// Act
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Allowed
	);

	// Assert
	assert_eq!(fixture.rows("true").await, written);
}

/// The sweep loads a running command on every pass, about every 300 ms. Loading is
/// its Continuation Check, so a pass that only repeats it adds no row.
#[rstest]
#[tokio::test]
async fn a_sweep_pass_that_only_repeats_adds_no_rows_for_a_running_command(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::reconciliation::OperationReconciliationRepository;
	// Arrange: the command's Run is bound to its Working Area, as a started Run is.
	let fixture = fixture(database.await, 1).await;
	// The sweep also rechecks the Run's Agent under its current Catalog Approval.
	insert_fixture_model(&fixture).await;
	let entry: crate::registry::Entry = serde_json::from_value(json!({
		"id":"fixture", "version":"1.0.0", "kind":"agent",
		"name":{"en":"Fixture"}, "description":{"en":"Fixture"},
		"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"Work","bindings":[],"remove_default":[]}
	})).unwrap();
	sqlx::query(
		"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,$2,'agent',$3)",
	)
	.bind(&entry.id)
	.bind(&entry.version)
	.bind(serde_json::to_value(&entry).unwrap())
	.execute(fixture.driver())
	.await
	.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			Authorization {
				pool: fixture.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&crate::registry::EntityRef {
					id: entry.id,
					version: entry.version,
				},
				0,
				true,
				"fixture",
			)
			.await
		},
	))
	.await
	.unwrap();
	let (operation, _) = running_targets(&fixture).await;
	sqlx::query("INSERT INTO core_runs (run_id,tenant,scope_subject,initialized) SELECT $1,'acme',owner,true FROM core_execution_scopes WHERE id=(SELECT area_id FROM core_operations WHERE id=$2)")
		.bind(fixture.run)
		.bind(operation)
		.execute(fixture.driver())
		.await
		.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let pass = async || {
		let snapshot = crate::database::test_root(async |outside| {
			repository.snapshot(outside, operation).await
		})
		.await
		.unwrap();
		let run_id = snapshot.run_id;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				aidash_application::ports::capabilities::reconciliation::in_scope(
					&repository,
					outside,
					&snapshot,
					move |scope, _| {
						Box::pin(async move { scope.load(operation, run_id).await.map(|_| ()) })
					},
				)
				.await
			},
		))
		.await
		.unwrap();
	};
	let before = fixture.rows("true").await;
	pass().await;
	let written = fixture.rows("true").await;
	assert!(written > before, "the first pass records what it allowed");

	// Act
	pass().await;

	// Assert
	assert_eq!(fixture.rows("true").await, written);
}

#[rstest]
#[tokio::test]
async fn a_run_reached_two_ways_in_one_walk_is_checked_once(#[future] database: DatabaseFixture) {
	// Arrange: the Run read `shared` directly and through `between`.
	let fixture = fixture(database.await, 1).await;
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let [shared, between] = [Uuid::new_v4(), Uuid::new_v4()];
	for run in [shared, between] {
		let task = Uuid::new_v4();
		let mut tx = fixture
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			true,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"thread_id",
							"title",
							"description",
							"status",
							"revision",
							"created_by",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(task),
						Expr::value("acme"),
						Expr::value(fixture.thread),
						Expr::value("Fixture"),
						Expr::value("Fixture"),
						Expr::value("COMPLETED"),
						Expr::value(1_i64),
						Expr::value("reader"),
					]);
			},
		)
		.await
		.unwrap();
		crate::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::Update,
			true,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"pending",
							"revision",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(run),
						Expr::value("acme"),
						Expr::value(task),
						Expr::value(fixture.thread),
						Expr::value(node.as_str()),
						Expr::value(DEPLOYMENT),
						Expr::value("fixture"),
						Expr::value("1.0.0"),
						Expr::value("COMPLETED"),
						Expr::value(pending.clone()),
						Expr::value(1_i64),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	// Every Run executes under a grant (ADR 0043).
	for run in [shared, between] {
		let task: Uuid = sqlx::query_scalar("SELECT task_id FROM task_executions WHERE id=$1")
			.bind(run)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
		crate::apps::identity::repositories::admission::persist_grant_in(
			&mut *tx,
			&ExecutionGrant {
				run_id: run,
				task_id: task,
				thread_id: fixture.thread,
				tenant: "acme".into(),
				credential_id: fixture.identity.credential_id,
				root_subject: "reader".into(),
				subject_chain: vec!["reader".into(), "helper".into()],
			},
		)
		.await
		.unwrap();
	}
	for (reader, read) in [
		(fixture.run, shared),
		(fixture.run, between),
		(between, shared),
	] {
		record_delivered_reads(
			&mut *tx,
			reader,
			fixture.thread,
			&[("run".to_owned(), read)],
		)
		.await;
	}
	tx.commit().await.unwrap();
	let mut access = fixture.access().await;

	// Act
	let (result, statements) = recorded(access.recheck_run_reads(fixture.run)).await;

	// Assert
	result.unwrap();
	let human_checks = statements
		.iter()
		.filter(|statement| {
			statement.contains("human_requests") && statement.contains(&shared.to_string())
		})
		.count();
	assert_eq!(human_checks, 1, "{statements:#?}");
	// The read walk binds its Run as a parameter, so count every walk: the
	// reader, `between` and `shared` once each. Walking `shared` again on its
	// second path would make four.
	let walks = statements
		.iter()
		.filter(|statement| statement.contains("authorization_run_reads"))
		.count();
	assert_eq!(walks, 3, "{statements:#?}");
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_failed_walk_is_not_remembered_as_a_pass(#[future] database: DatabaseFixture) {
	// Arrange: a list asks about the same Run twice, under a policy that denies
	// the Message it read. The second question must not pass on the first's visit.
	let fixture = fixture(database.await, 1).await;
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	let mut access = fixture.access().await;

	// Act
	let first = access.run_reads_visible(fixture.run).await.unwrap();
	access.read_verdicts.clear();
	let second = access.run_reads_visible(fixture.run).await.unwrap();

	// Assert
	assert!(!first);
	assert!(!second);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_passed_walk_is_not_reused_under_another_authority(#[future] database: DatabaseFixture) {
	// Arrange: only `helper` has lost the read.
	let fixture = fixture(database.await, 1).await;
	fixture
		.set_policy(1, Some(("helper", "message.read")))
		.await;
	let mut access = fixture.access().await;

	// Act: the same Access, first for `reader` alone and then for the whole chain.
	let alone = access.run_reads_visible(fixture.run).await.unwrap();
	access.subjects = vec!["reader".into(), "helper".into()];
	let chain = access.run_reads_visible(fixture.run).await.unwrap();

	// Assert
	assert!(alone);
	assert!(!chain, "the chain's authority is asked afresh");
	access.finish(Ok(())).await.unwrap();
}

/// One authority serves several calls, as it does for a Tool Batch. The Task a
/// call asks for is refused to the person, and an earlier call on the same
/// authority found a Node silent: the refusal reaches the caller as a refusal,
/// not as that Node's silence, which would be retried as undelivered (#751).
#[rstest]
#[tokio::test]
async fn a_refusal_is_not_blamed_on_a_node_an_earlier_call_found_silent(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	fixture.set_policy(1, Some(("reader", "task.read"))).await;
	let mut access = fixture.access().await;
	access.mark_peer_unavailable("aidash://other/sibling");

	// Act
	let refused = access.task_read(fixture.task).await;
	access.finish(Ok(())).await.unwrap();

	// Assert
	assert!(
		refused.as_ref().is_err_and(|error| error.is_forbidden()),
		"{refused:?}"
	);
}

/// An authority asks other Nodes inside the distribution lock its transaction
/// holds, so a Node of this Deployment reached in process requests none of its
/// own (#751). An authority under a lease holds what the lease holds, and none
/// is claimed once a savepoint rollback may have released it.
#[rstest]
#[tokio::test]
async fn an_authority_reaches_other_nodes_inside_the_distribution_lock_it_holds(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let mut outer = fixture.access().await;
	assert!(
		!outer.reach().1.held(),
		"nothing is held before a lock is taken"
	);

	// Act and assert: a shared lock taken by a Catalog admission is held.
	crate::marketplace::lock_catalog(&mut outer.tx, false)
		.await
		.unwrap();
	assert!(outer.reach().1.held());
	let reach = outer.reach();
	let inner = Access::under_lease(&outer).await.unwrap();
	assert!(
		inner.reach().1.held(),
		"an authority under the lease holds the lease's lock"
	);
	inner.finish(Ok(())).await.unwrap();

	// A savepoint rollback may release it, and the lock is claimed again when it is taken.
	outer.tx.savepoint("probe").await.unwrap();
	outer.tx.rollback_to_savepoint("probe").await.unwrap();
	assert!(!outer.reach().1.held());
	assert!(
		!reach.1.held(),
		"a hold read earlier follows the transaction, as the lock does"
	);
	crate::marketplace::lock_catalog(&mut outer.tx, false)
		.await
		.unwrap();
	assert!(outer.reach().1.held());
	outer.finish(Ok(())).await.unwrap();
}

/// A Run that has finished, with the grant every Run executes under (ADR 0043).
async fn finished_run(fixture: &Fixture) -> Uuid {
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let [run, task] = [Uuid::new_v4(), Uuid::new_v4()];
	let mut seed_tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(task)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"revision",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(task),
					Expr::value("acme"),
					Expr::value(fixture.thread),
					Expr::value("Fixture"),
					Expr::value("Fixture"),
					Expr::value("COMPLETED"),
					Expr::value(1_i64),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"pending",
						"revision",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run),
					Expr::value("acme"),
					Expr::value(task),
					Expr::value(fixture.thread),
					Expr::value(node.as_str()),
					Expr::value(DEPLOYMENT),
					Expr::value("fixture"),
					Expr::value("1.0.0"),
					Expr::value("COMPLETED"),
					Expr::value(pending),
					Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::identity::repositories::admission::persist_grant_in(
		&mut *tx,
		&ExecutionGrant {
			run_id: run,
			task_id: task,
			thread_id: fixture.thread,
			tenant: "acme".into(),
			credential_id: fixture.identity.credential_id,
			root_subject: "reader".into(),
			subject_chain: vec!["reader".into(), "helper".into()],
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run
}

/// Everything is allowed, except `subject` reading the one `resource`.
fn policy_hiding(subject: &str, action: &str, resource: Uuid) -> Value {
	let mut bundle = policy(None);
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"hidden", "effect":"deny", "subjects":{"ids":[subject]},
		"actions":[action], "resources":{"kinds":["*"],"ids":[resource.to_string()]}
	}));
	bundle
}

/// Whether the viewer's own walk over the Run `fixture.run` passes.
async fn viewer_passes(access: &mut Access, fixture: &Fixture) -> bool {
	access.run_reads_visible(fixture.run).await.unwrap()
}

/// What a Remote Grant's producer sees of `message`, a source the grant discloses.
async fn disclosure_passes(
	access: &mut Access,
	grant: &aidash_domain::federation::execution::home::Grant,
	message: Uuid,
	thread: Uuid,
) -> bool {
	let row = crate::apps::workspaces::models::Message::read_in(
		access.tx.as_mut(),
		message,
		thread,
		true,
	)
	.await
	.unwrap()
	.unwrap();
	let producer =
		crate::apps::identity::repositories::remote_grants::reads::Producer::lend(access, grant)
			.await
			.unwrap();
	producer.access.message_visible(&row).await.unwrap()
}

#[rstest]
#[case::discoverable(None, true)]
#[case::undiscoverable(Some(("viewer", "federation.discover")), false)]
#[tokio::test]
async fn a_grant_producers_silence_counts_only_for_a_viewer_who_can_discover_the_node(
	#[future] database: DatabaseFixture,
	#[case] deny: Option<(&str, &str)>,
	#[case] counted: bool,
) {
	use aidash_application::ports::authorization::source::reads::ProducerScope as _;
	use aidash_domain::unconfirmed::{Kind, Tally, Unconfirmed};

	let fixture = fixture(database.await, 1).await;
	fixture.set_policy(1, deny).await;
	let viewer = test_root(async |outside| {
		Authorization {
			pool: fixture.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "viewer", 3600, "fixture")
		.await
	})
	.await
	.unwrap();
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: viewer.credential.id,
		tenant: "acme".into(),
		subject: "viewer".into(),
	};
	let mut access = Access::begin(&fixture.store, &identity).await.unwrap();
	let node = "aidash://peer/silent";
	let grant = fixture.producer_grant();
	access.begin_row();
	let producer = crate::apps::identity::repositories::remote_grants::reads::Producer::lend(
		&mut access,
		&grant,
	)
	.await
	.unwrap();
	// Simulate the dependency walk's terminal outcome under the producer.
	producer.access.mark_peer_unavailable(node);
	assert!(matches!(
		Box::new(producer)
			.finish(Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied
			)))
			.await,
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));

	let mut tally = Tally::new();
	assert!(!tally.settle(
		access.take_row_silence(),
		Kind::Message,
		fixture.thread,
		false
	));
	let expected = Unconfirmed {
		node: node.into(),
		kind: Kind::Message,
		thread_id: fixture.thread,
		count: 1,
	};
	assert_eq!(
		tally.into_entries(),
		counted.then_some(expected).into_iter().collect::<Vec<_>>()
	);
	access.finish(Ok(())).await.unwrap();
}

/// Run X read a Task nobody else read, and produced the Message the viewer's Run
/// read as well as the one a Remote Grant discloses. The viewer's walk and the
/// grant's producer both reach X, one under the viewer's chain and one under the
/// grant's, so each must read X's reads for itself, whichever comes first.
#[rstest]
#[case::the_viewer_first_and_the_grants_root_lost_the_read("helper", "reader", true)]
#[case::the_grant_first_and_the_viewer_lost_the_read("helper", "helper", false)]
#[tokio::test]
async fn a_grants_producer_reads_a_run_for_its_own_chain_whichever_walk_reached_it_first(
	#[future] database: DatabaseFixture,
	#[case] viewer: &str,
	#[case] lost: &str,
	#[case] viewer_first: bool,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let x = finished_run(&fixture).await;
	let [x_only, disclosed] = [Uuid::new_v4(), Uuid::new_v4()];
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(x_only)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"revision",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(x_only),
					Expr::value("acme"),
					Expr::value(fixture.thread),
					Expr::value("Only X"),
					Expr::value("Fixture"),
					Expr::value("COMPLETED"),
					Expr::value(1_i64),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content) VALUES ($1,'acme',$2,'reader','Disclosed')").bind(disclosed).bind(fixture.thread).execute(fixture.driver()).await.unwrap();
	let read: Uuid = sqlx::query_scalar(
		"SELECT resource_id FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='message'",
	)
	.bind(fixture.run)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	record_delivered_reads(&mut *tx, x, fixture.thread, &[("task".to_owned(), x_only)]).await;
	// X produced the Message the viewer's Run read and the one the grant discloses.
	sqlx::query("UPDATE authorization_publications SET producer_run_id=$1 WHERE resource_id=$2")
		.bind(x)
		.bind(read)
		.execute(fixture.driver())
		.await
		.unwrap();
	deliver(&mut *tx, fixture.thread, "message", disclosed, Some(x), x).await;
	for message in [read, disclosed] {
		crate::apps::identity::models::AuthorizationRunOutput::record(
			&mut *tx,
			x,
			fixture.thread,
			"message",
			message,
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	Authorization {
		pool: fixture.store.pool.clone(),
	}
	.replace(
		"acme",
		1,
		serde_json::from_value(policy_hiding(lost, "task.read", x_only)).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let grant = fixture.producer_grant();
	let mut access = fixture.access().await;
	access.subjects = vec![viewer.to_owned()];
	// The viewer's walk is under way when it reaches the grant's output, as in
	// `grant_visible`.
	let outermost = access.reads_idle();
	let _visit = access.authority_read_visit("run", fixture.run);
	let walk = access.begin_read_walk(DecisionOwner::Run(fixture.run), outermost);

	// Act
	let (viewer_sees, grant_sees) = if viewer_first {
		let viewer_sees = viewer_passes(&mut access, &fixture).await;
		let grant_sees = disclosure_passes(&mut access, &grant, disclosed, fixture.thread).await;
		(viewer_sees, grant_sees)
	} else {
		let grant_sees = disclosure_passes(&mut access, &grant, disclosed, fixture.thread).await;
		let viewer_sees = viewer_passes(&mut access, &fixture).await;
		(viewer_sees, grant_sees)
	};

	// Assert: only the chain that lost the read is refused.
	assert_eq!(
		(viewer_sees, grant_sees),
		(lost != viewer, lost != "reader"),
		"viewer, grant"
	);
	access.end_read_walk(walk, Ok(false)).await.unwrap();
	access.finish(Ok(())).await.unwrap();
}

/// Egress refuses a stream from the operation row. When the Runner cannot be
/// asked to stop a command, that row must still say its authority is gone.
#[rstest]
#[tokio::test]
async fn a_command_is_marked_withdrawn_even_when_the_runner_cannot_be_asked(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	// Arrange: the Runner holds the command, and this Store has no Runner to ask.
	let fixture = fixture(database.await, 3).await;
	let (operation, _) = running_targets(&fixture).await;
	sqlx::query(
		"UPDATE core_operations SET state='running', runner_instance='runner-1' WHERE id=$1",
	)
	.bind(operation)
	.execute(fixture.driver())
	.await
	.unwrap();
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);

	// Act
	let stopped = test_root(async |outside| repository.stop_refused(outside, target).await).await;

	// Assert
	assert!(stopped.is_err(), "no Runner could stop it");
	let (state, result) = operation_state(&fixture, operation).await;
	assert_eq!(state, "cancelling");
	assert_eq!(result["error"], "AUTHORITY_WITHDRAWN");
	let targets = crate::database::test_root(async |outside| repository.targets(outside).await)
		.await
		.unwrap();
	assert!(
		!targets.contains(&target),
		"legacy withdrawal handles the operation: {targets:?}"
	);
	assert!(
		targets.contains(&Target::RevokedRun(fixture.run)),
		"the Pod stop remains pending: {targets:?}"
	);
}

/// A Continuation Check or Read Recheck repeats the same question, so its allows
/// add no row. What the Access is asked after it is not part of it.
#[rstest]
#[tokio::test]
async fn what_an_access_is_asked_after_a_check_is_recorded_as_it_is_today(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let mut access = fixture.access().await;

	// Act: the check ends on every path, a refusal included.
	let unknown = access.run_for_continuation(Uuid::new_v4()).await;
	assert!(
		matches!(
			unknown,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		),
		"{unknown:?}"
	);
	assert!(access.recheck_owner.is_none());
	access.run_for_continuation(fixture.run).await.unwrap();
	assert!(access.recheck_owner.is_none());
	access.recheck_run_reads(fixture.run).await.unwrap();
	assert!(access.recheck_owner.is_none());
	let later = access.resource("note", "later", json!({}));
	assert!(access.decide(&later, "note.read").await.unwrap());
	access.finish(Ok(())).await.unwrap();

	// Assert
	assert_eq!(
		fixture.rows("action = 'note.read' AND NOT coalesced").await,
		1
	);
	assert_eq!(fixture.rows("action = 'note.read' AND coalesced").await, 0);
}

async fn private_fixture_thread(f: &Fixture) -> Uuid {
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let private_thread = Uuid::new_v4();
	let scratch = crate::apps::execution::test_database::fixture_scratch_space(
		f.driver(),
		"acme",
		&node,
		"reader",
	)
	.await;
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(private_thread)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(private_thread),
					Expr::value("acme"),
					Expr::value(node.as_str()),
					Expr::value("Subnode"),
					Expr::value(1_i64),
					Expr::value(scratch),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads (thread_id,tenant,owner_subject) VALUES ($1,'acme','reader')",
	)
	.bind(private_thread)
	.execute(f.driver())
	.await
	.unwrap();
	private_thread
}

/// The Thread ranks before its ownership row (#2243). A write that holds the
/// Thread first waits for its other writers; one that already checked the
/// owner is refused instead, and what a page shows locks nothing.
#[rstest]
#[tokio::test]
async fn a_write_check_after_the_owner_never_waits_for_the_thread(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::workspaces::repositories::conducted;
	let f = fixture(database.await, 0).await;
	let mut seed = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		seed.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(f.thread)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("conducted"), Expr::value(true))
				.and_where(Expr::col("id").eq(Expr::value(f.thread)));
		},
	)
	.await
	.unwrap();
	seed.commit().await.unwrap();

	let mut ordered = f.access().await;
	conducted::hold(&mut ordered.tx, f.thread).await.unwrap();
	let thread = ordered.thread(f.thread).await.unwrap();
	ordered.require(&thread, "task.create").await.unwrap();

	let mut late = f.access().await;
	let thread = late.thread(f.thread).await.unwrap();
	let shown = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		late.decide_shown(&thread, "task.create"),
	)
	.await
	.expect("a shown answer waits for no writer")
	.unwrap();
	assert!(shown);
	let refused = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		late.require(&thread, "task.create"),
	)
	.await
	.expect("a late check never waits")
	.unwrap_err();
	assert!(refused.has_database_code("55P03"), "{refused:?}");
	assert!(refused.is_transient_database());
	late.finish::<()>(Err(refused)).await.unwrap_err();
	ordered.finish(Ok(())).await.unwrap();

	let mut again = f.access().await;
	let thread = again.thread(f.thread).await.unwrap();
	again.require(&thread, "task.create").await.unwrap();
	again.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_private_link_is_opened_only_to_recheck_an_actual_delivered_read(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::models::subnodes::SubnodeRecord;
	let f = fixture(database.await, 0).await;
	let link = private_fixture_thread(&f).await;
	let mut access = f.access().await;
	let message = f
		.store
		.message_in(&mut access.tx, link, "reader", "Private delivery", None)
		.await
		.unwrap()
		.id;
	deliver(&mut **access.tx, link, "message", message, None, f.run).await;
	let before = SubnodeRecord::threads_of_run(&mut **access.tx, "acme", f.run)
		.await
		.unwrap();
	assert!(!before.contains(&(link, true)));
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut **access.tx,
		f.run,
		link,
		&[("message".into(), message)],
	)
	.await
	.unwrap();
	let after = SubnodeRecord::threads_of_run(&mut **access.tx, "acme", f.run)
		.await
		.unwrap();
	assert!(after.contains(&(link, true)));
	access.finish(Ok(())).await.unwrap();
	f.recheck().await.unwrap();
}

async fn fixture_subnode(fixture: &Fixture) -> Uuid {
	let id = Uuid::new_v4();
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Subnodes,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"creator_run_id",
						"creator_task_id",
						"creator_agent_id",
						"creator_agent_version",
						"leader_agent_id",
						"leader_agent_version",
						"allowance",
						"thread_id",
						"title",
						"state",
						"created_at",
						"creation_key",
						"creation_fingerprint",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(id))
						.column(Alias::new("tenant"))
						.column(Alias::new("node"))
						.column(Alias::new("id"))
						.column(Alias::new("task_id"))
						.column(Alias::new("agent_id"))
						.column(Alias::new("agent_version"))
						.column(Alias::new("agent_id"))
						.column(Alias::new("agent_version"))
						.expr(Expr::value(json!({"tools":[],"secrets":[]})))
						.column(Alias::new("thread_id"))
						.expr(Expr::value("Fenced"))
						.expr(Expr::value("active"))
						.expr(Expr::cust("now()"))
						.expr(Expr::value("fenced"))
						.expr(Expr::value("fenced"))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").eq(Expr::value(fixture.run)))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	id
}

#[rstest]
#[tokio::test]
async fn a_subnode_members_task_still_walks_the_member_on_replay(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::{Audience, Content, ContentKind, Walk};
	let f = fixture(database.await, 0).await;
	let member = finished_run(&f).await;
	let reader = finished_run(&f).await;
	let audience = Audience::Subnode(fixture_subnode(&f).await);
	let mut access = f.access().await;
	Store::insert_output_in_to(&mut access.tx, member, f.thread, "task", f.task, audience)
		.await
		.unwrap();
	run_inputs::admit(&mut **access.tx, reader, &BTreeSet::from([audience]))
		.await
		.unwrap();
	for recipient in [f.run, reader] {
		let ledger = run_inputs::ledger(&mut **access.tx, recipient)
			.await
			.unwrap();
		assert_eq!(
			ledger.inputs.get(&Content::new(ContentKind::Task, f.task)),
			Some(&Walk::Producer)
		);
	}
	access.finish(Ok(())).await.unwrap();
}

/// The fence a Subnode puts on writes closes between two identical checks, so a
/// repeat must not be answered from what the first one allowed.
#[rstest]
#[tokio::test]
async fn a_write_a_subnode_fences_is_checked_afresh_inside_a_check(
	#[future] database: DatabaseFixture,
) {
	// Arrange: the Run's own Thread is an active Subnode.
	let fixture = fixture(database.await, 1).await;
	fixture_subnode(&fixture).await;
	let mut access = fixture.access().await;
	let thread = access.resource("thread", fixture.thread, json!({}));
	let mut check = access.rechecking(fixture.run);
	assert!(check.decide(&thread, "thread.update").await.unwrap());

	// Act: the Subnode ends in this transaction, which holds its share lock.
	crate::database::native::query(&format!(
		"UPDATE subnodes SET state='dissolved', ended_at=now(), ended_reason='dissolved' \
		 WHERE thread_id='{}'",
		fixture.thread
	))
	.execute(&mut **check.tx)
	.await
	.unwrap();
	let repeat = check.decide(&thread, "thread.update").await;

	// Assert
	assert!(
		repeat.as_ref().is_err_and(|error| error.is_forbidden()),
		"{repeat:?}"
	);
}

#[rstest]
#[tokio::test]
async fn refused_run_stop_is_recovered_after_restart_and_acknowledged_only_on_success(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::{
		capabilities::read_recheck::{self, Schedule},
		ports::capabilities::read_recheck::{ReadRecheckRepository, Target},
	};
	use aidash_integrations::runner::RunnerHttp;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	let fixture = fixture(database.await, 1).await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(fixture.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("home_node"), format!("{DEPLOYMENT}/{node}"))
				.and_where(Expr::col("id").eq(Expr::value(fixture.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let space: Uuid = sqlx::query_scalar("SELECT scratch_space_id FROM threads WHERE id = $1")
		.bind(fixture.thread)
		.fetch_one(fixture.driver())
		.await
		.unwrap();
	let (operation, _) = running_targets(&fixture).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;
	assert!(
		test_root(async |outside| repository
			.stop_refused(outside, Target::Operation(operation))
			.await)
		.await
		.is_err()
	);
	assert_eq!(operation_state(&fixture, operation).await.0, "withdrawn");
	let pending = Target::RevokedRun(fixture.run);
	assert!(
		crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&pending)
	);

	// The old in-memory schedule has been lost; the durable row is still picked up.
	let mut restarted = Schedule::default();
	test_root(async |outside| {
		read_recheck::pass(
			outside,
			&repository,
			&mut restarted,
			std::time::Instant::now(),
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&pending)
	);
	let server = MockServiceWorker::new();
	let calls = Arc::new(AtomicUsize::new(0));
	let observed = calls.clone();
	let run = fixture.run.to_string();
	let scratch = space.to_string();
	server.handle(
		rest::post("/v3/tasks/00000000-0000-0000-0000-000000000004/runs/stop")
			.expect(2)
			.respond_with(move |request| {
				let body: Value = request.body_json().unwrap();
				assert_eq!(body["scratch_space_id"], scratch);
				assert_eq!(body["run_id"], run);
				assert_eq!(body["reason"], "run_authority_revoked");
				if observed.fetch_add(1, Ordering::SeqCst) == 0 {
					MockResponse::json(json!({"code":"runner_unavailable","message":"retry"}))
						.with_status(503)
				} else {
					MockResponse::json(json!({"stopped":["op"]}))
				}
			}),
	);
	server.start().await;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&server.url()).await;
	let runner = RunnerHttp {
		directory: None,
		placement: Some(aidash_integrations::runner::fixture::task_pod(space)),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	let stop = || {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::apps::execution::repositories::operations::stop_pending_run_with_runner(
					outside,
					&fixture.store,
					"acme",
					fixture.run,
					&runner,
				)
				.await
			},
		))
	};
	assert!(stop().await.is_err());
	let stopped_at: Option<chrono::DateTime<chrono::Utc>> =
		sqlx::query_scalar("SELECT stopped_at FROM egress_run_revocations WHERE run_id = $1")
			.bind(fixture.run)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	assert!(stopped_at.is_none());
	stop().await.unwrap();
	let stopped_at: Option<chrono::DateTime<chrono::Utc>> =
		sqlx::query_scalar("SELECT stopped_at FROM egress_run_revocations WHERE run_id = $1")
			.bind(fixture.run)
			.fetch_one(fixture.driver())
			.await
			.unwrap();
	assert!(stopped_at.is_some());
	assert!(
		!crate::database::test_root(async |outside| repository.targets(outside).await)
			.await
			.unwrap()
			.contains(&pending)
	);
	assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Saves `description`'s Request on the Run's admission as a worker boundary does, answering
/// whether it wrote.
async fn save_request(
	fixture: &Fixture,
	description: &aidash_domain::federation::execution::Description,
) -> bool {
	let identity = aidash_domain::identity::execution::ExecutionPrincipal {
		tenant: "acme".into(),
		subject: "reader".into(),
		credential_id: fixture.identity.credential_id,
	};
	let mut tx = fixture
		.store
		.pool
		.begin(&fixture.identity.tenancy().unwrap())
		.await
		.unwrap();
	let saved = crate::apps::identity::repositories::peer_admission::save_tool_request(
		&mut *tx,
		fixture.run,
		&identity,
		&["reader".into(), "helper".into()],
		description,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	saved
}

/// What the checks without a Home connection read now: whether a Live preview is withdrawn,
/// and the egress hosts the Home names.
async fn background_view(
	fixture: &Fixture,
) -> (
	bool,
	Option<Vec<aidash_domain::federation::tool_lists::HostPattern>>,
) {
	use crate::apps::execution::repositories::operations::remote_tools;
	let mut tx = fixture
		.store
		.pool
		.begin(&fixture.identity.tenancy().unwrap())
		.await
		.unwrap();
	let withdrawn = remote_tools::withdrawn(&mut *tx, fixture.run, "live_preview_start")
		.await
		.unwrap();
	let hosts = remote_tools::home_hosts(&mut *tx, DEPLOYMENT, fixture.run)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	(withdrawn, hosts)
}

/// A Request the Home narrows or widens after admission reaches the Read Recheck and egress
/// once a worker boundary has described it (ADR 0139, decision 12).
#[rstest]
#[tokio::test]
async fn a_described_request_reaches_the_checks_without_a_home_connection(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::federation::tool_lists::{
		FederationToolRequest, HostPattern, ToolAuthorizationDetail, ToolList, ToolPattern,
	};
	let fixture = fixture(database.await, 1).await;
	let remote = remote_preview(&fixture).await;
	let described = |tools: &[&str], hosts: &[&str]| {
		let mut description = remote.description.clone();
		description.authorization_details =
			vec![ToolAuthorizationDetail::new(&FederationToolRequest {
				tools: ToolList::new(tools.iter().map(|tool| ToolPattern::new(*tool).unwrap()))
					.unwrap(),
				hosts: hosts
					.iter()
					.map(|host| HostPattern::new(*host).unwrap())
					.collect(),
			})];
		description
	};
	assert_eq!(background_view(&fixture).await, (false, Some(vec![])));
	// The Home no longer asks for Live previews: the running one is withdrawn.
	assert!(save_request(&fixture, &described(&["shell"], &[])).await);
	assert_eq!(background_view(&fixture).await, (true, Some(vec![])));
	// The Home adds them back with a host: the preview stays and egress may reach the host.
	let widened = described(&["live_preview_*"], &["example.com"]);
	assert!(save_request(&fixture, &widened).await);
	assert_eq!(
		background_view(&fixture).await,
		(false, Some(vec![HostPattern::new("example.com").unwrap()]))
	);
	// Described again unchanged, nothing is written.
	assert!(!save_request(&fixture, &widened).await);
	// A Description that no longer matches the admission saves nothing.
	let mut other = described(&["shell"], &[]);
	other.task.title = "Another task".into();
	assert!(!save_request(&fixture, &other).await);
	assert_eq!(
		background_view(&fixture).await,
		(false, Some(vec![HostPattern::new("example.com").unwrap()]))
	);
}

/// Run `reader` walks the reads of Run `run`, as a step's admission does.
async fn walk_as(fixture: &Fixture, reader: Uuid, run: Uuid) -> (bool, Access) {
	let mut access = fixture.access().await;
	access.subjects = vec!["reader".into(), "helper".into()];
	access.read_run = Some(reader);
	let visible = access.run_reads_visible(run).await.unwrap();
	(visible, access)
}

/// A member Run R published a file only it may see (until the Conductor C is delivered it) and
/// recorded that publication among its reads, as rows written before #1430 did. C read R's
/// notice, so C's admission walks R's reads with C as the reader.
async fn conductor_that_read_a_members_notice(fixture: &Fixture) -> (Uuid, Uuid) {
	let member = finished_run(fixture).await;
	let publication = Uuid::new_v4();
	let notice: Uuid = sqlx::query_scalar(
		"SELECT resource_id FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='message' LIMIT 1",
	)
	.bind(fixture.run)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id) VALUES ($1,'acme',$2,'reader','Files',$3,$4)")
		.bind(publication)
		.bind(fixture.thread)
		.bind(format!("team-file-source:{member}"))
		.bind(member)
		.execute(fixture.driver())
		.await
		.unwrap();
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		member,
		fixture.thread,
		&[("message".to_owned(), publication)],
	)
	.await
	.unwrap();
	for message in [publication, notice] {
		crate::apps::identity::models::AuthorizationRunOutput::record(
			&mut *tx,
			member,
			fixture.thread,
			"message",
			message,
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	// The member produced the notice the lead read, so the lead's walk reaches the member.
	sqlx::query("UPDATE authorization_publications SET producer_run_id=$1 WHERE resource_id=$2")
		.bind(member)
		.bind(notice)
		.execute(fixture.driver())
		.await
		.unwrap();
	(member, publication)
}

/// Neither contributor owns the system's combined notice. A read missing from
/// either contributor's ledger must stop the receiver's walk.
#[rstest]
#[tokio::test]
async fn combined_notice_walks_each_contributor(#[future] database: DatabaseFixture) {
	use crate::apps::workspaces::models::{Message as MessageRow, NewMessage, Publisher};
	use aidash_domain::{agent_result::NoticeText, provenance::Audience};
	let fixture = fixture(database.await, 1).await;
	let authors = [finished_run(&fixture).await, finished_run(&fixture).await];
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let texts = [NoticeText::unrecorded("wave").with_producers([authors[0]])];
	let message = MessageRow::publish_message(
		&mut *tx,
		NewMessage {
			thread: fixture.thread,
			sender: "system",
			content: &texts[0].render(),
			key: None,
			publisher: Publisher::notice(&texts, Some(authors[1])),
			cause: None,
		},
		Audience::Run(fixture.run),
	)
	.await
	.unwrap();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		fixture.run,
		fixture.thread,
		&[("message".to_owned(), message.id)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(
		fixture
			.access()
			.await
			.run_reads_visible(fixture.run)
			.await
			.unwrap()
	);
	for author in authors {
		let missing = Uuid::new_v4();
		sqlx::query("INSERT INTO authorization_run_reads (run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,'acme',$2,'message',$3)")
			.bind(author).bind(fixture.thread).bind(missing).execute(fixture.driver()).await.unwrap();
		assert!(
			!fixture
				.access()
				.await
				.run_reads_visible(fixture.run)
				.await
				.unwrap()
		);
		sqlx::query("DELETE FROM authorization_run_reads WHERE run_id=$1 AND resource_id=$2")
			.bind(author)
			.bind(missing)
			.execute(fixture.driver())
			.await
			.unwrap();
	}
}

/// Before any Run records a read of a combined notice, direct message visibility
/// (`message_visible` via uncached `Reads`, batched `prepare_outputs`, and cached
/// `prepare_state_messages` / `state_producers`) must still walk every contributor
/// in `relay_runs` while keeping independent messages visible and without falsely
/// assigning `authorization_run_outputs` ownership to contributors (#2205).
#[rstest]
#[tokio::test]
async fn combined_notice_first_read_visibility_walks_each_contributor(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::workspaces::models::{Message as MessageRow, NewMessage, Publisher};
	use aidash_domain::{agent_result::NoticeText, provenance::Audience};
	let fixture = fixture(database.await, 1).await;
	let authors = [finished_run(&fixture).await, finished_run(&fixture).await];
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let texts = [NoticeText::unrecorded("combined-canary").with_producers([authors[0]])];
	let combined = MessageRow::publish_message(
		&mut *tx,
		NewMessage {
			thread: fixture.thread,
			sender: "system",
			content: &texts[0].render(),
			key: None,
			publisher: Publisher::notice(&texts, Some(authors[1])),
			cause: None,
		},
		Audience::Thread(fixture.thread),
	)
	.await
	.unwrap();
	let independent = MessageRow::publish_message(
		&mut *tx,
		NewMessage {
			thread: fixture.thread,
			sender: "system",
			content: "independent-visible",
			key: None,
			publisher: Publisher::System,
			cause: None,
		},
		Audience::Thread(fixture.thread),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Neither contributor owns a row in authorization_run_outputs.
	let ownership_rows: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_run_outputs WHERE resource_kind='message' AND resource_id=$1",
	)
	.bind(combined.id)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	assert_eq!(ownership_rows, 0);

	// Initially both messages are directly visible before any Run read is recorded.
	assert!(
		fixture
			.access()
			.await
			.message_visible(&combined)
			.await
			.unwrap()
	);
	assert!(
		fixture
			.access()
			.await
			.message_visible(&independent)
			.await
			.unwrap()
	);

	// Revoking either contributor's source BEFORE first direct read must hide the
	// combined message across both uncached and state-preloaded visibility lookups,
	// while the independent message stays visible.
	for author in authors {
		let missing = Uuid::new_v4();
		sqlx::query("INSERT INTO authorization_run_reads (run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,'acme',$2,'message',$3)")
			.bind(author)
			.bind(fixture.thread)
			.bind(missing)
			.execute(fixture.driver())
			.await
			.unwrap();

		// 1. Uncached Reads::producers path.
		let mut direct = fixture.access().await;
		assert!(
			!direct.message_visible(&combined).await.unwrap(),
			"uncached first-read visibility must walk revoked contributor {author}"
		);
		assert!(direct.message_visible(&independent).await.unwrap());

		// 2. Cached prepare_state_messages / state_producers & prepare_outputs path.
		let mut preloaded = fixture.access().await;
		preloaded
			.prepare_state_messages(&[combined.clone(), independent.clone()])
			.await
			.unwrap();
		assert!(
			!preloaded.message_visible(&combined).await.unwrap(),
			"preloaded first-read visibility must walk revoked contributor {author}"
		);
		assert!(preloaded.message_visible(&independent).await.unwrap());

		sqlx::query("DELETE FROM authorization_run_reads WHERE run_id=$1 AND resource_id=$2")
			.bind(author)
			.bind(missing)
			.execute(fixture.driver())
			.await
			.unwrap();
	}
}

#[rstest]
#[tokio::test]
async fn refresh_drops_an_interrupted_members_read_walk(#[future] database: DatabaseFixture) {
	use aidash_application::ports::authorization::visibility::provenance::ReadProvenanceScope as _;

	// The member wrote this publication. The worker has never received it.
	let fixture = fixture(database.await, 1).await;
	let (member, publication) = conductor_that_read_a_members_notice(&fixture).await;
	let mut access = fixture.access().await;
	access.read_run = Some(fixture.run);
	let opened = Uuid::new_v4();
	access
		.recheck_threads
		.push(std::sync::Arc::new(std::collections::BTreeSet::from([
			opened,
		])));
	{
		let mut scope = crate::bootstrap::run_visibility_scope(&mut access);
		let message = scope
			.source_message(publication, fixture.thread)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(scope.enter_run(member), None);
		let _ = message;
	};
	assert_eq!(access.walking_run, Some(member));
	assert!(access.recheck_reaches(opened));

	// A cancelled walk never reached leave_run or close_run_reads. Resume the original worker.
	access.refresh_execution(fixture.run).await.unwrap();

	assert_eq!(access.read_run, Some(fixture.run));
	assert_eq!(access.walking_run, None);
	assert!(!access.recheck_reaches(opened));
	assert!(access.run_reads_visible(fixture.run).await.unwrap());
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_members_own_file_publication_does_not_stop_the_conductors_admission(
	#[future] database: DatabaseFixture,
) {
	// Arrange: the Conductor was never delivered the member's publication.
	let fixture = fixture(database.await, 1).await;
	conductor_that_read_a_members_notice(&fixture).await;

	// Act
	let (visible, access) = walk_as(&fixture, fixture.run, fixture.run).await;

	// Assert
	assert!(visible, "{:?}", access.read_block);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_publication_another_run_read_still_binds_that_run(#[future] database: DatabaseFixture) {
	// Arrange: the Conductor itself read the publication, which it was not delivered.
	let fixture = fixture(database.await, 1).await;
	let (_, publication) = conductor_that_read_a_members_notice(&fixture).await;
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		fixture.run,
		fixture.thread,
		&[("message".to_owned(), publication)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Act
	let (visible, access) = walk_as(&fixture, fixture.run, fixture.run).await;

	// Assert: only a Run's own writes are skipped, never another Run's records.
	assert!(!visible);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_deleted_read_fails_the_step_and_a_denied_one_pauses_it_each_naming_its_check(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::authorization::guard::RunRefusal;
	// Arrange: the Run read a message that is then deleted.
	let fixture = fixture(database.await, 0).await;
	let deleted: Uuid = sqlx::query_scalar(
		"SELECT resource_id FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='message' LIMIT 1",
	)
	.bind(fixture.run)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	sqlx::query("DELETE FROM messages WHERE id=$1")
		.bind(deleted)
		.execute(fixture.driver())
		.await
		.unwrap();

	// Act
	let (visible, mut access) = walk_as(&fixture, fixture.run, fixture.run).await;
	let removed = access.run_refusal().unwrap();
	access.finish(Ok(())).await.unwrap();

	// Assert: no person can bring the message back, so the step fails and does not pause.
	assert!(!visible);
	assert_eq!(
		removed,
		RunRefusal::Removed {
			check: "message read".into()
		}
	);
}

#[rstest]
#[tokio::test]
async fn a_read_the_policy_denies_pauses_the_step_naming_its_check(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::authorization::guard::RunRefusal;
	// Arrange
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "message.read")))
		.await;

	// Act
	let (visible, mut access) = walk_as(&fixture, fixture.run, fixture.run).await;
	let refusal = access.run_refusal().unwrap();
	access.finish(Ok(())).await.unwrap();

	// Assert: a change of the policy lifts it, so the Run pauses for a person.
	assert!(!visible);
	assert_eq!(
		refusal,
		RunRefusal::Authority {
			check: "message read".into()
		}
	);
}

#[rstest]
#[case::unscoped(false)]
#[case::scoped(true)]
#[tokio::test]
async fn run_message_replay_keeps_one_exact_publisher(
	#[future] database: DatabaseFixture,
	#[case] track_read: bool,
) {
	let fx = fixture(database.await, 0).await;
	let scope = TenancyScope::tenant("acme").unwrap();
	let run =
		crate::database::test_root(async |outside| fx.store.run(outside, &scope, fx.run).await)
			.await
			.unwrap()
			.metadata();
	let key = "publisher-replay";
	for _ in 0..2 {
		fx.store
			.message_from_run(&scope, &run, "helper", "report", key, track_read)
			.await
			.unwrap();
		let rows: Vec<(Uuid, Uuid, String, Uuid)> = sqlx::query_as(
			"SELECT o.run_id, o.thread_id, o.resource_kind, o.resource_id
			 FROM messages m JOIN authorization_run_outputs o ON o.resource_id=m.id
			 WHERE m.idempotency_key=$1 AND m.run_id=o.run_id AND m.tenant=o.tenant",
		)
		.bind(key)
		.fetch_all(fx.driver())
		.await
		.unwrap();
		assert_eq!(
			rows,
			vec![(
				fx.run,
				fx.thread,
				"message".into(),
				crate::apps::workspaces::models::Message::keyed_id(fx.thread, key)
			)]
		);
	}
}

#[rstest]
#[tokio::test]
async fn thread_admission_waits_for_a_concurrent_post(#[future] database: DatabaseFixture) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};
	let fx = fixture(database.await, 0).await;
	let scope = TenancyScope::tenant("acme").unwrap();
	let mut writer = fx.store.pool.begin(&scope).await.unwrap();
	let mut reader = fx.store.pool.begin(&scope).await.unwrap();
	let id = Uuid::new_v4();
	let audience = Audience::Thread(fx.thread);
	// The event stream exists. Neither transaction can see the other's insert.
	let run = Uuid::new_v4();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Ready(Default::default()),
		&Default::default(),
	)
	.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		reader.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run),
					Expr::value("acme"),
					Expr::value(Uuid::new_v4()),
					Expr::value(fx.thread),
					Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
					Expr::value(DEPLOYMENT),
					Expr::value("reader"),
					Expr::value("1"),
					Expr::value("READY"),
					Expr::value("ACTIVE"),
					Expr::value(pending),
				]);
		},
	)
	.await
	.unwrap();
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("messages"))
			.columns(["id", "tenant", "thread_id", "sender", "content"].map(Alias::new))
			.values_panic([
				Expr::value(id),
				Expr::value("acme"),
				Expr::value(fx.thread),
				Expr::value("reader"),
				Expr::value("concurrent post"),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *writer)
	.await
	.unwrap();
	let edges = run_inputs::publish(
		&mut *writer,
		fx.thread,
		&Publication {
			content: Content::new(ContentKind::Message, id),
			audience,
			producer: None,
			subnode_handoff: false,
		},
	)
	.await
	.unwrap();
	assert!(edges.is_empty());
	let audiences = BTreeSet::from([audience]);
	{
		let admission = run_inputs::admit(&mut *reader, run, &audiences);
		tokio::pin!(admission);
		assert!(
			tokio::time::timeout(Duration::from_millis(200), &mut admission)
				.await
				.is_err()
		);
		writer.commit().await.unwrap();
		tokio::time::timeout(Duration::from_secs(5), admission)
			.await
			.unwrap()
			.unwrap();
	}
	reader.commit().await.unwrap();
	assert_eq!(recipients_of(&fx, "message", id).await, vec![run]);
}

#[rstest]
#[tokio::test]
async fn remote_post_reaches_only_the_task_origin_even_after_thread_admission(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::Audience;

	let fx = fixture(database.await, 0).await;
	let origin = finished_run(&fx).await;
	record_task_origin(&fx, fx.task, origin).await;
	admit_card(&fx, fx.thread, fx.run).await;

	let mut tx = fx
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let attachments = [Uuid::new_v4(), Uuid::new_v4()];
	let post = crate::store::RemotePost {
		task: fx.task,
		attachments: &attachments,
	};
	let (result, statements) = recorded(fx.store.remote_message_in(
		&mut tx,
		fx.thread,
		"peer",
		"private reply",
		"peer-reply",
		post,
	))
	.await;
	let (message, inserted) = result.unwrap();
	assert!(inserted);
	// The live Thread lock is still required. Neither the Message nor its
	// attachments should make another trip to read the Thread's Tenant.
	assert_eq!(
		statements
			.iter()
			.filter(|sql| sql.contains("threads") && !sql.contains("INSERT"))
			.count(),
		1,
		"{statements:#?}"
	);
	run_inputs::admit(
		&mut *tx,
		fx.run,
		&std::collections::BTreeSet::from([Audience::Thread(fx.thread)]),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	assert_eq!(
		recipients_of(&fx, "message", message.id).await,
		vec![origin]
	);
	for attachment in attachments {
		assert_eq!(
			recipients_of(&fx, "attachment", attachment).await,
			vec![origin]
		);
	}
}

/// The Task `task` was created by the Run `source`.
async fn record_task_origin(fixture: &Fixture, task: Uuid, source: Uuid) {
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("authorization_task_origins"))
			.columns(
				[
					"task_id",
					"source_run_id",
					"tenant",
					"root_subject",
					"subject_chain",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(task))
					.expr(Expr::value(source))
					.expr(Expr::value("acme"))
					.expr(Expr::value("reader"))
					.expr(crate::database::text_array(["reader", "helper"]))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(fixture.driver())
	.await
	.unwrap();
}

/// `thread` becomes a receiving Card whose admitted Run is `run`.
async fn admit_card(fixture: &Fixture, thread: Uuid, run: Uuid) {
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("incoming_admission"), Expr::value(run))
				.and_where(Expr::col("id").eq(Expr::value(thread)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// The Runs that received one record as a Run Input.
async fn recipients_of(fixture: &Fixture, kind: &str, id: Uuid) -> Vec<Uuid> {
	sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("authorization_run_inputs"))
			.and_where(Expr::col("resource_kind").eq(Expr::value(kind)))
			.and_where(Expr::col("resource_id").eq(Expr::value(id)))
			.order_by(Alias::new("run_id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(fixture.driver())
	.await
	.unwrap()
}

/// A Run admitted from a peer: its Task and Thread IDs are the Home's.
async fn peer_admission(fixture: &Fixture, home_thread: Uuid) -> Uuid {
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let run = Uuid::new_v4();
	let mut tx = fixture
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"pending",
						"revision",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value("acme"))
						.expr(Expr::value(Uuid::new_v4()))
						.expr(Expr::value(home_thread))
						.expr(Expr::value(node))
						.expr(Expr::value(DEPLOYMENT))
						.expr(Expr::value("fixture"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(pending))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run
}

async fn run_inputs_of(fixture: &Fixture, run: Uuid, kind: &str) -> Vec<Uuid> {
	sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("resource_id"))
			.from(Alias::new("authorization_run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("resource_kind").eq(Expr::value(kind)))
			.order_by(Alias::new("resource_id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(fixture.driver())
	.await
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn a_peer_task_id_published_elsewhere_refuses_the_admission(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};

	let fx = fixture(database.await, 0).await;
	let home = Uuid::new_v4();
	let admission = peer_admission(&fx, home).await;
	let scope = TenancyScope::tenant("acme").unwrap();
	// A local Task of the same Tenant on a local Thread.
	let local = Uuid::new_v4();
	let mut tx = fx.store.pool.begin(&scope).await.unwrap();
	run_inputs::publish(
		&mut *tx,
		fx.thread,
		&Publication {
			content: Content::new(ContentKind::Task, local),
			producer: None,
			audience: Audience::Run(fx.run),
			subnode_handoff: false,
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// A Task of another Tenant, which this Tenant cannot see.
	let foreign = Uuid::new_v4();
	for statement in [
		Query::insert()
			.into_table(Alias::new("tenants"))
			.columns(["name", "personal", "created_at", "created_by_kind"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value("other"))
					.expr(Expr::value(false))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::value("deployment_administrator"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table(Alias::new("authorization_publications"))
			.columns(
				[
					"resource_kind",
					"resource_id",
					"tenant",
					"thread_id",
					"producer_run_id",
					"audience_scope",
					"audience_id",
					"subnode_handoff",
					"created_at",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value("task"))
					.expr(Expr::value(foreign))
					.expr(Expr::value("other"))
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(Option::<Uuid>::None))
					.expr(Expr::value("run"))
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(false))
					.expr(Expr::cust("clock_timestamp()"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	] {
		sqlx::query(&statement).execute(fx.driver()).await.unwrap();
	}

	for task in [local, foreign] {
		let mut tx = fx.store.pool.begin(&scope).await.unwrap();
		let refused = run_inputs::publish_peer_task(&mut *tx, "acme", admission, home, task).await;
		drop(tx);
		if task == local {
			assert!(
				matches!(refused, Err(crate::Error::Conflict(_))),
				"{refused:?}"
			);
		} else {
			assert!(refused.is_err(), "a hidden row must not be ignored");
		}
	}
	assert!(run_inputs_of(&fx, admission, "task").await.is_empty());

	// A retry or a later admission of the same Home Task still delivers it.
	let task = Uuid::new_v4();
	let again = peer_admission(&fx, home).await;
	for run in [admission, admission, again] {
		let mut tx = fx.store.pool.begin(&scope).await.unwrap();
		run_inputs::publish_peer_task(&mut *tx, "acme", run, home, task)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	assert_eq!(run_inputs_of(&fx, admission, "task").await, vec![task]);
	assert_eq!(run_inputs_of(&fx, again, "task").await, vec![task]);
}

#[rstest]
#[tokio::test]
async fn a_peer_admission_replays_no_workspace_events_for_its_home_thread(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::run_inputs;

	let fx = fixture(database.await, 0).await;
	// The Home Thread's UUID happens to name a local Thread.
	let admission = peer_admission(&fx, fx.thread).await;
	let task = Uuid::new_v4();
	let mut tx = fx
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	run_inputs::publish_peer_task(&mut *tx, "acme", admission, fx.thread, task)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	assert_eq!(run_inputs_of(&fx, admission, "task").await, vec![task]);
	assert!(
		run_inputs_of(&fx, admission, "workspace_events")
			.await
			.is_empty(),
		"a peer admission must not receive the local Thread's event stream"
	);
}

#[rstest]
#[tokio::test]
async fn a_remote_post_without_a_local_recipient_reaches_no_run_and_replays_nothing(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::run_inputs;
	use aidash_domain::provenance::Audience;

	let fx = fixture(database.await, 0).await;
	let scope = TenancyScope::tenant("acme").unwrap();
	let post = crate::store::RemotePost {
		task: fx.task,
		attachments: &[],
	};
	let mut tx = fx.store.pool.begin(&scope).await.unwrap();
	let (message, inserted) = fx
		.store
		.remote_message_in(
			&mut tx,
			fx.thread,
			"peer",
			"person only",
			"peer-person",
			post,
		)
		.await
		.unwrap();
	assert!(inserted);
	run_inputs::admit(
		&mut *tx,
		fx.run,
		&std::collections::BTreeSet::from([Audience::Thread(fx.thread)]),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// The Card is admitted only after the post. Its replay must not
	// address the post to that Run.
	admit_card(&fx, fx.thread, fx.run).await;
	let mut tx = fx.store.pool.begin(&scope).await.unwrap();
	let (replayed, inserted) = fx
		.store
		.remote_message_in(
			&mut tx,
			fx.thread,
			"peer",
			"person only",
			"peer-person",
			post,
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(!inserted);
	assert_eq!(replayed.id, message.id);

	let recipients = recipients_of(&fx, "message", message.id).await;
	assert!(recipients.is_empty(), "{recipients:?}");
	let published: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("authorization_publications"))
			.and_where(Expr::col("resource_kind").eq(Expr::value("message")))
			.and_where(Expr::col("resource_id").eq(Expr::value(message.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(fx.driver())
	.await
	.unwrap();
	assert_eq!(published, 0);
}

#[rstest]
#[tokio::test]
async fn an_output_the_run_did_not_write_stays_one_of_its_reads(
	#[future] database: DatabaseFixture,
) {
	// Arrange: the member read a publication another Run wrote and never delivered to it. The
	// member then publishes the same record again, as a Task handed into a Subnode is.
	let fixture = fixture(database.await, 1).await;
	let (member, _) = conductor_that_read_a_members_notice(&fixture).await;
	let writer = finished_run(&fixture).await;
	let foreign = Uuid::new_v4();
	sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id) VALUES ($1,'acme',$2,'reader','Files',$3,$4)")
		.bind(foreign)
		.bind(fixture.thread)
		.bind(format!("team-file-source:{writer}"))
		.bind(writer)
		.execute(fixture.driver())
		.await
		.unwrap();
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	deliver(
		&mut *tx,
		fixture.thread,
		"message",
		foreign,
		Some(writer),
		writer,
	)
	.await;
	deliver(
		&mut *tx,
		fixture.thread,
		"message",
		foreign,
		Some(member),
		fixture.run,
	)
	.await;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		member,
		fixture.thread,
		&[("message".to_owned(), foreign)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let outputs: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_run_outputs WHERE run_id=$1 AND resource_id=$2",
	)
	.bind(member)
	.bind(foreign)
	.fetch_one(fixture.driver())
	.await
	.unwrap();
	assert_eq!(outputs, 0, "a second publisher never owns the record");

	// Act
	let (visible, access) = walk_as(&fixture, fixture.run, fixture.run).await;

	// Assert: only what the member wrote itself is skipped.
	assert!(!visible);
	access.finish(Ok(())).await.unwrap();
}

/// Member A read a file publication that sibling B published, and the lead read A's notice. While
/// the lead's step walks A's reads, the question is whether B's publication reached A (#1430).
#[rstest]
#[case::delivered_to_the_member(true)]
#[case::not_delivered_to_the_member(false)]
#[tokio::test]
async fn a_members_read_of_a_publication_is_checked_against_the_member_not_the_lead(
	#[future] database: DatabaseFixture,
	#[case] delivered: bool,
) {
	// Arrange
	let fixture = fixture(database.await, 1).await;
	let (member, sibling) = (finished_run(&fixture).await, finished_run(&fixture).await);
	let (publication, notice) = (Uuid::new_v4(), Uuid::new_v4());
	for (id, key, run) in [
		(
			publication,
			format!("team-file-source:{sibling}"),
			Some(sibling),
		),
		(notice, format!("team-result:{member}"), Some(member)),
	] {
		sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id) VALUES ($1,'acme',$2,'reader','Fixture',$3,$4)")
			.bind(id)
			.bind(fixture.thread)
			.bind(key)
			.bind(run)
			.execute(fixture.driver())
			.await
			.unwrap();
	}
	let mut tx = fixture
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	if delivered {
		deliver(
			&mut *tx,
			fixture.thread,
			"message",
			publication,
			Some(sibling),
			member,
		)
		.await;
	}
	// The member's notice reached the lead.
	deliver(
		&mut *tx,
		fixture.thread,
		"message",
		notice,
		Some(member),
		fixture.run,
	)
	.await;
	crate::apps::identity::models::AuthorizationRunOutput::record(
		&mut *tx,
		sibling,
		fixture.thread,
		"message",
		publication,
	)
	.await
	.unwrap();
	crate::apps::identity::models::AuthorizationRunOutput::record(
		&mut *tx,
		member,
		fixture.thread,
		"message",
		notice,
	)
	.await
	.unwrap();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		member,
		fixture.thread,
		&[("message".to_owned(), publication)],
	)
	.await
	.unwrap();
	// The lead read the member's notice.
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		fixture.run,
		fixture.thread,
		&[("message".to_owned(), notice)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Act: the lead's step admission.
	let (visible, access) = walk_as(&fixture, fixture.run, fixture.run).await;

	// Assert
	assert_eq!(visible, delivered, "{:?}", access.read_block);
	access.finish(Ok(())).await.unwrap();
}

/// #1640: these are the two hot lookups beneath the Task and Run detail
/// endpoints. Exercise the production adapter in a non-dashboard read walk.
#[rstest]
#[tokio::test]
async fn one_walk_batches_exchange_delivery_and_repeated_run_metadata(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::authorization::visibility::provenance::ReadProvenanceScope as _;
	let f = fixture(database.await, 32).await;
	let mut access = f.access().await;
	access.read_lookups.start_walk("fixture".into());
	access.walking_run = Some(f.run);
	let mut sources = crate::bootstrap::run_visibility_scope(&mut access)
		.sources(f.run)
		.await
		.unwrap();
	let wrong_thread = Uuid::new_v4();
	sources.push((f.thread, "run".into(), f.run));
	sources.push((wrong_thread, "run".into(), f.run));
	let (count, statements) = recorded(async {
		access.prepare_walk_sources(&sources).await.unwrap();
		let mut count = 0;
		for (thread, kind, id) in &sources {
			if kind != "message" {
				continue;
			}
			let _message = crate::bootstrap::run_visibility_scope(&mut access)
				.source_message(*id, *thread)
				.await
				.unwrap()
				.unwrap();
			let mut scope = crate::bootstrap::run_visibility_scope(&mut access);
			assert_eq!(
				scope.source_run(f.run, f.thread).await.unwrap().unwrap().id,
				f.run
			);
			assert!(
				scope
					.source_run(f.run, wrong_thread)
					.await
					.unwrap()
					.is_none()
			);
			count += 1;
		}
		count
	})
	.await;
	assert_eq!(count, 33);
	access.read_lookups.end_walk(true);
	access.finish(Ok(())).await.unwrap();
	assert!(!statements.is_empty(), "statement recorder is active");
	assert!(
		statements.len() <= 12,
		"{} statements for {count} messages",
		statements.len()
	);
}

#[path = "read_recheck_tests/memory_lookup.rs"]
mod memory_lookup;

/// Publish a manifest on the Node's actual Drive and record the Run's file reads.
async fn drive_history(fixture: &Fixture, count: usize) -> Vec<Uuid> {
	use crate::database::native::{query, query_scalar};
	use reinhardt::query::Value as Bind;

	let run = crate::database::test_root(async |outside| {
		fixture
			.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), fixture.run)
			.await
	})
	.await
	.unwrap();
	let mut access = fixture.access().await;
	let drive = query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("drives")
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	let digest = crate::capabilities::objects::digest(b"file");
	let mut entries = Query::insert();
	entries.into_table("drive_entries").columns([
		"id",
		"tenant",
		"drive_id",
		"path",
		"digest",
		"size",
		"media_type",
		"added_in_version",
		"indexed",
	]);
	let ids: Vec<_> = (0..count)
		.map(|index| {
			let id = Uuid::new_v4();
			entries.values_panic::<_, Bind>([
				id.into(),
				"acme".into(),
				drive.into(),
				format!("pages/{index}.txt").into(),
				digest.clone().into(),
				4_i64.into(),
				"text/plain".into(),
				1_i64.into(),
				false.into(),
			]);
			id
		})
		.collect();
	for statement in [
		Query::update()
			.table("drives")
			.value("head", 1_i64)
			.value("closed", true)
			.and_where(Expr::col("id").eq(Expr::value(drive)))
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("core_blobs")
			.columns(["tenant", "digest", "size", "storage_generation"])
			.values_panic::<_, Bind>(["acme".into(), digest.into(), 4_i64.into(), 1_i64.into()])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("drive_versions")
			.columns([
				"id",
				"tenant",
				"drive_id",
				"version",
				"author",
				"created_at",
				"change_count",
			])
			.values_panic::<_, Bind>([
				Uuid::new_v4().into(),
				"acme".into(),
				drive.into(),
				1_i64.into(),
				"reader".into(),
				chrono::Utc::now().into(),
				(count as i64).into(),
			])
			.to_string(PostgresQueryBuilder),
		entries.to_string(PostgresQueryBuilder),
	] {
		query(&statement).execute(&mut **access.tx).await.unwrap();
	}
	crate::apps::drives::repository::record_reads(&mut access, &run, ids.iter().copied())
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	ids
}

#[rstest]
#[tokio::test]
async fn a_worker_rechecks_360_drive_entries_with_one_administrator_denial(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	drive_history(&fixture, 360).await;
	let mut access = fixture.access().await;
	access.worker();
	access.read_run = Some(fixture.run);
	access.durable_audit = true;
	let (result, statements) = recorded(access.recheck_run_reads(fixture.run)).await;
	result.unwrap();

	// Inspect from another connection before the authority transaction ends.
	assert_eq!(
		fixture
			.rows("action = 'node.administer' AND subject = 'reader'")
			.await,
		1
	);
	assert_eq!(
		fixture
			.rows("action = 'node.use' AND subject = 'reader' AND coalesced")
			.await,
		1
	);
	let fetches = statements
		.iter()
		.filter(|sql| sql.contains("drive_entries"))
		.count();
	assert_eq!(fetches, 1, "batch the manifest, including each file's path");
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn drive_rechecks_drop_access_after_a_policy_change_and_after_savepoint_rollback(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	let ids = drive_history(&fixture, 2).await;
	let mut access = fixture.access().await;
	// A private file must still be checked after the public file passed.
	let private = |path: &str| {
		Query::update()
			.table("drive_entries")
			.value("path", path)
			.and_where(Expr::col("id").eq(Expr::value(ids[1])))
			.to_string(PostgresQueryBuilder)
	};
	crate::database::native::query(&private("private/viewer/secret"))
		.execute(&mut **access.tx)
		.await
		.unwrap();
	access.tx.savepoint("share_file").await.unwrap();
	crate::database::native::query(&private("pages/public"))
		.execute(&mut **access.tx)
		.await
		.unwrap();
	assert!(access.run_reads_visible(fixture.run).await.unwrap());
	access.tx.rollback_to_savepoint("share_file").await.unwrap();
	assert!(!access.run_reads_visible(fixture.run).await.unwrap());
	access
		.finish::<()>(Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		)))
		.await
		.unwrap_err();

	// The rollback restored both public paths. Revoke ordinary use as well.
	fixture.recheck().await.unwrap();
	let mut revoked = policy(Some(("reader", "node.administer")));
	revoked["policies"][1]["actions"] = json!(["node.administer", "node.use"]);
	fixture.replace_policy(2, revoked).await;
	assert!(
		fixture
			.recheck()
			.await
			.is_err_and(|error| error.is_forbidden())
	);
	assert_eq!(
		fixture
			.rows("action = 'node.use' AND revision = 3 AND NOT coalesced")
			.await,
		1
	);
}

impl Fixture {
	async fn worker_access(&self) -> Access {
		let mut access = self.access().await;
		access.worker();
		access.read_run = Some(self.run);
		access.durable_audit = true;
		access
	}

	/// Read with an independent connection, including while the worker still
	/// holds its authority transaction and before any simulated side effect.
	async fn decisions_with_counts(&self, after: i64, limit: i64) -> Vec<Value> {
		use crate::apps::identity::models::AuthorizationDecisionCount;
		self.store
			.pool
			.atomic(&TenancyScope::tenant("acme").unwrap(), async |tx| {
				AuthorizationDecisionCount::page(tx, "acme", after, limit).await
			})
			.await
			.unwrap()
	}

	async fn counted(&self, after: i64) -> Vec<Value> {
		self.decisions_with_counts(after, 200)
			.await
			.into_iter()
			.filter(|row| row.get("counts").is_some())
			.collect()
	}
}

#[rstest]
#[tokio::test]
async fn auxiliary_counts_follow_the_cursor_across_two_rechecks_and_an_effect(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	drive_history(&fixture, 360).await;
	let mut access = fixture.worker_access().await;
	let after_first = audit_worker_step(async {
		let (result, statements) = recorded(access.recheck_run_reads(fixture.run)).await;
		result?;
		assert_eq!(
			statements
				.iter()
				.filter(|s| s.contains("pg_advisory_xact_lock") && s.contains("hashtext"))
				.count(),
			2,
			"one first denial and one delta including all new allows: {statements:#?}"
		);
		let page = fixture.counted(0).await;
		assert_eq!(page.len(), 2);
		assert_eq!(page[0]["kind"], "auxiliary_denial");
		assert_eq!(page[0]["decision"]["reason"], "explicit_deny");
		assert_eq!(page[0]["counts"]["evaluations"], 1);
		assert_eq!(page[0]["counts"]["reuses"], 0);
		let first = page[0]["sequence"].as_i64().unwrap();
		assert_eq!(page[1]["kind"], "auxiliary_increment");
		assert_eq!(page[1]["counts"]["decision_sequence"], first);
		assert_eq!(page[1]["counts"]["evaluations"], 0);
		assert_eq!(page[1]["counts"]["reuses"], 359);
		assert_eq!(page[1]["counts"]["complete"], false);
		assert!(page[1].get("decision").is_none());
		let tool = access.resource("tool", "search", json!({}));
		access.require(&tool, "tool.invoke").await?;
		access.recheck_run_reads(fixture.run).await?;
		let next = fixture.counted(page[1]["sequence"].as_i64().unwrap()).await;
		assert_eq!(next.len(), 1);
		assert_eq!(next[0]["counts"]["evaluations"], 1);
		assert_eq!(next[0]["counts"]["reuses"], 359);
		assert_eq!(next[0]["counts"]["total_evaluations"], 2);
		assert_eq!(next[0]["counts"]["total_reuses"], 718);
		assert_eq!(next[0]["counts"]["complete"], false);
		access.finish(Ok(first)).await
	})
	.await
	.unwrap();

	// A client that advanced its cursor before the first delta must also see
	// the final marker. Exercise mixed pages of size one, including allows.
	let mut cursor = after_first;
	let mut updates = vec![];
	while let Some(row) = fixture.decisions_with_counts(cursor, 1).await.pop() {
		let sequence = row["sequence"].as_i64().unwrap();
		assert!(sequence > cursor);
		cursor = sequence;
		if row.get("counts").is_some() {
			assert_eq!(row["counts"]["decision_sequence"], after_first);
			assert!(row.get("decision").is_none());
			updates.push(row);
		}
	}
	assert_eq!(updates.len(), 3);
	assert_eq!(updates[2]["counts"]["complete"], true);
	assert_eq!(updates[2]["counts"]["total_reuses"], 718);
	assert_eq!(updates[2]["counts"]["reuses"], 0);
	assert_eq!(updates[2]["counts"]["total_evaluations"], 2);
	let legacy = test_root(async |outside| {
		Authorization {
			pool: fixture.store.pool.clone(),
		}
		.decisions(outside, "acme", 0, 200)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		legacy
			.iter()
			.filter(|r| r["action"] == "node.administer")
			.count(),
		1
	);
	assert!(
		legacy
			.iter()
			.all(|r| r.get("counts").is_none() && r["decision"]["allowed"].is_boolean())
	);
}

#[rstest]
#[case::after_first(false)]
#[case::before_external_effect(true)]
#[tokio::test]
async fn cancelled_worker_leaves_a_lower_bound_and_recovery_starts_a_fresh_step(
	#[future] database: DatabaseFixture,
	#[case] checkpoint: bool,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	let ids = drive_history(&fixture, 3).await;
	let (ready, reached) = tokio::sync::oneshot::channel();
	// Cancel the actual scoped future with two reuses pending or just saved.
	// No finish(), unwinding audit handler or clean shutdown can run.
	tokio::select! {
		result = audit_worker_step(async {
			let mut access = fixture.worker_access().await;
			let key = (access.node_id.clone(), fixture.run, access.authority_context());
			let _visit = access.checking_reads.enter(key).unwrap();
			assert!(access.begin_read_walk(DecisionOwner::Run(fixture.run), true));
			for file in ids {
				assert!(crate::apps::drives::repository::source_visible(&mut access, file).await?);
			}
			if checkpoint {
				before_worker_effect().await?;
				before_worker_effect().await?;
			}
			ready.send(()).unwrap();
			std::future::pending::<Result<()>>().await
		}) => panic!("worker unexpectedly returned: {result:?}"),
		signal = reached => signal.unwrap(),
	}
	let partial = fixture.counted(0).await;
	assert_eq!(partial.len(), if checkpoint { 2 } else { 1 });
	let saved = &partial.last().unwrap()["counts"];
	assert_eq!(saved["total_evaluations"], 1);
	assert_eq!(saved["total_reuses"], if checkpoint { 2 } else { 0 });
	assert_eq!(saved["complete"], false);
	audit_worker_step(async {
		let mut access = fixture.worker_access().await;
		access.recheck_run_reads(fixture.run).await?;
		access.finish(Ok(())).await
	})
	.await
	.unwrap();
	let recovered = fixture
		.counted(partial.last().unwrap()["sequence"].as_i64().unwrap())
		.await;
	assert_eq!(recovered.len(), 3);
	let complete = &recovered[2]["counts"];
	assert_ne!(complete["step_id"], saved["step_id"]);
	assert_eq!(complete["total_evaluations"], 1);
	assert_eq!(complete["total_reuses"], 2);
	assert_eq!(complete["complete"], true);
}

#[rstest]
#[tokio::test]
async fn auxiliary_receipts_survive_a_lost_reply_and_reject_changed_or_skipped_deltas(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::models::{AuthorizationDecisionCount, CountIncrement};
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	let access = fixture.worker_access().await;
	let node = access.resource(
		"node",
		aidash_domain::nodes::NodeName::derived("acme"),
		json!({}),
	);
	let input = access.evaluation("reader", &node, "node.administer");
	let mut decision = access.snapshot.bundle.evaluate(&input);
	decision.revision = access.snapshot.revision;
	let row = DecisionRow {
		owner: Some(DecisionOwner::Run(fixture.run)),
		input,
		decision,
		coalesced: false,
	};
	let write = async |delta: CountIncrement| -> Result<()> {
		let mut tx = fixture
			.store
			.pool
			.begin(&TenancyScope::tenant("acme")?)
			.await?;
		AuthorizationDecisionCount::append(&mut *tx, "acme", &[(&row, delta)], &[]).await?;
		tx.commit().await
	};
	let first = CountIncrement {
		step_id: Uuid::new_v4(),
		group_id: Uuid::new_v4(),
		increment: 0,
		evaluations: 1,
		reuses: 0,
		total_evaluations: 1,
		total_reuses: 0,
		complete: false,
	};
	let delta = CountIncrement {
		increment: 1,
		evaluations: 0,
		reuses: 7,
		total_reuses: 7,
		..first
	};
	write(first).await.unwrap();
	write(first).await.unwrap();
	assert!(matches!(
		write(CountIncrement {
			increment: 2,
			..delta
		})
		.await,
		Err(Error::Conflict(_))
	));
	write(delta).await.unwrap();
	write(delta).await.unwrap();
	assert!(matches!(
		write(CountIncrement {
			reuses: 8,
			total_reuses: 8,
			..delta
		})
		.await,
		Err(Error::Conflict(_))
	));
	let end = CountIncrement {
		increment: 2,
		reuses: 0,
		complete: true,
		..delta
	};
	write(end).await.unwrap();
	write(end).await.unwrap();
	write(first).await.unwrap();
	write(delta).await.unwrap();
	assert!(matches!(
		write(CountIncrement {
			increment: 3,
			..end
		})
		.await,
		Err(Error::Conflict(_))
	));
	let history = fixture.counted(0).await;
	assert_eq!(history.len(), 3);
	assert_eq!(history.last().unwrap()["counts"]["total_reuses"], 7);
	assert_eq!(fixture.rows("action = 'node.administer'").await, 1);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn same_node_refusals_and_revoked_run_stops_never_enter_the_auxiliary_group(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	drive_history(&fixture, 3).await;
	audit_worker_step(async {
		let mut access = fixture.worker_access().await;
		access.recheck_run_reads(fixture.run).await?;
		let resource = access
			.node_resource(&aidash_domain::nodes::NodeName::derived("acme"))
			.await?;
		for _ in 0..2 {
			assert!(matches!(
				access.require(&resource, "node.administer").await,
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied
				))
			));
		}
		assert_eq!(
			fixture
				.rows("action = 'node.administer' AND revision = 2")
				.await,
			3
		);
		access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			)))
			.await
			.unwrap_err();
		let mut revoked = policy(Some(("reader", "node.administer")));
		revoked["policies"][1]["actions"] = json!(["node.administer", "node.use"]);
		fixture.replace_policy(2, revoked).await;
		for _ in 0..2 {
			let mut access = fixture.worker_access().await;
			let result = access.recheck_run_reads(fixture.run).await.map(|_| ());
			assert!(
				access
					.finish(result)
					.await
					.is_err_and(|error| error.is_forbidden())
			);
		}
		Ok(())
	})
	.await
	.unwrap();
	let counts = fixture.counted(0).await;
	assert_eq!(counts.len(), 3);
	assert!(counts.iter().all(|row| row["revision"] == 2));
	assert_eq!(counts[2]["counts"]["total_evaluations"], 1);
	assert_eq!(counts[2]["counts"]["total_reuses"], 2);
	for action in ["node.administer", "node.use"] {
		assert_eq!(
			fixture
				.rows(&format!(
					"revision = 3 AND action = '{action}' AND NOT coalesced"
				))
				.await,
			2
		);
	}
}

#[rstest]
#[tokio::test]
async fn scheduled_operation_rechecks_isolate_steps_and_recheck_a_revoked_drive(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::capabilities::read_recheck::{
		Outcome, ReadRecheckRepository, Target,
	};
	let fixture = fixture(database.await, 0).await;
	let (operation, _) = running_targets(&fixture).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	drive_history(&fixture, 3).await;
	let repository = crate::apps::execution::repositories::operations::reconciliation::Repository {
		store: &fixture.store,
	};
	let target = Target::Operation(operation);
	for _ in 0..2 {
		assert_eq!(
			test_root(async |outside| repository.check(outside, target).await)
				.await
				.unwrap(),
			Outcome::Allowed
		);
	}
	let counts = fixture.counted(0).await;
	let completed: Vec<_> = counts
		.iter()
		.filter(|r| r["counts"]["complete"] == true)
		.collect();
	assert_eq!(completed.len(), 2);
	assert_ne!(
		completed[0]["counts"]["step_id"],
		completed[1]["counts"]["step_id"]
	);
	assert!(
		completed
			.iter()
			.all(|r| r["counts"]["total_evaluations"] == 1 && r["counts"]["total_reuses"] == 2)
	);
	let mut revoked = policy(Some(("reader", "node.administer")));
	revoked["policies"][1]["actions"] = json!(["node.administer", "node.use"]);
	fixture.replace_policy(2, revoked).await;
	assert_eq!(
		test_root(async |outside| repository.check(outside, target).await)
			.await
			.unwrap(),
		Outcome::Refused
	);
	assert_eq!(fixture.counted(0).await, counts);
	assert_eq!(
		fixture
			.rows("action = 'node.use' AND revision = 3 AND NOT coalesced")
			.await,
		1
	);
}

#[rstest]
#[tokio::test]
async fn a_blocked_audit_prevents_the_effect_and_retries_the_frozen_delta(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	let files = drive_history(&fixture, 2).await;
	audit_worker_step(async {
		let mut access = fixture.worker_access().await;
		let key = (
			access.node_id.clone(),
			fixture.run,
			access.authority_context(),
		);
		let visit = access.checking_reads.enter(key.clone()).unwrap();
		assert!(access.begin_read_walk(DecisionOwner::Run(fixture.run), true));
		for file in files {
			assert!(crate::apps::drives::repository::source_visible(&mut access, file).await?);
		}
		access.read_verdicts.record(key.clone(), true, false);
		let barrier = fixture.hold_audit_lock("acme").await;
		let result = tokio::time::timeout(
			Duration::from_secs(10),
			access.end_read_walk(true, Ok(true)),
		)
		.await
		.expect("independent audit must fail closed on a conflicting lock");
		assert!(result.is_err());
		assert_eq!(access.read_verdicts.get(&key), None);
		drop(visit);
		barrier.rollback().await.unwrap();
		let saved = fixture.counted(0).await;
		assert_eq!(saved.len(), 1);
		assert_eq!(saved[0]["counts"]["total_reuses"], 0);
		assert_eq!(fixture.rows("action = 'node.use'").await, 0);
		let tool = access.resource("tool", "search", json!({}));
		access.require(&tool, "tool.invoke").await?;
		assert_eq!(fixture.rows("action = 'node.use' AND coalesced").await, 1);
		let checkpoint = fixture.counted(0).await;
		assert_eq!(checkpoint.len(), 2);
		assert_eq!(checkpoint[1]["counts"]["total_reuses"], 1);
		access.finish(Ok(())).await
	})
	.await
	.unwrap();
	let final_counts = fixture.counted(0).await;
	assert_eq!(final_counts.len(), 3);
	assert_eq!(final_counts[2]["counts"]["total_reuses"], 1);
	assert_eq!(final_counts[2]["counts"]["complete"], true);
}

#[rstest]
#[tokio::test]
async fn reused_drive_authority_still_checks_each_publications_own_producer(
	#[future] database: DatabaseFixture,
) {
	use crate::database::native::{query, query_scalar};
	use reinhardt::query::Value as Bind;
	let fixture = fixture(database.await, 0).await;
	fixture
		.set_policy(1, Some(("reader", "node.administer")))
		.await;
	let files = drive_history(&fixture, 2).await;
	let producer = finished_run(&fixture).await;
	let mut access = fixture.worker_access().await;
	// Only the second publication depends on a Run that read a missing Message.
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut **access.tx,
		producer,
		fixture.thread,
		&[("message".into(), Uuid::new_v4())],
	)
	.await
	.unwrap();
	let drive = query_scalar::<Uuid>(
		&Query::select()
			.column("drive_id")
			.from("drive_entries")
			.and_where(Expr::col("id").eq(Expr::value(files[1])))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	for sql in [
		Query::update()
			.table("drives")
			.value("head", 2_i64)
			.and_where(Expr::col("id").eq(Expr::value(drive)))
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("drive_versions")
			.columns([
				"id",
				"tenant",
				"drive_id",
				"version",
				"author",
				"created_at",
				"change_count",
				"run_id",
			])
			.values_panic::<_, Bind>([
				Uuid::new_v4().into(),
				"acme".into(),
				drive.into(),
				2_i64.into(),
				"reader".into(),
				chrono::Utc::now().into(),
				1_i64.into(),
				producer.into(),
			])
			.to_string(PostgresQueryBuilder),
		Query::update()
			.table("drive_entries")
			.value("added_in_version", 2_i64)
			.and_where(Expr::col("id").eq(Expr::value(files[1])))
			.to_string(PostgresQueryBuilder),
	] {
		query(&sql).execute(&mut **access.tx).await.unwrap();
	}
	let key = (
		access.node_id.clone(),
		fixture.run,
		access.authority_context(),
	);
	let _visit = access.checking_reads.enter(key).unwrap();
	let walk = access.begin_read_walk(DecisionOwner::Run(fixture.run), true);
	let sources: Vec<_> = files
		.iter()
		.map(|id| (fixture.thread, "drive_file".to_owned(), *id))
		.collect();
	access.prepare_walk_sources(&sources).await.unwrap();
	assert!(
		crate::apps::drives::repository::source_visible(&mut access, files[0])
			.await
			.unwrap()
	);
	assert!(
		!crate::apps::drives::repository::source_visible(&mut access, files[1])
			.await
			.unwrap()
	);
	assert!(!access.end_read_walk(walk, Ok(false)).await.unwrap());
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_drive_walk_rechecks_a_changed_subject_chain_and_environment(
	#[future] database: DatabaseFixture,
) {
	let fixture = fixture(database.await, 0).await;
	let mut bundle = policy(Some(("reader", "node.administer")));
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"no_work","effect":"deny","subjects":{"ids":["helper"]},
		"actions":["node.use"],"resources":{"kinds":["*"]}
	}));
	fixture.replace_policy(1, bundle).await;
	let files = drive_history(&fixture, 4).await;
	audit_worker_step(async {
		let mut access = fixture.worker_access().await;
		let key = (
			access.node_id.clone(),
			fixture.run,
			access.authority_context(),
		);
		let _visit = access.checking_reads.enter(key).unwrap();
		let walk = access.begin_read_walk(DecisionOwner::Run(fixture.run), true);
		for file in &files[..2] {
			assert!(crate::apps::drives::repository::source_visible(&mut access, *file).await?);
		}
		access.environment_mut()["request"] = json!("delegated");
		assert!(crate::apps::drives::repository::source_visible(&mut access, files[2]).await?);
		access.subjects.push("helper".into());
		assert!(!crate::apps::drives::repository::source_visible(&mut access, files[3]).await?);
		assert!(!access.end_read_walk(walk, Ok(false)).await?);
		access.finish(Ok(())).await
	})
	.await
	.unwrap();
	let history = fixture.counted(0).await;
	let totals = &history.last().unwrap()["counts"];
	assert_eq!(totals["total_evaluations"], 2);
	assert_eq!(totals["total_reuses"], 1);
	assert_eq!(
		fixture
			.rows("action = 'node.use' AND subject = 'helper' AND NOT coalesced")
			.await,
		1
	);
}

#[rstest]
#[tokio::test]
async fn plan_publishers_reuse_source_rows_but_recheck_their_own_authority(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 32).await;
	f.set_policy(1, Some(("helper", "message.read"))).await;
	let mut access = f.access().await;
	access.thread(f.thread).await.unwrap();
	let mut sources = Some(access.new_plan_sources());
	let mut counts = Vec::new();
	for index in 0..3 {
		let mut subjects = access.subjects.clone();
		if index == 2 {
			subjects.push("helper".into());
		}
		let mut reader = access
			.publisher_view(access.identity.clone(), subjects)
			.await
			.unwrap();
		reader.context =
			json!({"thread_id":f.thread,"subnode_read_threads":[Uuid::new_v4(),f.thread]});
		reader.begin_plan_projection(&mut sources);
		assert_eq!(reader.peer_unavailable("aidash://other/plan"), index == 1);
		reader.begin_row();
		assert_eq!(reader.row_silence(), None);
		let (visible, statements) = recorded(reader.run_reads_visible(f.run)).await;
		assert_eq!(visible.unwrap(), index != 2, "publisher {index}");
		counts.push(statements.len());
		if index == 0 {
			reader.mark_peer_unavailable("aidash://other/plan");
		}
		reader.end_plan_projection(&mut sources);
		if index < 2 {
			assert!(sources.is_some(), "same reader retains the scoped rows");
		}
	}
	assert!(counts[1] < counts[0], "SQL counts {counts:?}");
	assert!(counts[1] > 0, "each publisher checks current dependencies");
	assert!(
		sources.is_none(),
		"a new subject chain discards the old inputs"
	);
	access.finish(Ok(())).await.unwrap();

	f.set_policy(2, Some(("reader", "message.read"))).await;
	let mut next = f.access().await;
	next.thread(f.thread).await.unwrap();
	next.read_lookups.plan = Some(next.new_plan_sources());
	assert!(!next.run_reads_visible(f.run).await.unwrap());
	next.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn plan_sources_are_thread_specific_and_end_at_savepoint_rollback(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::authorization::visibility::provenance::ReadProvenanceScope as _;
	let f = fixture(database.await, 1).await;
	let mut access = f.access().await;
	access.thread(f.thread).await.unwrap();
	let wrong = Uuid::new_v4();
	access.tx.savepoint("plan_read").await.unwrap();
	access.read_lookups.plan = Some(access.new_plan_sources());
	for thread in [f.thread, wrong] {
		access.read_lookups.start_walk("plan".into());
		access
			.prepare_walk_sources(&[(thread, "run".into(), f.run)])
			.await
			.unwrap();
		let run = crate::bootstrap::run_visibility_scope(&mut access)
			.source_run(f.run, thread)
			.await
			.unwrap();
		assert_eq!(
			run.map(|run| run.thread_id),
			(thread == f.thread).then_some(f.thread)
		);
		access.read_lookups.end_walk(true);
	}
	assert!(access.plan_sources().is_some());
	// An open walk keeps its current Thread set. The next walk must see
	// a sibling created in the same apply, until the savepoint rolls back.
	let before = access.tx.run_threads("acme", f.run).await.unwrap();
	assert!(!before.owned.contains(&wrong));
	access.tx.remember_subnode(f.run, wrong);
	assert!(!before.owned.contains(&wrong));
	assert!(
		access
			.tx
			.run_threads("acme", f.run)
			.await
			.unwrap()
			.owned
			.contains(&wrong)
	);
	assert_eq!(
		access.tx.subnode_creator("acme", wrong).await.unwrap(),
		Some(f.run)
	);
	access.tx.rollback_to_savepoint("plan_read").await.unwrap();
	assert!(access.plan_sources().is_none());
	assert!(
		!access
			.tx
			.run_threads("acme", f.run)
			.await
			.unwrap()
			.owned
			.contains(&wrong)
	);
	assert_eq!(
		access.tx.subnode_creator("acme", wrong).await.unwrap(),
		None
	);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn plan_sources_discard_on_tenant_subject_node_and_context_switches(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 4).await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let file_id = Uuid::new_v4();
	let version_id = Uuid::new_v4();
	let existing: Option<(Uuid, i64)> =
		sqlx::query_as("SELECT id, head FROM drives WHERE node = $1")
			.bind(&node)
			.fetch_optional(f.driver())
			.await
			.unwrap();
	let (drive_id, version) = match existing {
		Some((id, head)) => {
			let next = head + 1;
			sqlx::query("UPDATE drives SET closed = false, head = $2 WHERE id = $1")
				.bind(id)
				.bind(next)
				.execute(f.driver())
				.await
				.unwrap();
			(id, next)
		}
		None => {
			let id = Uuid::new_v4();
			sqlx::query(
				"INSERT INTO drives (id,tenant,node,closed,head) VALUES ($1,'acme',$2,false,1)",
			)
			.bind(id)
			.bind(&node)
			.execute(f.driver())
			.await
			.unwrap();
			(id, 1)
		}
	};
	sqlx::query("INSERT INTO drive_versions (id,tenant,drive_id,version,author,created_at,change_count,task_id,run_id) VALUES ($1,'acme',$2,$3,'reader',clock_timestamp(),1,$4,$5)")
		.bind(version_id)
		.bind(drive_id)
		.bind(version)
		.bind(f.task)
		.bind(f.run)
		.execute(f.driver())
		.await
		.unwrap();
	let digest = "a".repeat(64);
	sqlx::query(
		"INSERT INTO core_blobs (tenant,digest,size,storage_generation) VALUES ('acme',$1,4,1) ON CONFLICT DO NOTHING",
	)
	.bind(&digest)
	.execute(f.driver())
	.await
	.unwrap();
	sqlx::query("INSERT INTO drive_entries (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed) VALUES ($1,'acme',$2,'shared.txt',$3,4,'text/plain',$4,false)")
		.bind(file_id)
		.bind(drive_id)
		.bind(&digest)
		.bind(version)
		.execute(f.driver())
		.await
		.unwrap();
	let binding = json!({"binding_snapshot": {
		"schema_version": 1,
		"agent": {
			"registry_deployment": DEPLOYMENT,
			"id": "fixture",
			"version": "1.0.0"
		},
		"remote": false,
		"bindings": [],
		"definitions": [],
		"agent_plugins": []
	}});
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(f.run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("context"), binding)
				.and_where(Expr::col("id").eq(Expr::value(f.run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let run = crate::database::test_root(async |outside| {
		f.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), f.run)
			.await
	})
	.await
	.unwrap();
	let mut writer = f.access().await;
	crate::apps::drives::repository::record_reads(&mut writer, &run, [file_id])
		.await
		.unwrap();
	writer.finish(Ok(())).await.unwrap();

	// Also create a second Thread whose publication context switches between
	// two subnode views so a prior allow never carries across publication contexts.
	let private_thread = private_fixture_thread(&f).await;
	let denied_context = json!({
		"tenant": "acme",
		"subjects": {"reader": {"kind": "user"}, "helper": {"kind": "user"}, "viewer": {"kind": "user"}},
		"policies": [
			{"id": "allow-all", "effect": "allow", "subjects": {"any": true}, "actions": ["*"], "resources": {"kinds": ["*"]}},
			{
				"id": "only-in-subnode-context",
				"effect": "deny",
				"subjects": {"ids": ["reader"]},
				"actions": ["thread.read"],
				"resources": {"kinds": ["thread"], "ids": [private_thread]},
				"condition": {"op": "not_eq", "left": {"source": "environment", "path": "/subnode_scope"}, "right": {"source": "literal", "value": "allowed"}}
			}
		]
	});
	f.replace_policy(1, denied_context).await;

	let mut access = f.access().await;
	let node_id = access.node_id.clone();
	access.thread(f.thread).await.unwrap();
	let mut sources = Some(access.new_plan_sources());

	// First publisher populates runs, messages, bindings, and drive_file in PlanSources.
	{
		let mut reader = access
			.publisher_view(access.identity.clone(), access.subjects.clone())
			.await
			.unwrap();
		reader.context = json!({"thread_id": f.thread, "subnode_read_threads": [private_thread]});
		reader.environment =
			json!({"node_id": &node_id, "transport": "worker", "subnode_scope": "allowed"});
		reader.read_lookups.plan = sources.take();
		let allowed = reader.allowed(private_thread, "thread.read").await.unwrap();
		assert!(allowed, "matching publication context must allow");
		assert!(reader.run_reads_visible(f.run).await.unwrap());
		sources = reader.read_lookups.plan.take();
		let plan = sources.as_ref().expect("same authority keeps PlanSources");
		assert!(plan.files.contains_key(&file_id));
		assert!(plan.bindings.contains_key(&f.run));
	}

	// Second publisher under the same authority reuses DriveSource and BindingSnapshot,
	// but switching publication context (`subnode_scope` / `subnode_read_threads`)
	// must NOT carry over the earlier `thread.read` allow.
	let statements = {
		let mut reader = access
			.publisher_view(access.identity.clone(), access.subjects.clone())
			.await
			.unwrap();
		reader.context = json!({"thread_id": f.thread, "subnode_read_threads": [Uuid::new_v4()]});
		reader.environment =
			json!({"node_id": &node_id, "transport": "worker", "subnode_scope": "other"});
		reader.read_lookups.plan = sources.take();
		let (allowed, stmts) = recorded(async {
			let allowed = reader.allowed(private_thread, "thread.read").await.unwrap();
			assert!(reader.run_reads_visible(f.run).await.unwrap());
			allowed
		})
		.await;
		assert!(
			!allowed,
			"earlier publication context allow must not carry over"
		);
		sources = reader.read_lookups.plan.take();
		assert!(sources.is_some());
		stmts
	};
	assert!(
		!statements
			.iter()
			.any(|sql| sql.contains("drive_entries") || sql.contains("binding_snapshot")),
		"shared drive_entries and binding_snapshot must be reused: {statements:?}"
	);

	// Tenant, subject, subjects, node, deployment, and credential changes all discard PlanSources.
	access.read_lookups.plan = sources.take();
	assert!(access.plan_sources().is_some());

	let saved_tenant = std::mem::replace(&mut access.identity.tenant, "other-tenant".into());
	assert!(
		access.plan_sources().is_none(),
		"tenant change discards PlanSources"
	);
	access.identity.tenant = saved_tenant;

	access.read_lookups.plan = Some(access.new_plan_sources());
	assert!(access.plan_sources().is_some());
	let saved_subject = std::mem::replace(&mut access.identity.subject, "viewer".into());
	assert!(
		access.plan_sources().is_none(),
		"subject change discards PlanSources"
	);
	access.identity.subject = saved_subject;

	access.read_lookups.plan = Some(access.new_plan_sources());
	access.subjects.push("helper".into());
	assert!(
		access.plan_sources().is_none(),
		"subjects chain change discards PlanSources"
	);
	access.subjects.pop();

	access.read_lookups.plan = Some(access.new_plan_sources());
	let saved_dep = std::mem::replace(&mut access.node_id, "aidash://other".into());
	assert!(
		access.plan_sources().is_none(),
		"deployment change discards PlanSources"
	);
	access.node_id = saved_dep;

	access.read_lookups.plan = Some(access.new_plan_sources());
	access.node = Some(aidash_domain::nodes::NodeName::derived("other-node"));
	assert!(
		access.plan_sources().is_none(),
		"node change discards PlanSources"
	);
	access.node = None;

	access.read_lookups.plan = Some(access.new_plan_sources());
	let saved_cred = std::mem::replace(&mut access.identity.credential_id, Uuid::new_v4());
	assert!(
		access.plan_sources().is_none(),
		"credential change discards PlanSources"
	);
	access.identity.credential_id = saved_cred;

	access.finish(Ok(())).await.unwrap();
}

#[path = "read_recheck_tests/memory_l0.rs"]
mod memory_l0;

#[path = "read_recheck_tests/memory_edit.rs"]
mod memory_edit;
