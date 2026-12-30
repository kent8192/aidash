//! A receiver records Outside Versions for a Task held only at Home.
use super::*;
use aidash_application::{
	ports::{lineage::LineageRepository as _, settlement::SettlementRepository as _},
	tenancy::TenancyScope,
};
use aidash_domain::{
	RunControl, RunPhase, TaskStatus,
	deliverable::OutsideVersion,
	settlement::{AttemptId, DeliverableBinding, DeliverableKind},
};
use aidash_server::apps::{
	execution::repositories::settlement::SettlementRepository,
	workspaces::repositories::lineage::LineageRepository,
};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

fn version(revision: &str) -> OutsideVersion {
	OutsideVersion {
		system: "Notebook".into(),
		item: "sample-a".into(),
		version: revision.into(),
		url: Some("https://example.invalid/sample/a".into()),
	}
}

#[rstest::rstest]
#[tokio::test]
async fn receiver_notes_reach_the_home_completion_and_both_settlements(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let first = version("revision-1");
	let second = version("revision-2");
	let notes = [first.clone(), first.clone(), second.clone()];
	p.model.material_calls.lock().await.extend(
		notes
			.iter()
			.map(|note| ("deliverable_note".into(), json!(note))),
	);

	for _ in 0..20 {
		let run = p.run().await;
		assert_eq!(run.control, RunControl::Active, "{:?}", run.causes);
		if run.phase().is_terminal() {
			break;
		}
		p.step().await;
	}
	let run = p.run().await;
	assert_eq!(run.phase(), RunPhase::Completed, "{:?}", run.causes);
	assert_eq!(p.requests.lock().await.len(), notes.len() + 1);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let mut completed = snapshot
		.messages
		.iter()
		.filter_map(|message| Some((message.id, message.completion.as_ref()?)));
	let (message, completion) = completed.next().unwrap();
	assert!(completed.next().is_none());
	assert_eq!(completion.deliverable.outside_versions, notes);

	// Two distinct versions, even though the first was noted twice. Both
	// Nodes must identify the outputs by the same producing attempt.
	let scope = TenancyScope::tenant("acme").unwrap();
	let attempt = AttemptId::for_run(p.admission, 0);
	let graph = aidash_server::database::test_root(async |outside| {
		LineageRepository {
			store: p.a.store.clone(),
		}
		.load_graph(outside, &scope, p.task)
		.await
	})
	.await
	.unwrap();
	let handed = graph.handed_over(message);
	assert_eq!(handed.len(), 2);
	for node in [&p.a, &p.b] {
		let record = aidash_server::database::test_root(async |outside| {
			SettlementRepository {
				store: node.store.clone(),
			}
			.latest_for_run(outside, &scope, p.admission)
			.await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(record.completion_message_id(), Some(message));
		let produced = record.produced_deliverables();
		assert_eq!(produced.len(), 2);
		for output in produced {
			assert_eq!(output.kind(), DeliverableKind::OutsideReference);
			assert_eq!(output.producer_attempt(), attempt);
			assert_eq!(graph.produced().get(&output.id()), Some(output));
			assert!(handed.contains(&output.id()));
		}
	}
	for note in [first, second] {
		assert!(handed.iter().any(|id| {
			graph.bindings_for(*id)
				== [DeliverableBinding::OutsideVersion {
					deliverable_id: *id,
					version: note.clone(),
				}]
		}));
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoking_before_a_receiver_note_keeps_it_out_of_the_run(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.model
		.material_calls
		.lock()
		.await
		.push_back(("deliverable_note".into(), json!(version("revision-1"))));
	step_to_model_request(&p, 1).await;
	assert_eq!(p.run().await.phase(), RunPhase::ToolCall);
	let (status, body) =
		p.aa.post_as(
			&p.token,
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			json!({}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	p.step().await;
	assert_eq!(p.run().await.control, RunControl::Paused);
	// orm-query-exception: count Runs with any persisted version for this Task.
	let noted: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(outside_versions)"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(p.task)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(noted, 0);
	p.close().await;
}

pub(super) struct NoteProbe {
	receiver: sqlx::PgPool,
	home: sqlx::PgPool,
	run: Uuid,
	grant: Uuid,
	committed: std::sync::OnceLock<Value>,
}

impl NoteProbe {
	// The Home request that restores the lease cannot proceed until this
	// independent connection sees the note and the revocation commits.
	pub(super) async fn before_refresh(&self) {
		if self.committed.get().is_some() {
			return;
		}
		// orm-query-exception: observe committed JSON from an independent fixture connection.
		let notes: Option<Value> = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("outside_versions"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(self.run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&self.receiver)
		.await
		.unwrap();
		if let Some(notes) = notes {
			// orm-query-exception: inject Home revocation before serving the lease refresh.
			let changed = sqlx::query(
				&Query::update()
					.table(Alias::new("authorization_remote_grants"))
					.value(Alias::new("revoked"), true)
					.and_where(Expr::col("id").eq(Expr::value(self.grant)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&self.home)
			.await
			.unwrap();
			assert_eq!(changed.rows_affected(), 1);
			self.committed.set(notes).unwrap();
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn revocation_after_note_commit_pauses_without_a_false_receipt(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model
		.material_calls
		.lock()
		.await
		.push_back(("deliverable_note".into(), json!(version("first"))));
	step_to_model_request(&p, 1).await;
	assert_eq!(p.run().await.phase(), RunPhase::ToolCall);
	let probe = p.peers.note_probe.get_or_init(|| NoteProbe {
		receiver: p.b.store.pool.fixture_driver().clone(),
		home: p.a.store.pool.fixture_driver().clone(),
		run: p.admission,
		grant: p.grant,
		committed: Default::default(),
	});
	p.step().await;
	let notes = probe
		.committed
		.get()
		.expect("committed before refresh")
		.as_object()
		.unwrap();
	assert_eq!(notes.len(), 1);
	let run = p.run().await;
	assert_eq!(run.control, RunControl::Paused, "{:?}", run.causes);
	assert_eq!(run.phase(), RunPhase::ToolCall);
	// orm-query-exception: inspect durable receipt state independently of the paused worker.
	let calls: Vec<(String, String, Option<Value>)> = sqlx::query_as(
		&Query::select()
			.columns(["idempotency_key", "status", "result"].map(Alias::new))
			.from(Alias::new("invocations"))
			.and_where(Expr::col("run_id").eq(Expr::value(p.admission)))
			.and_where(Expr::col("tool").eq("deliverable_note"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&probe.receiver)
	.await
	.unwrap();
	assert_eq!(
		calls,
		vec![(notes.keys().next().unwrap().clone(), "STARTED".into(), None)]
	);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		snapshot
			.messages
			.iter()
			.all(|message| message.completion.is_none())
	);
	let graph = aidash_server::database::test_root(async |outside| {
		LineageRepository {
			store: p.a.store.clone(),
		}
		.load_graph(outside, &TenancyScope::tenant("acme").unwrap(), p.task)
		.await
	})
	.await
	.unwrap();
	assert!(
		graph
			.produced_by(AttemptId::for_run(p.admission, 0))
			.is_empty()
	);
	p.close().await;
}
