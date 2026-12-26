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
	let task = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	let snapshot =
		p.a.store
			.snapshot(&TEST_FIXTURE, task.thread_id)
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
	let graph = LineageRepository {
		store: p.a.store.clone(),
	}
	.load_graph(&scope, p.task)
	.await
	.unwrap();
	let handed = graph.handed_over(message);
	assert_eq!(handed.len(), 2);
	for node in [&p.a, &p.b] {
		let record = SettlementRepository {
			store: node.store.clone(),
		}
		.latest_for_run(&scope, p.admission)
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
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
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
