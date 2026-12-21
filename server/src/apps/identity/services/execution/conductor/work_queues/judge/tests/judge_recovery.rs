use super::*;
use crate::apps::execution::models::CardHead;
use std::{
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn revoked_generation_survives_blocked_cleanup(
	#[future] database: DatabaseFixture,
	#[case] staged: bool,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		..
	} = two_items_ready_for_judgment(&database).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	let mut head = fed.store.pool.begin(&scope).await.unwrap();
	assert!(CardHead::lock_ordered(&mut *head, card).await.unwrap());
	let mut thread = fed.store.pool.begin(&scope).await.unwrap();
	assert!(
		crate::database::lock_order::query_optional(
			&mut *thread,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(card)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(card)))
				.to_owned(),
			None,
		)
		.await
		.unwrap()
		.is_some()
	);
	let start = tokio::time::Instant::now();
	let mut holder = Some(head);
	let unlock = staged.then(|| {
		let head = holder.take().unwrap();
		tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(115)).await;
			head.rollback().await.unwrap();
		})
	});
	let error = crate::database::sweep::bounded(settle_candidate(
		&fed,
		&scope,
		&candidate,
		Ok((Decision::Changed, None)),
		true,
	))
	.await
	.unwrap_err();
	assert!(crate::database::sweep::busy(&error), "{error:?}");
	// Allow for PostgreSQL reporting the timeout and the rollback round trip.
	assert!(
		start.elapsed() < Duration::from_millis(250),
		"{:?}",
		start.elapsed()
	);
	if let Some(job) = unlock {
		job.await.unwrap();
	}
	if let Some(head) = holder {
		head.rollback().await.unwrap();
	}
	let mut probe = fed.store.pool.begin(&scope).await.unwrap();
	CardHead::lock_nowait(&mut *probe, card).await.unwrap();
	probe.rollback().await.unwrap();
	thread.rollback().await.unwrap();
	let next = advance_under_lock(
		&fed,
		&scope,
		card,
		creator,
		true,
		&mut SettlementPass::default(),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(next.item_task_id, candidate.item_task_id);
	assert_eq!(
		next.exec.judge_generation,
		candidate.exec.judge_generation + 1
	);
	release_unpaid_judge_lease(&fed, &scope, &candidate, true, true).await;
	let mut check = fed.store.pool.begin(&scope).await.unwrap();
	let saved = super::super::super::super::journal::read(&mut *check, card)
		.await
		.unwrap()
		.unwrap();
	assert!(matches_snapshot(&saved, &next));
	assert!(matches!(
		candidate.dispatch(&mut *check).await.unwrap(),
		Some(Dispatch::Revoked)
	));
	assert!(next.dispatch(&mut *check).await.unwrap().is_none());
	check.rollback().await.unwrap();
}

struct Stub(AtomicUsize);
#[async_trait::async_trait]
impl aidash_application::ports::ModelProvider for Stub {
	async fn infer(
		&self,
		_: ModelRequest,
		_: &dyn aidash_application::ports::InferenceProgressSink,
	) -> aidash_application::Result<aidash_domain::provider::ModelResponse> {
		self.0.fetch_add(1, Ordering::SeqCst);
		let mut reply = model_text_response(r#"{"verdict":"met","reason":"Verified."}"#);
		reply.reported.cost = Some(aidash_domain::provider::usage::ProviderCost {
			nanocredits: 17,
			upstream_nanocredits: None,
		});
		Ok(reply)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn receipt_refusal_retries_only_accounting(#[future] database: DatabaseFixture) {
	let database = database.await;
	let goal = "Verify the page.";
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some(goal)).await;
	// A real Conductor has entered a worker Stint before it can create
	// a queue. Give its auxiliary model call that same ownership.
	let execution = Query::select()
		.expr(Expr::value(Uuid::new_v4()))
		.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
		.expr(Expr::current_timestamp())
		.expr(Expr::value(Uuid::new_v4()))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(creator)))
		.to_owned();
	native::query(
		&Query::insert()
			.into_table(Alias::new("stints"))
			.columns(
				[
					"id",
					"tenant",
					"run_id",
					"agent_id",
					"agent_version",
					"node",
					"started_at",
					"lease_owner",
				]
				.map(Alias::new),
			)
			.from_subquery(execution)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await
	.unwrap();
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	// Fixture-only trigger DDL. Sequence increments survive transaction rollback.
	sqlx::raw_sql(r#"
 CREATE SEQUENCE receipt_attempt;
 CREATE FUNCTION refuse_first_result() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
 BEGIN
 IF NEW.call_key LIKE 'wq-judge-result:%' AND NEW.call_key NOT LIKE '%:dispatch' THEN
 IF nextval('receipt_attempt') = 1 THEN RAISE EXCEPTION 'receipt busy' USING ERRCODE='55P03'; END IF;
 END IF;
 RETURN NEW;
 END $$;
 CREATE TRIGGER refuse_first_result BEFORE INSERT ON subnode_operation_receipts FOR EACH ROW EXECUTE FUNCTION refuse_first_result();
 "#).execute(&database.owner_connection.clone().into_postgres().unwrap()).await.unwrap();
	let snapshot = evidence::collect(&fed, &scope, &candidate, false)
		.await
		.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let decision = tokio::time::timeout(
		Duration::from_secs(10),
		run_item_goal_judge(&fed, &scope, &candidate, goal, &snapshot, false, &|_| {
			Ok(stub.clone())
		}),
	)
	.await
	.unwrap()
	.unwrap();
	assert!(matches!(decision, Decision::Verdict(_)), "{decision:?}");
	let restarted = judge_test_federation(fed.store.clone());
	release_unpaid_judge_lease(&restarted, &scope, &candidate, true, true).await;
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let mut state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	let replay = next_judge_candidate_at(
		&mut tx,
		&mut state,
		creator,
		card,
		&BTreeSet::new(),
		Utc::now() + chrono::Duration::minutes(6),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(
		replay.exec.judge_generation,
		candidate.exec.judge_generation
	);
	assert!(replay.receipt.is_some());
	let spend: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("spent_nanocredits"))
			.from(Alias::new("budget_spend"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(spend.iter().sum::<i64>(), 17);
	tx.rollback().await.unwrap();
	let outcome = judge_item(&restarted, &scope, &replay, false).await;
	assert!(matches!(outcome, Ok((Decision::Verdict(_), _))));
	settle_candidate(&restarted, &scope, &replay, outcome, false)
		.await
		.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn missing_result_after_dispatch_blocks_expiry_and_duplicate_dispatch(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		second_task,
		..
	} = two_items_ready_for_judgment(&database).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	let restarted = judge_test_federation(fed.store.clone());
	release_unpaid_judge_lease(&restarted, &scope, &candidate, true, true).await;
	let mut tx = restarted.store.pool.begin(&scope).await.unwrap();
	let mut state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(matches_snapshot(&state, &candidate));
	let next = next_judge_candidate_at(
		&mut tx,
		&mut state,
		creator,
		card,
		&BTreeSet::from([second_task]),
		Utc::now() + chrono::Duration::minutes(6),
	)
	.await
	.unwrap();
	assert!(next.is_none());
	assert!(candidate.fence(&mut *tx, Dispatch::Started).await.is_err());
	tx.rollback().await.unwrap();
}
