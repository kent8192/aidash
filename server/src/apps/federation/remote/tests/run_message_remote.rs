#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
use aidash_server::{domain::NewTask, harness::Harness};
use common::{bootstrap_conducted, cleanup};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::json;
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
async fn committed_fence_survives_delayed_release_and_terminal_transition_is_atomic(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, _token, handoff) =
		bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let run = handoff.agent_run;
	assert!(
		(Harness {
			federation: f.clone()
		})
		.worker_once()
		.await
		.unwrap()
	);
	let task = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, run.task_id).await
	})
	.await
	.unwrap();
	let owner = task.owner.clone().unwrap();
	let key = format!("human:{}:{}", run.id, Uuid::new_v4());
	test_root(async |outside| {
		f.store
			.reserve_remote_run_message(
				outside,
				&TEST_FIXTURE,
				task.id,
				run.id,
				"aidash://executor",
				&key,
				"correction",
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.store
			.commit_remote_run_message(outside, &TEST_FIXTURE, task.id, run.id, &key, "correction")
			.await
	})
	.await
	.unwrap();
	// Model the executor binding the durable input sequence after local admission.
	{
		let query_bind_1 = task.id;
		let query_bind_2 = run.id;
		let query_bind_3 = &key;
		sqlx::query(
			&Query::update()
				.table(Alias::new("remote_run_message_fences"))
				.value_expr(Alias::new("input_seq"), Expr::cust("1"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ? AND run_id = ? AND idempotency_key = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
						Expr::value(query_bind_3.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	// A rejection response from an earlier overlapping attempt can arrive after
	// the successful commit. It must not delete the non-expiring fence.
	test_root(async |outside| {
		f.store
			.release_remote_run_message(
				outside,
				&TEST_FIXTURE,
				task.id,
				run.id,
				"aidash://executor",
				std::slice::from_ref(&key),
			)
			.await
	})
	.await
	.unwrap();
	let retained: bool = sqlx::query_scalar(
		"SELECT EXISTS(SELECT 1 FROM remote_run_message_fences WHERE task_id = $1 AND run_id = $2 AND idempotency_key = $3 AND expires_at IS NULL AND NOT consumed)",
	)
	.bind(task.id)
	.bind(run.id)
	.bind(&key)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(retained);
	assert!(
		f.store
			.transition(
				&TEST_FIXTURE,
				task.id,
				task.revision,
				&owner,
				aidash_server::domain::TaskStatus::Cancelled
			)
			.await
			.is_err(),
		"the committed correction must fence an ordinary terminal transition"
	);
	let cancelled = f
		.store
		.transition_remote_run_message_terminal(
			&TEST_FIXTURE,
			task.id,
			task.revision,
			&owner,
			aidash_server::domain::TaskStatus::Cancelled,
			run.id,
			std::slice::from_ref(&key),
		)
		.await
		.unwrap();
	assert_eq!(cancelled.status.as_str(), "CANCELLED");
	let consumed: bool = sqlx::query_scalar(
		"SELECT consumed FROM remote_run_message_fences WHERE task_id = $1 AND idempotency_key = $2",
	)
	.bind(task.id)
	.bind(&key)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(consumed);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn peer_prefixed_legacy_output_checks_remote_fence_without_a_local_run(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Retain the disposable environment through the remote fence assertions.
	let runtime_owner = runtime.await;
	let (f, url, schema) = runtime_owner.parts();
	let scope = common::tenant_scope(&f.store, "acme").await;
	let thread = f
		.store
		.create_thread(&scope, "alice", "Remote output fence")
		.await
		.unwrap();
	let task = f
		.store
		.create_task(
			&TEST_FIXTURE,
			thread.id,
			&NewTask {
				task_model: None,
				title: "Remote task".into(),
				description: "Fence stale output".into(),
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
	let remote_run = Uuid::new_v4();
	let input_key = format!("human:{remote_run}:{}", Uuid::new_v4());
	test_root(async |outside| {
		f.store
			.reserve_remote_run_message(
				outside,
				&TEST_FIXTURE,
				task.id,
				remote_run,
				"aidash://executor",
				&input_key,
				"remote correction",
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		f.store
			.commit_remote_run_message(
				outside,
				&TEST_FIXTURE,
				task.id,
				remote_run,
				&input_key,
				"remote correction",
			)
			.await
	})
	.await
	.unwrap();
	let peer_output_key = format!("aidash://executor:{}:{remote_run}:0:output", task.id);
	assert!(
		f.store
			.message(
				&TEST_FIXTURE,
				thread.id,
				"agent@aidash://executor",
				"stale peer output",
				Some(&peer_output_key),
			)
			.await
			.is_err(),
		"the database fence must not depend on a home-side executor run row"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_history_references_can_span_multiple_inference_pages(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, _token, handoff) =
		bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let run = handoff.agent_run;
	let initial =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	let mut history = Vec::new();
	for index in 0..20 {
		let key = format!("human:{}:{}", run.id, Uuid::new_v4());
		let message = f
			.store
			.message_record(
				&TEST_FIXTURE,
				run.thread_id,
				"human@remote",
				&format!("history {index}: {}", "x".repeat(4096)),
				Some(&format!("remote-history-{index}")),
			)
			.await
			.unwrap();
		history.push((key, message));
	}
	test_root(async |outside| {
		f.store
			.import_remote_run_messages(outside, &TEST_FIXTURE, run.id, &history, 512)
			.await
	})
	.await
	.expect("pageable references are not subject to one aggregate page cap");
	let inputs =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(inputs.len(), initial.len() + history.len());
	for (key, message) in &history {
		assert!(
			inputs.iter().any(|input| {
				input.idempotency_key == *key
					&& input.message_id == Some(message.id)
					&& input.reference_only
			}),
			"missing history reference {key}"
		);
	}
	let new_key = format!("human:{}:{}", run.id, Uuid::new_v4());
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"latest correction",
				&new_key,
				512,
			)
			.await
	})
	.await
	.expect("historical reference pages do not consume new-message capacity");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_history_import_excludes_summarized_and_observed_inputs_from_pending_budget(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, _token, handoff) =
		bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let run = handoff.agent_run;
	// The conducted handoff already admitted its request. Keep it in the
	// ledger and allow for its serialized size in the fixture's budget.
	let seed = test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap();
	let seed_bytes: usize = seed
		.iter()
		.filter(|row| !row.reference_only)
		.map(|row| {
			json!({"seq":i64::MAX,"sender": row.sender,"content": row.content})
				.to_string()
				.len()
		})
		.sum();
	let limit = 512 + seed_bytes;
	let mut history = Vec::new();
	for index in 0..2 {
		let key = format!("human:{}:{}", run.id, Uuid::new_v4());
		let message = f
			.store
			.message_record(
				&TEST_FIXTURE,
				run.thread_id,
				"human@remote",
				&format!("hist {index}: {}", "x".repeat(180)),
				Some(&format!("remote-budget-{index}")),
			)
			.await
			.unwrap();
		history.push((key, message));
	}
	test_root(async |outside| {
		f.store
			.import_remote_run_messages(outside, &TEST_FIXTURE, run.id, &history, limit)
			.await
	})
	.await
	.unwrap();
	let initial =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(initial.len(), seed.len() + 2);
	assert!(
		initial[seed.len()..]
			.iter()
			.all(|input| !input.reference_only)
	);
	let latest_seq = initial.last().unwrap().seq;

	// Observed without a committed summary still leaves prior inputs in budget.
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.observed_input_seq = latest_seq;
	let mut leased = f
		.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	let refused = test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				&"y".repeat(120),
				&format!("human:{}:{}", run.id, Uuid::new_v4()),
				limit,
			)
			.await
	})
	.await
	.unwrap_err();
	assert!(
		refused
			.to_string()
			.contains("run messages exceed the selected model"),
		"{refused}"
	);

	// Commit summary covering both imported messages with matching observed frontier.
	leased.context.run_message_summary = "Summarized imported history.".into();
	leased.context.run_message_summary_seq = latest_seq;
	leased.observed_input_seq = latest_seq;
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageSummarized,
		)
		.await
		.unwrap();

	let next_message = f
		.store
		.message_record(
			&TEST_FIXTURE,
			run.thread_id,
			"human@remote",
			&"z".repeat(100),
			Some("remote-budget-2"),
		)
		.await
		.unwrap();
	let next_key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let mut batch = history.clone();
	batch.push((next_key.clone(), next_message.clone()));
	test_root(async |outside| {
		f.store
			.import_remote_run_messages(outside, &TEST_FIXTURE, run.id, &batch, limit)
			.await
	})
	.await
	.expect("summarized and observed history frees budget for new imported inputs");

	let after_import =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(after_import.len(), initial.len() + 1);
	for (before, after) in initial.iter().zip(after_import.iter()) {
		assert_eq!(after.seq, before.seq);
		assert_eq!(after.idempotency_key, before.idempotency_key);
		assert_eq!(after.message_id, before.message_id);
		assert_eq!(after.reference_only, before.reference_only);
	}
	assert_eq!(after_import.last().unwrap().idempotency_key, next_key);
	assert_eq!(
		after_import.last().unwrap().message_id,
		Some(next_message.id)
	);
	assert!(!after_import.last().unwrap().reference_only);

	// A follow-up within remaining budget succeeds; an oversized one is rejected.
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				&"w".repeat(100),
				&format!("human:{}:{}", run.id, Uuid::new_v4()),
				limit,
			)
			.await
	})
	.await
	.expect("follow-up within remaining post-summary budget succeeds");
	assert!(
		test_root(async |outside| f
			.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				&"o".repeat(limit + 1),
				&format!("human:{}:{}", run.id, Uuid::new_v4()),
				limit,
			)
			.await)
		.await
		.is_err(),
		"oversized new message must still be rejected"
	);
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;
