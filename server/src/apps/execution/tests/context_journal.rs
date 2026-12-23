//! The Context Journal is authoritative; `runs.context` is its lossy projection.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "support/fixtures.rs"]
mod common;

use aidash_application::ports::execution::ExecutionStore;
use aidash_application::ports::journal_export::JournalSource;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::context::{
	ContextEvent, HistoryEntry, JournalCursor,
	recovery::{Attempt, Outcome, Settlement, Stage, SummaryAllowance, SummaryScope},
};
use aidash_server::{domain::Run, federation::Federation, store::Store};
use common::{
	ApplicationFixture, TestApplication, bootstrap_subject, cleanup, native_application, request,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn event(n: u64) -> ContextEvent {
	ContextEvent::ModelMediaObservation {
		text: format!("observation {n}"),
		through_seq: None,
		truncated: false,
	}
}

/// A leased Run whose projection holds `1..=head`, with `1..=imported` recovered
/// from a pre-journal projection.
async fn leased(f: &Federation, _app: &TestApplication, token: &str) -> (Run, Uuid) {
	common::start_research_handoff(f, token, "Journal", "Reply", "Reply").await;
	let worker = Uuid::new_v4();
	let run = f
		.store
		.lease_run(worker, 30)
		.await
		.unwrap()
		.expect("leased Run");
	(run, worker)
}

/// A conducted Thread's Conductor Run: a top-level Run with a plain
/// requester grant, so the export check sees the Thread it expects.
async fn conducted_root(f: &Federation, token: &str) -> Run {
	common::start_research_handoff(f, token, "Journal", "Reply", "Reply")
		.await
		.conductor_run
}

fn project(run: &mut Run, head: u64, imported: u64) {
	run.context.history = (1..=head)
		.map(|seq| HistoryEntry {
			seq,
			event: event(seq),
		})
		.collect();
	run.context.journal = JournalCursor {
		head,
		imported_through: imported,
		inferred_through: 0,
	};
}

async fn journal_rows(store: &Store, run: Uuid) -> Vec<(i64, String, Value, String)> {
	let rows = sqlx::query(
		&Query::select()
			.columns(["seq", "origin", "event", "digest"].map(Alias::new))
			.from(Alias::new("run_context_events"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.order_by(Alias::new("seq"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.fixture_driver())
	.await
	.unwrap();
	use sqlx::Row as _;
	rows.into_iter()
		.map(|row| {
			(
				row.get("seq"),
				row.get("origin"),
				row.get("event"),
				row.get("digest"),
			)
		})
		.collect()
}

async fn outcomes(store: &Store, run: Uuid) -> Vec<(Uuid, Option<String>, bool)> {
	let rows = sqlx::query(
		&Query::select()
			.columns(["id", "outcome", "settled_at"].map(Alias::new))
			.from(Alias::new("context_compaction_attempts"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.fixture_driver())
	.await
	.unwrap();
	use sqlx::Row as _;
	rows.into_iter()
		.map(|row| {
			(
				row.get("id"),
				row.get("outcome"),
				row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("settled_at")
					.is_some(),
			)
		})
		.collect()
}

fn lifetime(limit: u32) -> SummaryAllowance {
	SummaryAllowance {
		scope: SummaryScope::Run,
		limit,
	}
}

const DEFAULT: SummaryAllowance = SummaryAllowance {
	scope: SummaryScope::UntilAccepted,
	limit: 8,
};

fn attempt(run: &Run, from: u64, through: u64) -> Attempt {
	Attempt {
		id: Uuid::new_v4(),
		run_id: run.id,
		stage: Stage::Summary,
		policy_version: "context-recovery/1".into(),
		provider: "summarizer@1.0.0#sha256:fixture".into(),
		source_from_seq: from,
		source_through_seq: through,
		base_revision: run.revision,
		observed_input_seq: run.observed_input_seq,
		before_tokens: 1_000,
	}
}

fn adopted() -> Settlement {
	Settlement {
		outcome: Outcome::Adopted,
		reason: None,
		candidate_digest: Some("sha256:candidate".into()),
		after_tokens: Some(100),
	}
}

#[rstest::rstest]
#[tokio::test]
async fn saves_journal_original_events_with_their_origin(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	// Arrange: two events recovered from a legacy projection, one new event.
	project(&mut run, 3, 2);
	// Act
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	// Assert
	let rows = journal_rows(&f.store, run.id).await;
	assert_eq!(
		rows.iter()
			.map(|(seq, origin, _, _)| (*seq, origin.as_str()))
			.collect::<Vec<_>>(),
		vec![(1, "imported"), (2, "imported"), (3, "appended")]
	);
	for (seq, _, stored, digest) in &rows {
		assert_eq!(*stored, serde_json::to_value(event(*seq as u64)).unwrap());
		assert_eq!(*digest, aidash_domain::registry::rules::digest(stored));
	}
	// Arrange: the projection drops early events and appends a fourth.
	run.context.history.retain(|entry| entry.seq == 3);
	run.context.push(event(4));
	// Act
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	// Assert: the journal keeps the originals; the projection is lossy.
	let rows = journal_rows(&f.store, run.id).await;
	assert_eq!(
		rows.iter()
			.map(|(seq, origin, _, _)| (*seq, origin.as_str()))
			.collect::<Vec<_>>(),
		vec![
			(1, "imported"),
			(2, "imported"),
			(3, "appended"),
			(4, "appended")
		]
	);
	assert_eq!(
		f.store
			.run(&TEST_FIXTURE, run.id)
			.await
			.unwrap()
			.context
			.history
			.len(),
		2
	);
	let range = ExecutionStore::context_journal(&f.store.for_run(TEST_FIXTURE), run.id, 2, 3)
		.await
		.unwrap();
	assert_eq!(
		range,
		vec![
			HistoryEntry {
				seq: 2,
				event: event(2)
			},
			HistoryEntry {
				seq: 3,
				event: event(3)
			},
		]
	);
	let exported = f
		.store
		.export(&TEST_FIXTURE, run.id, run.id, Some((2, 3)))
		.await
		.unwrap();
	assert_eq!(
		exported
			.iter()
			.map(|entry| (entry.seq, entry.text.as_deref()))
			.collect::<Vec<_>>(),
		vec![(2, Some("observation 2")), (3, Some("observation 3"))]
	);
	assert!(
		ExecutionStore::context_journal(&f.store.for_run(TEST_FIXTURE), run.id, 5, 9)
			.await
			.unwrap()
			.is_empty()
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn export_tracks_cross_run_reads_and_refuses_them_without_run_read(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let reader = conducted_root(&f, &token).await;
	let target = conducted_root(&f, &token).await;
	let other = conducted_root(&f, &token).await;
	let denied_reader = conducted_root(&f, &token).await;
	// A model may send its Task ID as the optional Journal Run ID. The
	// reader exists, but the named target does not; this is a correctable
	// input error, not a missing reader or a lost execution lease.
	let tenant = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let missing_target = f
		.store
		.export(&tenant, reader.id, reader.task_id, None)
		.await;
	assert!(
		matches!(missing_target, Err(aidash_application::Error::Invalid(_))),
		"{missing_target:?}"
	);
	let missing_reader = f
		.store
		.export(&tenant, Uuid::new_v4(), target.id, None)
		.await;
	assert!(
		matches!(missing_reader, Err(aidash_application::Error::NotFound(_))),
		"{missing_reader:?}"
	);
	f.store
		.export(&TEST_FIXTURE, reader.id, target.id, None)
		.await
		.unwrap();
	let tracked: i64 = sqlx::query_scalar("SELECT count(*) FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='run' AND resource_id=$2")
		.bind(reader.id).bind(target.id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(tracked, 1);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-journal-run-read","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["run"]}}));
	let (status, body) = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let result = f
		.store
		.export(&TEST_FIXTURE, denied_reader.id, other.id, None)
		.await;
	assert!(
		matches!(result, Err(aidash_application::Error::Forbidden)),
		"{result:?}"
	);
	let count: i64 = sqlx::query_scalar("SELECT count(*) FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='run' AND resource_id=$2")
		.bind(denied_reader.id).bind(other.id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(count, 0);
	cleanup(f, &url, &schema).await;
}

/// A Run executing for another Home reads its own Journal with the `journal_*` tools and no
/// other Run's (ADR 0139, decision 25). Its worker holds no execution grant here, so the read
/// is not tracked as a cross-Run read either.
#[rstest::rstest]
#[tokio::test]
async fn a_remote_run_reads_only_its_own_journal(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (remote, remote_worker) = leased(&f, &app, &token).await;
	let (other, other_worker) = leased(&f, &app, &token).await;
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			remote.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update.value("home_node", "aidash://elsewhere").and_where(
				reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(remote.id)),
			);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	f.store
		.export(&TEST_FIXTURE, remote.id, remote.id, None)
		.await
		.unwrap();
	let cross = f
		.store
		.export(&TEST_FIXTURE, remote.id, other.id, None)
		.await;
	assert!(
		matches!(cross, Err(aidash_application::Error::Forbidden)),
		"{cross:?}"
	);
	let tracked: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='run'",
	)
	.bind(remote.id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(tracked, 0);
	f.store
		.release_lease(&TEST_FIXTURE, remote.id, remote_worker)
		.await
		.unwrap();
	f.store
		.release_lease(&TEST_FIXTURE, other.id, other_worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn begin_compaction_abandons_open_attempts_and_enforces_the_call_budget(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	project(&mut run, 3, 0);
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let first = attempt(&run, 1, 2);
	let second = attempt(&run, 1, 3);
	let exhausted = attempt(&run, 1, 3);
	// Act
	ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&first,
		lifetime(2),
	)
	.await
	.unwrap();
	ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&second,
		lifetime(2),
	)
	.await
	.unwrap();
	let refused = ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&exhausted,
		lifetime(2),
	)
	.await;
	// Assert: the spent budget is typed, and every earlier attempt is settled.
	assert!(
		matches!(
			refused,
			Err(aidash_application::Error::SummaryExhausted(ref block))
				if block.details.scope == SummaryScope::Run && block.details.used == 2 && block.details.limit == 2
		),
		"{refused:?}"
	);
	assert_eq!(
		outcomes(&f.store, run.id).await,
		vec![
			(first.id, Some("abandoned".into()), true),
			(second.id, Some("abandoned".into()), true),
		]
	);
	// A foreign lease cannot record an attempt.
	assert!(matches!(
		ExecutionStore::begin_compaction(
			&f.store.for_run(TEST_FIXTURE),
			&run,
			Uuid::new_v4(),
			&attempt(&run, 1, 3),
			lifetime(9)
		)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn adoption_requires_an_open_attempt_and_its_journaled_range(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	project(&mut run, 3, 0);
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let mut compacted = run.clone();
	compacted.context.history.retain(|entry| entry.seq == 3);
	compacted.context.compactions += 1;
	// An unknown attempt is not open.
	assert!(matches!(
		ExecutionStore::adopt_compaction(
			&f.store.for_run(TEST_FIXTURE),
			&compacted,
			worker,
			Uuid::new_v4(),
			&adopted(),
		)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
	// The journal does not cover the attempt's source range.
	let beyond = attempt(&run, 1, 9);
	ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&beyond,
		lifetime(9),
	)
	.await
	.unwrap();
	assert!(matches!(
		ExecutionStore::adopt_compaction(
			&f.store.for_run(TEST_FIXTURE),
			&compacted,
			worker,
			beyond.id,
			&adopted(),
		)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
	assert_eq!(
		f.store
			.run(&TEST_FIXTURE, run.id)
			.await
			.unwrap()
			.context
			.history
			.len(),
		3
	);
	assert_eq!(
		outcomes(&f.store, run.id).await,
		vec![(beyond.id, None, false)]
	);
	// A settled attempt cannot be adopted.
	let insufficient = attempt(&run, 1, 2);
	ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&insufficient,
		lifetime(9),
	)
	.await
	.unwrap();
	ExecutionStore::settle_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		insufficient.id,
		&Settlement {
			outcome: Outcome::Insufficient,
			reason: None,
			candidate_digest: Some("sha256:candidate".into()),
			after_tokens: Some(900),
		},
	)
	.await
	.unwrap();
	assert!(matches!(
		ExecutionStore::adopt_compaction(
			&f.store.for_run(TEST_FIXTURE),
			&compacted,
			worker,
			insufficient.id,
			&adopted(),
		)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
	// Act: an open attempt whose range is journaled.
	let accepted = attempt(&run, 1, 2);
	ExecutionStore::begin_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&run,
		worker,
		&accepted,
		lifetime(9),
	)
	.await
	.unwrap();
	ExecutionStore::adopt_compaction(
		&f.store.for_run(TEST_FIXTURE),
		&compacted,
		worker,
		accepted.id,
		&adopted(),
	)
	.await
	.unwrap();
	// Assert: projection, attempt and event changed together.
	let saved = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(saved.context.history.len(), 1);
	assert_eq!(saved.context.compactions, run.context.compactions + 1);
	assert_eq!(
		outcomes(&f.store, run.id).await,
		vec![
			(beyond.id, Some("abandoned".into()), true),
			(insufficient.id, Some("insufficient".into()), true),
			(accepted.id, Some("adopted".into()), true),
		]
	);
	assert_eq!(journal_rows(&f.store, run.id).await.len(), 3);
	let compactions: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("events"))
			.and_where(Expr::col("kind").eq(Expr::value("context.compacted")))
			.and_where(SimpleExpr::CustomWithExpr(
				"(data->>'run_id' = ?)".to_owned(),
				vec![Expr::value(run.id.to_string()).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(compactions, 1);
	// Adoption is single-use.
	assert!(matches!(
		ExecutionStore::adopt_compaction(
			&f.store.for_run(TEST_FIXTURE),
			&compacted,
			worker,
			accepted.id,
			&adopted(),
		)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

/// Source checkpoints adopt their stored revision and retain the lease so
/// the same step can continue after thread recovery.
#[rstest::rstest]
#[tokio::test]
async fn a_source_checkpoint_is_durable_and_keeps_the_lease(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	run.recovery.degraded.outage = true;
	run = f
		.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let revision = run.revision;
	// Act
	run.recovery.degraded.recovered();
	ExecutionStore::recover_sources(&f.store.for_run(TEST_FIXTURE), &mut run, worker)
		.await
		.unwrap();
	// Assert: the saved revision is adopted, the lease still admits the step's
	// next save, and a reload sees recovery.
	assert_eq!(run.revision, revision + 1);
	assert!(!run.recovery.degraded.outage);
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	assert!(
		!f.store
			.run(&TEST_FIXTURE, run.id)
			.await
			.unwrap()
			.recovery
			.degraded
			.outage
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn provider_tools_activity_remains_inspectable_after_projection_compaction(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	project(&mut run, 0, 0);
	let activity = json!({"type":"web_search_call","action":{"query":"test"},"result":{"url":"https://example.com"}});
	run.context.push(ContextEvent::Assistant {
		epoch: 1,
		text: "Reported source".into(),
		calls: vec![],
		provider_activity: vec![activity.clone()],
		reasoning: None,
	});
	run.context.push(event(2));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	run.context.history.clear();
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let (status, details) = request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{}", run.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{details}");
	assert!(
		details["run"]["context"]["history"]
			.as_array()
			.unwrap()
			.is_empty()
	);
	assert_eq!(
		details["provider_tool_activity"].as_array().unwrap().len(),
		1
	);
	assert_eq!(
		details["provider_tool_activity"][0]["items"],
		json!([activity])
	);
	let (status, page) = request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{}?offset=100", run.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{page}");
	assert!(page.get("provider_tool_activity").is_none());
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn provider_container_pin_survives_recovery_and_terminal_state(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_application::{
		provider_access::{Context, ProviderAccess},
		tenancy::TenancyScope,
	};
	use aidash_server::apps::{
		execution::models::{
			Run as Record,
			states::{RunControl, RunPhase},
		},
		identity::repositories::provider_credentials::AdmittedAccess,
	};
	use reinhardt::db::orm::Model;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (run, worker) = leased(&f, &app, &token).await;
	// Provider tools need Data Protection Level No Restriction, and a new
	// Tenant starts at No Training (#961).
	f.store
		.pool
		.atomic(&TenancyScope::tenant("acme").unwrap(), async |tx| {
			use aidash_server::apps::identity::models::TenantDataProtection;
			TenantDataProtection::objects()
				.delete_with_executor(tx, "acme".to_owned())
				.await
				.map_err(reinhardt::core::exception::Error::from)?;
			let policy = TenantDataProtection::build()
				.tenant("acme".to_owned())
				.level("no_restriction".to_owned())
				.forbid_plan_connections(false)
				.forbid_keyless_endpoints(false)
				.updated_at(chrono::Utc::now())
				.updated_by("fixture".to_owned())
				.finish();
			TenantDataProtection::objects()
				.insert_with_executor(tx, &policy)
				.await
				.map_err(reinhardt::core::exception::Error::from)?;
			Ok(())
		})
		.await
		.unwrap();
	let context = Context {
		tenant: "acme".into(),
		run: Some(run.id),
		..Default::default()
	};
	let policy = json!({"type":"disabled"});
	let first =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			AdmittedAccess {
				store: f.store.clone(),
			}
			.provider_container(outside, &context, &policy)
			.await
		}))
		.await
		.unwrap();
	assert_eq!(first, format!("aidash_{}", run.id.simple()));
	let recovered = AdmittedAccess {
		store: f.store.clone(),
	};
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			recovered
				.provider_container(outside, &context, &policy)
				.await
		}))
		.await
		.unwrap(),
		first
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			recovered
				.provider_container(
					outside,
					&context,
					&json!({"type":"allowlist","allowed_domains":["example.com"]}),
				)
				.await
		}))
		.await
		.unwrap_err()
		.to_string()
		.contains("NETWORK_CHANGED")
	);
	let scope = TenancyScope::tenant("acme").unwrap();
	for (phase, control) in [
		(RunPhase::Failed, RunControl::Active),
		(RunPhase::Cancelled, RunControl::Cancelled),
	] {
		f.store
			.control_pool
			.atomic(&scope, async |tx| {
				Record::objects()
					.filter(Record::field_id().eq(run.id))
					.update_fields_with_conn(tx, [(Record::field_phase(), phase)])
					.await?;
				Record::objects()
					.filter(Record::field_id().eq(run.id))
					.update_fields_with_conn(tx, [(Record::field_control(), control)])
					.await?;
				Ok(())
			})
			.await
			.unwrap();
		assert!(
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					recovered
						.provider_container(outside, &context, &policy)
						.await
				}
			))
			.await
			.unwrap_err()
			.to_string()
			.contains("RUN_ENDED")
		);
		let pin = f
			.store
			.control_pool
			.atomic(&scope, async |tx| {
				let row = Record::objects()
					.filter(Record::field_id().eq(run.id))
					.all_with_executor(tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?
					.pop()
					.unwrap();
				Ok(row.provider_container.unwrap().0)
			})
			.await
			.unwrap();
		assert_eq!(pin, json!({"id":first,"network_policy":policy}));
	}
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn provider_warning_approval_persists_its_exact_disclosure(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_application::tenancy::TenancyScope;
	use aidash_server::apps::identity::models::AuthorizationCatalogHistory;
	use reinhardt::db::orm::Model;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (run, worker) = leased(&f, &app, &token).await;
	let mut input = json!({"node":run.node,"entry":{"id":"provider.openrouter.shell","version":"1.0.0"},"enabled":true,"expected_revision":0});
	let path = "/api/authorization/acme/catalog".to_owned();
	let (status, body) = request(&app, &token, "POST", &path, input.clone()).await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string()
			.contains("PROVIDER_TOOL_ACKNOWLEDGMENT_REQUIRED")
	);
	input["provider_warning_acknowledged"] = json!(true);
	let (status, body) = request(&app, &token, "POST", &path, input).await;
	assert_eq!(status, 200, "{body}");
	let records = f
		.store
		.control_pool
		.atomic(&TenancyScope::tenant("acme").unwrap(), async |tx| {
			Ok(AuthorizationCatalogHistory::objects()
				.filter(
					AuthorizationCatalogHistory::field_entry_key().eq("provider.openrouter.shell"),
				)
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?)
		})
		.await
		.unwrap();
	assert_eq!(records.len(), 1);
	assert_eq!(records[0].revision, 1);
	assert_eq!(
		records[0].provider_warning_acknowledgment,
		aidash_domain::tool::provider_tools::warning_acknowledgment(
			"provider.openrouter.shell",
			"1.0.0"
		)
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn default_summary_allowance_releases_proven_pre_dispatch_failures(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	project(&mut run, 3, 0);
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let store = f.store.for_run(TEST_FIXTURE);
	// All eight reservations close before dispatch. No new lease or acceptance intervenes.
	for _ in 0..8 {
		let next = attempt(&run, 1, 3);
		store
			.begin_compaction(&run, worker, &next, DEFAULT)
			.await
			.unwrap();
		store
			.settle_compaction(
				&run,
				worker,
				next.id,
				&Settlement {
					outcome: Outcome::Unavailable,
					reason: None,
					candidate_digest: None,
					after_tokens: None,
				},
			)
			.await
			.unwrap();
	}
	let ninth = attempt(&run, 1, 3);
	store
		.begin_compaction(&run, worker, &ninth, DEFAULT)
		.await
		.unwrap();
	let recorded = outcomes(&f.store, run.id).await;
	assert_eq!(recorded.len(), 9);
	assert!(recorded.contains(&(ninth.id, None, false)));
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[path = "support/late_subnode.rs"]
mod late_subnode;

async fn released(store: &Store, run: Uuid) -> bool {
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let released = Store::journal_evidence_released(&mut tx, run)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	released
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_preserves_sequence_and_refuses_late_saves(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	let pool = f.store.pool.fixture_driver();
	project(&mut run, 3, 1);
	f.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let clear = "DELETE FROM run_context_events WHERE run_id = $1";
	sqlx::query(clear).bind(run.id).execute(pool).await.unwrap();
	run.context.push(event(4));
	f.store
		.for_run(TEST_FIXTURE)
		.journal_context(&run, worker)
		.await
		.unwrap();
	let rows = journal_rows(&f.store, run.id).await;
	assert_eq!(rows.iter().map(|row| row.0).collect::<Vec<_>>(), [4]);
	// Simulate removal racing a stale worker that still holds its projection.
	sqlx::query("UPDATE run_context_journals SET journal_state = 'Closed' WHERE run_id = $1")
		.bind(run.id)
		.execute(pool)
		.await
		.unwrap();
	assert!(!released(&f.store, run.id).await);
	sqlx::query(clear).bind(run.id).execute(pool).await.unwrap();
	run.context.push(event(5));
	for state in ["Expired", "Erased"] {
		sqlx::query("UPDATE run_context_journals SET journal_state = $2 WHERE run_id = $1")
			.bind(run.id)
			.bind(state)
			.execute(pool)
			.await
			.unwrap();
		assert!(matches!(
			f.store
				.save_run(
					&TEST_FIXTURE,
					&run,
					worker,
					aidash_domain::run_state::RunEventKind::SourcesObserved
				)
				.await,
			Err(aidash_server::Error::JournalExpired)
		));
		assert!(matches!(
			f.store
				.for_run(TEST_FIXTURE)
				.journal_context(&run, worker)
				.await,
			Err(aidash_application::Error::JournalExpired)
		));
		assert!(journal_rows(&f.store, run.id).await.is_empty());
		let last: i64 =
			sqlx::query_scalar("SELECT last_seq FROM run_context_journals WHERE run_id = $1")
				.bind(run.id)
				.fetch_one(pool)
				.await
				.unwrap();
		assert_eq!(last, 4);
		assert_eq!(
			f.store
				.run(&TEST_FIXTURE, run.id)
				.await
				.unwrap()
				.context
				.journal
				.head,
			3
		);
		let (status, details) = request(
			&app,
			&token,
			"GET",
			&format!("/api/executions/{}", run.id),
			Value::Null,
		)
		.await;
		assert_eq!(status, 410, "{details}");
		assert_eq!(details["code"], "journal_expired");
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::completed("COMPLETED", true, "pending")]
#[case::failed("FAILED", true, "pending")]
#[case::disabled("COMPLETED", false, "not_applicable")]
#[case::cancelled("CANCELLED", true, "not_applicable")]
#[tokio::test]
async fn journal_lifecycle_terminal_save(
	#[case] phase: &str,
	#[case] dreaming: bool,
	#[case] expected: &str,
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_domain::run_state::{RunEventKind, RunState, TerminalState};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	assert!(!released(&f.store, run.id).await);
	if !dreaming {
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		Store::set_journal_dreaming(&mut tx, run.id, false)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	project(&mut run, 3, 0);
	let kind;
	(run.state, kind) = match phase {
		"COMPLETED" => (
			RunState::Completed(TerminalState {}),
			RunEventKind::Completed,
		),
		"FAILED" => (RunState::Failed(TerminalState {}), RunEventKind::Failed),
		_ => (
			RunState::Cancelled(TerminalState {}),
			RunEventKind::Cancelled,
		),
	};
	f.store
		.save_run(&TEST_FIXTURE, &run, worker, kind)
		.await
		.unwrap();
	let metadata: (String, String, i64, bool) = sqlx::query_as(
		"SELECT journal_state, extraction_outcome, last_seq, grace_until = closed_at + interval '7 days' FROM run_context_journals WHERE run_id = $1"
	).bind(run.id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(metadata, ("Closed".into(), expected.into(), 3, true));
	assert_eq!(journal_rows(&f.store, run.id).await.len(), 3);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_requires_released_ranges_and_settled_item_proofs(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	let pool = f.store.pool.fixture_driver();
	project(&mut run, 3, 0);
	f.store
		.for_run(TEST_FIXTURE)
		.journal_context(&run, worker)
		.await
		.unwrap();
	{
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("phase"), "FAILED")
					.value(reinhardt::query::Alias::new("control"), "PAUSED")
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run.id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(!released(&f.store, run.id).await);
	{
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("control"), "ACTIVE")
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run.id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(released(&f.store, run.id).await);
	let subnode = late_subnode::seed_subnode(&f, run.id, &[]).await;
	{
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				run.task_id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(
						reinhardt::query::Alias::new("journal_range"),
						json!({"from_seq":1,"through_seq":3}),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run.task_id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(!released(&f.store, run.id).await);
	{
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Subnodes,
			vec![aidash_server::database::lock_order::LockKey::Uuid(subnode)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("state"), "dissolved")
					.value(reinhardt::query::Alias::new("ended_reason"), "dissolved")
					.value_expr(
						reinhardt::query::Alias::new("ended_at"),
						reinhardt::query::Expr::cust("now()"),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(subnode)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(released(&f.store, run.id).await);
	{
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				run.task_id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(
						reinhardt::query::Alias::new("work_queue_item_task_id"),
						run.task_id,
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run.task_id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(!released(&f.store, run.id).await);
	sqlx::query("INSERT INTO subnode_journal_items (subnode,tenant,node,card,queue,item,child_task,status,record) SELECT thread_id,tenant,node,thread_id,'evidence','page',task_id,'running','{}' FROM task_executions WHERE id=$1")
		.bind(run.id).execute(pool).await.unwrap();
	for (status, expected) in [
		("running", false),
		("needs_reconciliation", false),
		("delivery_check", false),
		("completed", true),
	] {
		sqlx::query("UPDATE subnode_journal_items SET status=$2 WHERE child_task=$1")
			.bind(run.task_id)
			.bind(status)
			.execute(pool)
			.await
			.unwrap();
		assert_eq!(released(&f.store, run.id).await, expected, "{status}");
	}
	cleanup(f, &url, &schema).await;
}
