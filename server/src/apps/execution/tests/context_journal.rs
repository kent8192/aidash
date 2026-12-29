//! The Context Journal is authoritative; `runs.context` is its lossy projection.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;

use aidash_application::ports::execution::ExecutionStore;
use aidash_application::ports::journal_export::JournalSource;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::context::{
	ContextEvent, HistoryEntry, JournalCursor,
	recovery::{Attempt, Outcome, Settlement, Stage, SummaryAllowance, SummaryScope},
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{
	database::lock_order::LockResource, domain::Run, federation::Federation, store::Store,
};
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
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.context
		.history
		.len(),
		2
	);
	let range = aidash_server::database::test_root(async |outside| {
		ExecutionStore::context_journal(&f.store.for_run(TEST_FIXTURE), outside, run.id, 2, 3).await
	})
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
	let exported = aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &TEST_FIXTURE, run.id, run.id, Some((2, 3)))
			.await
	})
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
		aidash_server::database::test_root(async |outside| ExecutionStore::context_journal(
			&f.store.for_run(TEST_FIXTURE),
			outside,
			run.id,
			5,
			9
		)
		.await)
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
	let missing_target = aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &tenant, reader.id, reader.task_id, None)
			.await
	})
	.await;
	assert!(
		matches!(missing_target, Err(aidash_application::Error::Invalid(_))),
		"{missing_target:?}"
	);
	let missing_reader = aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &tenant, Uuid::new_v4(), target.id, None)
			.await
	})
	.await;
	assert!(
		matches!(missing_reader, Err(aidash_application::Error::NotFound(_))),
		"{missing_reader:?}"
	);
	aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &TEST_FIXTURE, reader.id, target.id, None)
			.await
	})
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
	let result = aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &TEST_FIXTURE, denied_reader.id, other.id, None)
			.await
	})
	.await;
	assert!(
		matches!(&result, Err(error) if error.is_forbidden()),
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
	aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &TEST_FIXTURE, remote.id, remote.id, None)
			.await
	})
	.await
	.unwrap();
	let cross = aidash_server::database::test_root(async |outside| {
		f.store
			.export(outside, &TEST_FIXTURE, remote.id, other.id, None)
			.await
	})
	.await;
	assert!(
		matches!(&cross, Err(error) if error.is_forbidden()),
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
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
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
	let saved = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
		!aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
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
	run.context.push(ContextEvent::MemoryDeletionNotice {
		notice: aidash_domain::memory::DeletionNotice {
			deleted_unit: Uuid::new_v4(),
			deleted_text: "old observation".into(),
			read_deleted_unit: true,
			marked_facts: vec![],
		},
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
	assert_eq!(details["memory_notice_received"], true);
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
		execution::models::Run as Record,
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
	for (phase, control) in [("FAILED", "ACTIVE"), ("CANCELLED", "CANCELLED")] {
		set(&f.store, LockResource::TaskExecutions, run.id, |update| {
			update.value("phase", phase).value("control", control);
			if control == "CANCELLED" {
				update.value("control_source", "system").value_expr(
					Alias::new("control_revision"),
					Expr::cust("control_revision + 1"),
				);
			}
		})
		.await;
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
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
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
		// Inspection stays available and names the state (docs/protocol.md).
		assert_eq!(status, 200, "{details}");
		assert_eq!(details["journal_state"], state);
		assert!(details.get("provider_tool_activity").is_none(), "{details}");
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
	if !dreaming {
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		Store::journal_not_extracted(&mut *tx, run.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let metadata: (String, String, i64, bool) = sqlx::query_as(
		"SELECT journal_state, extraction_outcome, last_seq, grace_until = closed_at + interval '7 days' FROM run_context_journals WHERE run_id = $1"
	).bind(run.id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(metadata, ("Closed".into(), expected.into(), 3, true));
	assert_eq!(journal_rows(&f.store, run.id).await.len(), 3);
	cleanup(f, &url, &schema).await;
}

/// Change one row that `lock_order` guards, as a fixture.
async fn set(
	store: &Store,
	resource: aidash_server::database::lock_order::LockResource,
	id: Uuid,
	build: impl FnOnce(&mut reinhardt::query::UpdateStatement),
) {
	use aidash_server::database::lock_order::{LockKey, LockMode, execute_update_for_mode};
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = execute_update_for_mode(
		&mut *tx,
		resource,
		vec![LockKey::Uuid(id)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			build(update);
			update.and_where(Expr::col("id").eq(Expr::value(id)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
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
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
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
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN control_revision + 1 ELSE control_revision END"),
					)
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
	// The Run works in its team's Subnode; make it the creator, whose journal
	// the range names.
	let subnode: Uuid = sqlx::query_scalar("SELECT id FROM subnodes WHERE thread_id = $1")
		.bind(run.thread_id)
		.fetch_one(pool)
		.await
		.unwrap();
	set(&f.store, LockResource::Subnodes, subnode, |update| {
		update
			.value("creator_run_id", run.id)
			.value("creator_task_id", run.task_id);
	})
	.await;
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

async fn archive_policy(f: &Federation, mode: &str) {
	let admin = common::BrowserMapping::new(f, "acme", "alice").await;
	let path = "/api/tenants/acme/execution-settings";
	let (status, initial) = admin.send("GET", path, Value::Null).await;
	assert_eq!(status, 200, "{initial}");
	let (status, saved) = admin
		.send(
			"PUT",
			path,
			json!({
			"lease_recovery_limit":initial["lease_recovery_limit"],
			"expected_revision":initial["revision"],
			"journal_archive":mode,
			"journal_archive_days":1
			}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["journal_archive"], mode);
	assert_eq!(saved["journal_archive_days"], 1);
}

async fn due_journal(f: &Federation, token: &str, n: u64) -> Run {
	let mut run = conducted_root(f, token).await;
	project(&mut run, n, 0);
	let db = f.store.pool.fixture_driver();
	for entry in &run.context.history {
		let event = entry.durable_event();
		sqlx::query(
			"INSERT INTO run_context_events(tenant,run_id,seq,origin,event,digest) VALUES ('acme', \
		 $1,$2,'appended',$3,$4)",
		)
		.bind(run.id)
		.bind(entry.seq as i64)
		.bind(&event)
		.bind(aidash_domain::registry::rules::digest(&event))
		.execute(db)
		.await
		.unwrap();
	}
	use aidash_domain::run_state::{RunState, TerminalState, encode};
	let pending = encode(&RunState::Failed(TerminalState {}), &Default::default()).unwrap();
	set(&f.store, LockResource::TaskExecutions, run.id, |update| {
		update.value("phase", "FAILED").value("pending", pending);
	})
	.await;
	sqlx::query(
		"UPDATE run_context_journals SET grace_until=now(), hard_ttl_at=now() WHERE run_id=$1",
	)
	.bind(run.id)
	.execute(db)
	.await
	.unwrap();
	run
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_archive_read_revocation_and_expiration(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_application::ports::blob_store::BlobStore;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	archive_policy(&f, "mandatory").await;
	let dir = tempfile::tempdir().unwrap();
	let mut store = f.store.clone();
	store.capabilities =
		aidash_server::capabilities::Runtime::new(aidash_server::capabilities::Profile {
			storage: dir.path().into(),
			..Default::default()
		})
		.unwrap();
	let blobs = aidash_integrations::blob_store::LocalBlobStore::new(dir.path()).unwrap();
	let reader = conducted_root(&f, &token).await;
	let denied = conducted_root(&f, &token).await;
	let a = due_journal(&f, &token, 130).await;
	let b = due_journal(&f, &token, 2).await;
	let db = store.pool.fixture_driver();
	sqlx::query(
		"UPDATE run_context_journals SET extraction_outcome='not_applicable' WHERE run_id=$1",
	)
	.bind(b.id)
	.execute(db)
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| store.sweep_context_journals(outside).await)
		.await
		.unwrap();
	for (run, expected) in [(&a, "unextracted_expired"), (&b, "not_applicable")] {
		let (state, outcome, key, size): (String, String, String, i64) = sqlx::query_as(
			"SELECT journal_state,extraction_outcome,archive_digest,archive_bytes FROM \
		 run_context_journals WHERE run_id=$1",
		)
		.bind(run.id)
		.fetch_one(db)
		.await
		.unwrap();
		assert_eq!(state, "Archived");
		assert_eq!(outcome, expected);
		assert!(size > 0 && blobs.exists("acme", key.parse().unwrap()).await.unwrap());
		assert!(journal_rows(&store, run.id).await.is_empty());
	}
	let lines = aidash_server::database::test_root(async |outside| {
		store
			.export(outside, &TEST_FIXTURE, reader.id, a.id, Some((129, 130)))
			.await
	})
	.await
	.unwrap();
	assert_eq!(lines.iter().map(|l| l.seq).collect::<Vec<_>>(), [129, 130]);
	assert_eq!(lines[0].text.as_deref(), Some("observation 129"));
	sqlx::query(
		"UPDATE run_context_journals SET archived_at=now()-interval '2 days', \
		 maintenance_at=NULL WHERE run_id=$1",
	)
	.bind(b.id)
	.execute(db)
	.await
	.unwrap();
	assert!(matches!(
		aidash_server::database::test_root(async |outside| store
			.export(outside, &TEST_FIXTURE, reader.id, b.id, None)
			.await)
		.await,
		Err(aidash_application::Error::JournalExpired)
	));
	aidash_server::database::test_root(async |outside| store.sweep_context_journals(outside).await)
		.await
		.unwrap();
	let expired: bool = sqlx::query_scalar(
		"SELECT journal_state='Expired' AND archive_digest IS NULL FROM run_context_journals \
		 WHERE run_id=$1",
	)
	.bind(b.id)
	.fetch_one(db)
	.await
	.unwrap();
	assert!(expired);
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-archive-read",
		"effect":"deny",
		"subjects":{"any":true},
		"actions":["run.read"],
		"resources":{"kinds":["run"]}
	}));
	let (status, body) = request(
		&app,
		&common::administrator_token(&store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(matches!(
		aidash_server::database::test_root(async |outside| store
			.export(outside, &TEST_FIXTURE, denied.id, a.id, None)
			.await)
		.await,
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible
		))
	));
	store.erase_run_journal("acme", a.id).await.unwrap();
	// Nothing names the archive any more, so blob collection removes it.
	let erased: bool = sqlx::query_scalar(
		"SELECT journal_state='Erased' AND archive_digest IS NULL AND NOT purge_pending \
		 AND NOT erasure_pending FROM run_context_journals WHERE run_id=$1",
	)
	.bind(a.id)
	.fetch_one(db)
	.await
	.unwrap();
	assert!(erased);
	assert!(matches!(
		aidash_server::database::test_root(async |outside| store
			.export(outside, &TEST_FIXTURE, a.id, a.id, None)
			.await)
		.await,
		Err(aidash_application::Error::JournalExpired)
	));
	// The reader holds a copy. The Run that was refused does not.
	for (run, expected) in [(&reader, "Erased"), (&denied, "Active")] {
		let state: String =
			sqlx::query_scalar("SELECT journal_state FROM run_context_journals WHERE run_id=$1")
				.bind(run.id)
				.fetch_one(db)
				.await
				.unwrap();
		assert_eq!(state, expected);
	}
	drop(store);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_mandatory_archive_failure_retries_without_deleting(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let (_, token) = bootstrap_subject(&f, &fixture.application, "http://127.0.0.1:9").await;
	archive_policy(&f, "mandatory").await;
	let run = due_journal(&f, &token, 2).await;
	let mut store = f.store.clone();
	let file = tempfile::NamedTempFile::new().unwrap();
	store.capabilities =
		aidash_server::capabilities::Runtime::new(aidash_server::capabilities::Profile {
			storage: file.path().into(),
			..Default::default()
		})
		.unwrap();
	for _ in 0..2 {
		aidash_server::database::test_root(async |outside| {
			store.sweep_context_journals(outside).await
		})
		.await
		.unwrap();
	}
	let state: (String, i32, bool) = sqlx::query_as(
		"SELECT journal_state,archive_failures,maintenance_at>now() FROM run_context_journals \
		 WHERE run_id=$1",
	)
	.bind(run.id)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(state, ("Closed".into(), 1, true));
	assert_eq!(journal_rows(&store, run.id).await.len(), 2);
	// Only an explicit change to optional permits fallback at the hard deadline.
	archive_policy(&f, "optional").await;
	sqlx::query("UPDATE run_context_journals SET maintenance_at=NULL WHERE run_id=$1")
		.bind(run.id)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| store.sweep_context_journals(outside).await)
		.await
		.unwrap();
	assert!(journal_rows(&store, run.id).await.is_empty());
	let expired: String =
		sqlx::query_scalar("SELECT journal_state FROM run_context_journals WHERE run_id=$1")
			.bind(run.id)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(expired, "Expired");
	drop(store);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_erase_preempts_lease_and_unsettled_proof(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_domain::run_state::{RunEventKind, RunState, TerminalState};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let (mut run, worker) = leased(&f, &app, &token).await;
	project(&mut run, 3, 0);
	f.store
		.save_run(&TEST_FIXTURE, &run, worker, RunEventKind::SourcesObserved)
		.await
		.unwrap();
	let id = run.id;
	let db = f.store.pool.fixture_driver();
	set(&f.store, LockResource::Tasks, run.task_id, |update| {
		update
			.value("work_queue_item_task_id", run.task_id)
			.value("goal_verdicts", json!([{"reason":"observation 1"}]))
			.value("goal_history", json!([{"reason":"observation 2"}]))
			.value("outcome_reason", "observation 3");
	})
	.await;
	sqlx::query(
		"INSERT INTO subnode_journal_items(subnode,tenant,node,card,queue,item,child_task, \
		 status,record) SELECT thread_id,tenant,node,thread_id,'evidence','page',task_id, \
		 'running',$2 FROM task_executions WHERE id=$1",
	)
	.bind(id)
	.bind(json!({"summary":"observation 2"}))
	.execute(db)
	.await
	.unwrap();

	let exchange = Uuid::new_v4();
	let history = format!("/api/executions/{id}/external-agent-history/{exchange}");
	let report = json!({"records":[{
		"actor": "external_agent",
		"source": "client",
		"sequence": 1,
		"session_id": "session",
		"method": "session/prompt",
		"payload": {"text": "observation 4"},
	}]});
	let (status, stored) = request(&app, &token, "PUT", &history, report.clone()).await;
	assert_eq!(status, 200, "{stored}");

	// The worker still holds the Run. Its journal is closed to readers at once,
	// and nothing is redacted that the worker could write again.
	f.store.erase_run_journal("acme", id).await.unwrap();
	assert!(matches!(
		aidash_server::database::test_root(async |outside| f
			.store
			.export(outside, &TEST_FIXTURE, id, id, None)
			.await)
		.await,
		Err(aidash_application::Error::JournalExpired)
	));
	assert_eq!(journal_rows(&f.store, id).await.len(), 3);
	let pending: (String, bool, bool) = sqlx::query_as(
		"SELECT r.control, j.erasure_pending, j.maintenance_at > now() FROM task_executions r \
		 JOIN run_context_journals j ON j.run_id=r.id WHERE r.id=$1",
	)
	.bind(id)
	.fetch_one(db)
	.await
	.unwrap();
	assert_eq!(pending, ("CANCELLED".into(), true, true));
	let (status, details) = request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{details}");
	assert_eq!(details["journal_state"], "Erased");
	assert_eq!(details["run"]["context"], Value::Null);
	assert!(!details.to_string().contains("observation"), "{details}");
	let mut stale = run.clone();
	stale.context.push(event(4));
	assert!(
		f.store
			.save_run(&TEST_FIXTURE, &stale, worker, RunEventKind::SourcesObserved)
			.await
			.is_err()
	);

	// The worker ends the cancelled Run. One of its operations has no outcome, and
	// another still runs.
	run.state = RunState::Cancelled(TerminalState {});
	f.store
		.save_run(&TEST_FIXTURE, &run, worker, RunEventKind::Cancelled)
		.await
		.unwrap();
	let owner = Uuid::new_v4();
	set(&f.store, LockResource::TaskExecutions, id, |update| {
		update
			.value(
				"causes",
				json!({
					"terminal_cause": {"kind": "could_not", "detail": "observation 7"},
					"unrecorded_calls": [{"tool": "observation 8", "moved_on": true}],
				}),
			)
			.value(
				"pending",
				json!({
					"tenant_deletion": owner,
					"state_version": 1,
					"data": {},
					"recovery": {
						"retry": null,
						"early_abandoned_tasks": [{"id": owner, "title": "observation 9"}],
					},
				}),
			);
	})
	.await;
	sqlx::query(
		"INSERT INTO run_interventions (intervention_id, tenant, run_id, generation, state, kind, \
		 origin, protection, resolvers, detail) VALUES \
		 ($1,'acme',$2,1000,'resolved','human','system','none','[]'::jsonb,'observation 10')",
	)
	.bind(owner)
	.bind(id)
	.execute(db)
	.await
	.unwrap();
	let (uncertain, running) = (Uuid::new_v4(), Uuid::new_v4());
	for (operation, kind, state) in [
		(uncertain, aidash_domain::external_agent::TOOL, "uncertain"),
		(running, "shell", "running"),
	] {
		sqlx::query(
			"INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, \
			 request_key, digest, kind, state, runner_instance, epoch, generation, revision, \
			 policy_revision, subjects, input, result) VALUES \
			 ($1,$1,$2,$1,'acme','alice',$3,'fixture',$4,$5,'lost',0,0,0,0,'[]'::jsonb,$6,$7)",
		)
		.bind(operation)
		.bind(id)
		.bind(operation.to_string())
		.bind(kind)
		.bind(state)
		.bind(json!({"command": "observation 5"}))
		.bind(json!({"stdout": "observation 6", "runner_acknowledged": false}))
		.execute(db)
		.await
		.unwrap();
	}
	let sweep = async || {
		sqlx::query("UPDATE run_context_journals SET maintenance_at=NULL WHERE run_id=$1")
			.bind(id)
			.execute(db)
			.await
			.unwrap();
		aidash_server::database::test_root(async |outside| {
			f.store.sweep_context_journals(outside).await
		})
		.await
		.unwrap();
	};
	let operations = async || {
		sqlx::query_scalar::<_, Value>(
			"SELECT jsonb_object_agg(id, jsonb_build_array(input, result)) FROM core_operations \
			 WHERE run_id=$1",
		)
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
	};
	let gone = json!([
		{},
		{"stdout": "[erased]", "runner_acknowledged": false, "erased": true},
	]);
	sweep().await;
	// The events do not wait for the operations, and nobody has to settle one.
	assert!(journal_rows(&f.store, id).await.is_empty());
	let kept = operations().await;
	assert_eq!(kept[uncertain.to_string()], gone);
	assert!(
		kept[running.to_string()]
			.to_string()
			.contains("observation")
	);
	let pending: bool = sqlx::query_scalar(
		"SELECT erasure_pending AND maintenance_at < now() + interval '10 minutes' FROM \
		 run_context_journals WHERE run_id=$1",
	)
	.bind(id)
	.fetch_one(db)
	.await
	.unwrap();
	assert!(pending);

	// Maintenance completes the erasure when the last operation has ended.
	sqlx::query("UPDATE core_operations SET state='completed' WHERE id=$1")
		.bind(running)
		.execute(db)
		.await
		.unwrap();
	sweep().await;
	assert_eq!(operations().await[running.to_string()], gone);
	let state: (String, bool, Value) = sqlx::query_as(
		"SELECT r.phase, j.journal_state='Erased' AND NOT j.erasure_pending AND NOT \
		 j.purge_pending AND j.provider_activity_summary IS NULL, r.context FROM \
		 task_executions r JOIN run_context_journals j ON j.run_id=r.id WHERE r.id=$1",
	)
	.bind(id)
	.fetch_one(db)
	.await
	.unwrap();
	assert_eq!(
		state,
		(
			"CANCELLED".into(),
			true,
			serde_json::to_value(aidash_domain::context::Context::default()).unwrap()
		)
	);
	let kept: (Value, Value, Vec<String>) = sqlx::query_as(
		"SELECT causes, pending, ARRAY(SELECT DISTINCT detail FROM run_interventions WHERE \
		 run_id=$1) FROM task_executions WHERE id=$1",
	)
	.bind(id)
	.fetch_one(db)
	.await
	.unwrap();
	assert_eq!(
		kept,
		(
			json!({"terminal_cause": {"kind": "could_not"}}),
			json!({
				"tenant_deletion": owner,
				"state_version": 1,
				"data": {},
				"recovery": {"retry": null},
			}),
			vec!["[erased]".to_owned()],
		)
	);
	let task: (Option<Value>, Option<Value>, Option<String>) =
		sqlx::query_as("SELECT goal_verdicts, goal_history, outcome_reason FROM tasks WHERE id=$1")
			.bind(run.task_id)
			.fetch_one(db)
			.await
			.unwrap();
	assert_eq!(task, (None, None, None));
	let record: Value =
		sqlx::query_scalar("SELECT record FROM subnode_journal_items WHERE child_task=$1")
			.bind(run.task_id)
			.fetch_one(db)
			.await
			.unwrap();
	assert_eq!(record, json!({}));
	// The transcript of the External Agent is gone, and no late report returns it.
	let exchanges: i64 =
		sqlx::query_scalar("SELECT count(*) FROM external_agent_exchanges WHERE run_id=$1")
			.bind(id)
			.fetch_one(db)
			.await
			.unwrap();
	assert_eq!(exchanges, 0);
	for (method, body) in [("GET", Value::Null), ("PUT", report)] {
		let (status, refused) = request(&app, &token, method, &history, body).await;
		assert_eq!(status, 410, "{method}: {refused}");
		assert_eq!(refused["code"], "journal_expired");
	}
	f.store.erase_run_journal("acme", id).await.unwrap();
	assert!(journal_rows(&f.store, id).await.is_empty());
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_expiration_preserves_finalized_item(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let (_, token) = bootstrap_subject(&f, &fixture.application, "http://127.0.0.1:9").await;
	let run = due_journal(&f, &token, 2).await;
	let db = f.store.pool.fixture_driver();
	set(&f.store, LockResource::Tasks, run.task_id, |update| {
		update.value("work_queue_item_task_id", run.task_id);
	})
	.await;
	let proof = json!({"verified_bytes":2048,"status":"completed"});
	sqlx::query(
		"INSERT INTO subnode_journal_items(subnode,tenant,node,card,queue,item,child_task, \
		 status,record) SELECT thread_id,tenant,node,thread_id,'evidence','page',task_id, \
		 'delivery_check',$2 FROM task_executions WHERE id=$1",
	)
	.bind(run.id)
	.bind(&proof)
	.execute(db)
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		f.store.sweep_context_journals(outside).await
	})
	.await
	.unwrap();
	assert_eq!(journal_rows(&f.store, run.id).await.len(), 2);
	sqlx::query("UPDATE subnode_journal_items SET status='completed' WHERE child_task=$1")
		.bind(run.task_id)
		.execute(db)
		.await
		.unwrap();
	sqlx::query("UPDATE run_context_journals SET maintenance_at=NULL WHERE run_id=$1")
		.bind(run.id)
		.execute(db)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| {
		f.store.sweep_context_journals(outside).await
	})
	.await
	.unwrap();
	let retained: Value =
		sqlx::query_scalar("SELECT record FROM subnode_journal_items WHERE child_task=$1")
			.bind(run.task_id)
			.fetch_one(db)
			.await
			.unwrap();
	assert_eq!(retained, proof);
	assert!(journal_rows(&f.store, run.id).await.is_empty());
	let state: (String, String, i64) = sqlx::query_as(
		"SELECT journal_state,extraction_outcome,last_seq FROM run_context_journals WHERE run_id=$1",
	)
	.bind(run.id)
	.fetch_one(db)
	.await
	.unwrap();
	assert_eq!(state, ("Expired".into(), "unextracted_expired".into(), 2));
	cleanup(f, &url, &schema).await;
}

#[cfg(feature = "capability-runtime-tests")]
mod fault_injection {
	use super::*;
	use aidash_application::{
		Result,
		ports::blob_store::{
			BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
			memory::MemoryBlobStore,
		},
	};
	use aidash_domain::capabilities::Digest;
	use std::{
		ops::Range,
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
	};
	use tokio::{io::AsyncReadExt, sync::Barrier};

	// Both Run uploads must reach readback before either can return. The first
	// GET changes one byte, the second truncates a byte. Retries see intact data.
	struct Faults {
		inner: MemoryBlobStore,
		reads: AtomicUsize,
		barrier: Barrier,
	}
	#[async_trait::async_trait]
	impl BlobStore for Faults {
		async fn put_if_absent(
			&self,
			t: &str,
			k: Digest,
			n: u64,
			b: BlobReader,
		) -> Result<PutResult> {
			self.inner.put_if_absent(t, k, n, b).await
		}
		async fn get(
			&self,
			t: &str,
			k: Digest,
			r: Option<Range<u64>>,
		) -> Result<Option<BlobReader>> {
			self.inner.get(t, k, r).await
		}
		async fn exists(&self, t: &str, k: Digest) -> Result<bool> {
			self.inner.exists(t, k).await
		}
		async fn delete(&self, t: &str, k: Digest) -> Result<()> {
			self.inner.delete(t, k).await
		}
		async fn delete_tenant(&self, t: &str) -> Result<()> {
			self.inner.delete_tenant(t).await
		}
		async fn put_if_absent_at(
			&self,
			io: OutsideIo<'_>,
			t: &str,
			k: Digest,
			n: u64,
			g: StorageGeneration,
			b: BlobReader,
		) -> Result<PutResult> {
			self.inner.put_if_absent_at(io, t, k, n, g, b).await
		}
		async fn get_at(
			&self,
			io: OutsideIo<'_>,
			t: &str,
			k: Digest,
			g: StorageGeneration,
			r: Option<Range<u64>>,
		) -> Result<Option<BlobReader>> {
			let input = self.inner.get_at(io, t, k, g, r).await?;
			let index = self.reads.fetch_add(1, Ordering::SeqCst);
			if index >= 2 {
				return Ok(input);
			}
			self.barrier.wait().await;
			let mut bytes = vec![];
			input.unwrap().read_to_end(&mut bytes).await.unwrap();
			if index == 0 {
				bytes[0] ^= 1;
			} else {
				bytes.pop();
			}
			Ok(Some(Box::pin(std::io::Cursor::new(bytes))))
		}
		async fn exists_at(
			&self,
			io: OutsideIo<'_>,
			t: &str,
			k: Digest,
			g: StorageGeneration,
		) -> Result<bool> {
			self.inner.exists_at(io, t, k, g).await
		}
		async fn delete_at(
			&self,
			io: OutsideIo<'_>,
			t: &str,
			k: Digest,
			g: StorageGeneration,
		) -> Result<()> {
			self.inner.delete_at(io, t, k, g).await
		}
		async fn stage_stream_at(
			&self,
			io: OutsideIo<'_>,
			t: &str,
			b: BlobReader,
		) -> Result<StagedBlob> {
			self.inner.stage_stream_at(io, t, b).await
		}
		async fn publish_staged_at(
			&self,
			io: OutsideIo<'_>,
			b: StagedBlob,
			g: StorageGeneration,
		) -> Result<PutResult> {
			self.inner.publish_staged_at(io, b, g).await
		}
		async fn abort_staged_at(&self, io: OutsideIo<'_>, b: StagedBlob) -> Result<()> {
			self.inner.abort_staged_at(io, b).await
		}
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn journal_lifecycle_parallel_corrupt_readback_blocks_both_deletions(
		#[future(awt)]
		#[from(native_application)]
		fixture: ApplicationFixture,
	) {
		let (f, url, schema) = fixture.runtime.parts();
		let (_, token) = bootstrap_subject(&f, &fixture.application, "http://127.0.0.1:9").await;
		archive_policy(&f, "mandatory").await;
		let a = due_journal(&f, &token, 3).await;
		let b = due_journal(&f, &token, 5).await;
		let faults = Arc::new(Faults {
			inner: Default::default(),
			reads: AtomicUsize::new(0),
			barrier: Barrier::new(2),
		});
		let mut store = f.store.clone();
		store.capabilities = store.capabilities.clone().with_blob_store(faults.clone());
		tokio::time::timeout(
			std::time::Duration::from_secs(15),
			aidash_server::database::test_root(async |outside| {
				store.sweep_context_journals(outside).await
			}),
		)
		.await
		.unwrap()
		.unwrap();
		assert_eq!(faults.reads.load(Ordering::SeqCst), 2);
		for run in [&a, &b] {
			assert_eq!(
				journal_rows(&store, run.id).await.len(),
				run.context.history.len()
			);
			let blocked: bool = sqlx::query_scalar(
				"SELECT journal_state='Closed' AND archive_failures=1 AND maintenance_at>now() FROM \
		 run_context_journals WHERE run_id=$1",
			)
			.bind(run.id)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
			assert!(blocked);
			sqlx::query("UPDATE run_context_journals SET maintenance_at=NULL WHERE run_id=$1")
				.bind(run.id)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		}
		aidash_server::database::test_root(async |outside| {
			store.sweep_context_journals(outside).await
		})
		.await
		.unwrap();
		for run in [&a, &b] {
			assert!(journal_rows(&store, run.id).await.is_empty());
			assert_eq!(
				aidash_server::database::test_root(async |outside| store
					.export(outside, &TEST_FIXTURE, run.id, run.id, None)
					.await)
				.await
				.unwrap()
				.len(),
				run.context.history.len()
			);
		}
		drop(store);
		cleanup(f, &url, &schema).await;
	}
}
