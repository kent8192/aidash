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
	assert!(CardHead::lock(&mut *head, card).await.unwrap());
	let mut thread = fed.store.pool.begin(&scope).await.unwrap();
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(card)))
		.lock(reinhardt::query::LockType::NoKeyUpdate)
		.lock_behavior(reinhardt::query::LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder);
	assert!(
		native::query(&sql)
			.fetch_optional(&mut *thread)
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

async fn insert_conductor_stint(tx: &mut crate::database::native::Transaction, creator: Uuid) {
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
	.execute(&mut **tx)
	.await
	.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn started_judge_without_receipt_holds_reconciles_and_advances_sibling(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let goal = "Verify the page.";
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		second_task,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some(goal)).await;
	let identity = access.identity.clone();
	insert_conductor_stint(access.tx.native_mut(), creator).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	// Fail the result-receipt write with a non-transient error after durable
	// dispatch + provider invocation to simulate a crash/stop between provider
	// response and durable receipt commit.
	let owner_pool = database.owner_connection.clone().into_postgres().unwrap();
	sqlx::raw_sql(
		r#"
		CREATE FUNCTION fail_judge_result_receipt() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
		BEGIN
			IF NEW.call_key LIKE 'wq-judge-result:%' AND NEW.call_key NOT LIKE '%:dispatch' AND NEW.call_key NOT LIKE '%:unknown-hold' THEN
				RAISE EXCEPTION 'simulated process stop before receipt commit' USING ERRCODE = 'P0001';
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER fail_judge_result_receipt
			BEFORE INSERT ON subnode_operation_receipts
			FOR EACH ROW EXECUTE FUNCTION fail_judge_result_receipt();
		"#,
	)
	.execute(&owner_pool)
	.await
	.unwrap();

	let snapshot = evidence::collect(&fed, &scope, &candidate, false)
		.await
		.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let err = run_item_goal_judge(&fed, &scope, &candidate, goal, &snapshot, false, &|_| {
		Ok(stub.clone())
	})
	.await
	.unwrap_err();
	assert!(!err.is_transient_database(), "{err:?}");
	assert_eq!(
		stub.0.load(Ordering::SeqCst),
		1,
		"real provider stub must have been invoked once"
	);

	// Process restarts after DB recovers.
	sqlx::raw_sql(
		"DROP TRIGGER fail_judge_result_receipt ON subnode_operation_receipts; DROP FUNCTION fail_judge_result_receipt();",
	)
	.execute(&owner_pool)
	.await
	.unwrap();
	let restarted = judge_test_federation(fed.store.clone());

	// Cleanup refuses to release a Started generation.
	release_unpaid_judge_lease(&restarted, &scope, &candidate, true, true).await;

	// Once the lease expires, recovery transitions p1 into a durable
	// unknown-outcome JudgmentHold (distinct from ReadyToJudge), frees its
	// concurrency slot, keeps generation 1 + Dispatch::Started intact, and
	// lets sibling p2 advance with zero duplicate provider calls on p1.
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	let mut pass = SettlementPass::default();
	let first_step = advance_under_lock_at(
		&restarted,
		&scope,
		card,
		creator,
		true,
		&mut pass,
		expired_now,
	)
	.await
	.unwrap();
	assert!(
		first_step.is_none(),
		"first recovery pass transitions p1 into unknown-outcome JudgmentHold without redispatching"
	);
	assert!(pass.wake, "parking p1 frees its slot and wakes siblings");
	pass.visited.append(&mut pass.selected);

	// Verify durable unknown-outcome hold state and discoverability.
	let mut inspect = Access::begin(&restarted.store, &identity).await.unwrap();
	let discovered = unknown_judge_dispatches(&mut inspect, card, expired_now)
		.await
		.unwrap();
	let after_hold = super::super::super::super::journal::read(&mut **inspect.tx, card)
		.await
		.unwrap()
		.unwrap();
	let p1_exec = &after_hold.runtime.queues["pages"].executions["p1"];
	let p1_item = &after_hold.runtime.queues["pages"].state.items["p1"];
	assert_eq!(p1_exec.phase, ItemPhase::JudgmentHold);
	assert!(p1_item.judgment_hold);
	assert_eq!(
		p1_item.status,
		aidash_domain::topology::work_queue::QueueItemStatus::Pending
	);
	assert_eq!(p1_exec.judge_generation, candidate.exec.judge_generation);
	assert!(p1_exec.judge_until.is_some());
	assert!(
		p1_exec
			.history
			.iter()
			.any(|ev| ev.operation == "judgment_hold"),
		"progress history must record the unknown-outcome JudgmentHold"
	);
	assert_eq!(discovered.len(), 1);
	assert_eq!(discovered[0].queue_name, "pages");
	assert_eq!(discovered[0].item_id, "p1");
	assert_eq!(discovered[0].generation, candidate.exec.judge_generation);
	assert_eq!(
		discovered[0].attempt_id,
		judge_attempt_identity(&candidate, 0).1
	);
	assert!(discovered[0].held);
	inspect.finish(Ok(())).await.unwrap();

	// Sibling p2 advances and settles cleanly while p1 stays held with no duplicate call/debit.
	let sibling = advance_under_lock_at(
		&restarted,
		&scope,
		card,
		creator,
		true,
		&mut pass,
		expired_now,
	)
	.await
	.unwrap()
	.expect("sibling p2 must still advance");
	assert_eq!(sibling.item_task_id, second_task);
	let sibling_outcome = judge_item(&restarted, &scope, &sibling, false).await;
	assert!(matches!(sibling_outcome, Ok((Decision::Verdict(_), _))));
	settle_candidate(&restarted, &scope, &sibling, sibling_outcome, false)
		.await
		.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	// Stale generation resolution is rejected.
	let mut stale_access = Access::begin(&restarted.store, &identity).await.unwrap();
	let stale_err = resolve_unknown_judge_dispatch(
		&mut stale_access,
		card,
		"pages",
		"p1",
		candidate.exec.judge_generation + 99,
		UnknownJudgeResolution::Reconcile {
			fingerprint: snapshot.fingerprint.clone(),
			outcome: RecordedOutcome::Verdict(Judgment {
				verdict: Verdict::Met,
				reason: "Reconciled from provider record.".into(),
			}),
		},
	)
	.await
	.unwrap_err();
	assert!(matches!(stale_err, Error::Conflict(_)), "{stale_err:?}");
	stale_access.finish(Ok(())).await.unwrap();

	// Authorized reconciliation records the durable outcome for generation 1;
	// settlement then replays that receipt once with zero duplicate provider
	// calls or debits.
	let mut resolve_access = Access::begin(&restarted.store, &identity).await.unwrap();
	resolve_unknown_judge_dispatch(
		&mut resolve_access,
		card,
		"pages",
		"p1",
		candidate.exec.judge_generation,
		UnknownJudgeResolution::Reconcile {
			fingerprint: snapshot.fingerprint.clone(),
			outcome: RecordedOutcome::Verdict(Judgment {
				verdict: Verdict::Met,
				reason: "Reconciled from provider record.".into(),
			}),
		},
	)
	.await
	.unwrap();
	resolve_access.finish(Ok(())).await.unwrap();

	// Re-running recovery discovers the reconciled receipt on generation 1 and settles once.
	let mut settle_pass = SettlementPass::default();
	settle_pass.judged.insert(second_task);
	let replay = advance_under_lock_at(
		&restarted,
		&scope,
		card,
		creator,
		false,
		&mut settle_pass,
		expired_now,
	)
	.await
	.unwrap()
	.expect("reconciled generation 1 must be selected for replay");
	assert_eq!(replay.item_task_id, candidate.item_task_id);
	assert_eq!(
		replay.exec.judge_generation,
		candidate.exec.judge_generation
	);
	assert!(replay.receipt.is_some());

	let outcome = judge_item(&restarted, &scope, &replay, false).await;
	assert!(matches!(outcome, Ok((Decision::Verdict(_), _))));
	settle_candidate(&restarted, &scope, &replay, outcome, false)
		.await
		.unwrap();
	assert_eq!(
		stub.0.load(Ordering::SeqCst),
		1,
		"reconciliation must never invoke the provider a second time"
	);

	let mut final_tx = restarted.store.pool.begin(&scope).await.unwrap();
	let spend: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("spent_nanocredits"))
			.from(Alias::new("budget_spend"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *final_tx)
	.await
	.unwrap();
	assert_eq!(
		spend.iter().sum::<i64>(),
		0,
		"no duplicate debit occurred during recovery"
	);
	let final_state = super::super::super::super::journal::read(&mut *final_tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		final_state.runtime.queues["pages"].state.items["p1"]
			.status
			.is_terminal()
	);
	final_tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn authorized_fresh_attempt_releases_unknown_judge_hold_without_clearing_fence(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		second_task,
		mut access,
		mut saved,
		..
	} = two_items_ready_for_judgment(&database).await;
	let identity = access.identity.clone();
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let restarted = judge_test_federation(fed.store.clone());
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	let mut pass = SettlementPass::default();
	assert!(
		advance_under_lock_at(
			&restarted,
			&scope,
			card,
			creator,
			true,
			&mut pass,
			expired_now,
		)
		.await
		.unwrap()
		.is_none()
	);

	// Explicit authorized resolution allows a fresh generation while keeping
	// generation 1's Dispatch::Started fence intact as audit history.
	let mut resolve_access = Access::begin(&restarted.store, &identity).await.unwrap();
	resolve_unknown_judge_dispatch(
		&mut resolve_access,
		card,
		"pages",
		"p1",
		candidate.exec.judge_generation,
		UnknownJudgeResolution::AuthorizeFreshAttempt {
			reason: "Operator confirmed provider did not record a result.".into(),
		},
	)
	.await
	.unwrap();
	resolve_access.finish(Ok(())).await.unwrap();

	let mut next_pass = SettlementPass::default();
	next_pass.judged.insert(second_task);
	let fresh = advance_under_lock_at(
		&restarted,
		&scope,
		card,
		creator,
		true,
		&mut next_pass,
		expired_now,
	)
	.await
	.unwrap()
	.expect("explicitly authorized fresh attempt must reserve next generation");
	assert_eq!(fresh.item_task_id, candidate.item_task_id);
	assert_eq!(
		fresh.exec.judge_generation,
		candidate.exec.judge_generation + 1
	);

	let mut check = restarted.store.pool.begin(&scope).await.unwrap();
	assert!(matches!(
		candidate.dispatch(&mut *check).await.unwrap(),
		Some(Dispatch::Started)
	));
	assert!(fresh.dispatch(&mut *check).await.unwrap().is_none());
	check.rollback().await.unwrap();
}
