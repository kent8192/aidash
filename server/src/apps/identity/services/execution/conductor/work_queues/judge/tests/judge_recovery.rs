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
		second_task,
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
	let pending_rows: Vec<(bool, Option<String>, bool, bool)> = native::query_as(
		&Query::select()
			.columns([Alias::new("is_paid"), Alias::new("receipt_key")])
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["is_paid", "receipt_key", "applied", "failed"])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(pending_rows.len(), 1);
	assert!(pending_rows[0].0, "handoff must be marked paid");
	assert_eq!(
		pending_rows[0].1.as_deref(),
		Some(candidate.receipt_key().as_str())
	);
	assert!(!pending_rows[0].2 && !pending_rows[0].3);
	// Pending handoff blocks re-reservation even after natural lease expiry.
	let reopened = next_judge_candidate_at(
		&mut tx,
		&mut state,
		creator,
		card,
		&BTreeSet::from([second_task]),
		Utc::now() + chrono::Duration::minutes(6),
	)
	.await
	.unwrap();
	assert!(reopened.is_none());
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

	crate::apps::execution::repositories::settle::drain_all(&restarted, &scope, card).await;
	let mut after_tx = restarted.store.pool.begin(&scope).await.unwrap();
	let after_state = super::super::super::super::journal::read(&mut *after_tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		after_state.runtime.queues["pages"].executions["p1"]
			.judge_until
			.is_none()
	);
	let applied: bool = native::query_scalar(
		&Query::select()
			.expr(Expr::col("applied_at").is_not_null())
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(candidate.item_task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *after_tx)
	.await
	.unwrap();
	assert!(applied, "paid handoff row must be retained with applied_at");
	after_tx.rollback().await.unwrap();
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
	tx.commit().await.unwrap();
	let mut tx = restarted.store.pool.begin(&scope).await.unwrap();
	assert!(candidate.fence(&mut *tx, Dispatch::Started).await.is_err());
	tx.rollback().await.unwrap();

	// The lost outcome is kept as a failed paid request, and the Card Writer
	// asks the Conductor to intervene exactly once.
	for _ in 0..2 {
		crate::apps::execution::repositories::settle::drain_all(&restarted, &scope, card).await;
	}
	let request = only_request(&restarted.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(request.is_paid && request.failed && request.routed && !request.applied);
	let notices = restarted.store.run_inputs(&scope, creator).await.unwrap();
	assert_eq!(
		notices
			.iter()
			.filter(|entry| entry.content.contains("Intervention required")
				&& entry.content.contains(&candidate.receipt_key()))
			.count(),
		1
	);
}

struct RequestRow {
	is_paid: bool,
	applied: bool,
	failed: bool,
	routed: bool,
}

async fn only_request(
	store: &crate::store::Store,
	scope: &TenancyScope,
	item_task: Uuid,
) -> Option<RequestRow> {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let rows: Vec<(bool, bool, bool, bool)> = native::query_as(
		&Query::select()
			.column(Alias::new("is_paid"))
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.expr_as(
				Expr::col("intervention_routed_at").is_not_null(),
				Alias::new("routed"),
			)
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(item_task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["is_paid", "applied", "failed", "routed"])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	assert!(rows.len() <= 1);
	rows.into_iter()
		.next()
		.map(|(is_paid, applied, failed, routed)| RequestRow {
			is_paid,
			applied,
			failed,
			routed,
		})
}

async fn first_execution(
	store: &crate::store::Store,
	scope: &TenancyScope,
	card: Uuid,
) -> ItemExecution {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	tx.rollback().await.unwrap();
	state.runtime.queues["pages"].executions["p1"].clone()
}

#[rstest::rstest]
#[tokio::test]
async fn an_undispatched_hold_ends_its_reservation_through_the_card_writer(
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
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let hold = Decision::Hold(CONTEXT_OVERFLOW_HOLD);
	assert!(
		hand_off_undispatched(&fed, &scope, &candidate, &hold, None)
			.await
			.unwrap()
	);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	assert!(matches!(
		candidate.dispatch(&mut *tx).await.unwrap(),
		Some(Dispatch::Revoked)
	));
	// A request set aside for a slot is passed over for the ones behind it.
	let queued = discover_oldest_judge_request(&mut *tx, card, &BTreeSet::new())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(queued.item_task_id, candidate.item_task_id);
	assert!(
		discover_oldest_judge_request(&mut *tx, card, &BTreeSet::from([queued.id]))
			.await
			.unwrap()
			.is_none()
	);
	tx.rollback().await.unwrap();

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let exec = first_execution(&fed.store, &scope, card).await;
	assert_eq!(exec.phase, ItemPhase::JudgmentHold);
	assert!(exec.judge_until.is_none());
	assert!(
		only_request(&fed.store, &scope, candidate.item_task_id)
			.await
			.is_none()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_stale_paid_judgment_frees_its_item_for_a_new_generation(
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
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	let snapshot = evidence::Snapshot {
		data: json!({}),
		history: json!({}),
		fingerprint: "before".into(),
		failures: Vec::new(),
	};
	let met = RecordedOutcome::Verdict(Judgment {
		verdict: Verdict::Met,
		reason: "Verified.".into(),
	});
	record_outcome_in_tx(&mut **access.tx, &candidate, &snapshot, &met)
		.await
		.unwrap();
	// The item records more progress while its paid judgment waits.
	let queue = saved.runtime.queues.get_mut("pages").unwrap();
	queue.update_progress("p1", |prog| {
		super::super::super::push_progress_event(
			prog,
			"note",
			None,
			None,
			None,
			None,
			None,
			Some("More work.".into()),
		);
	});
	persist_state_in_tx(&mut **access.tx, card, &mut saved)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let exec = first_execution(&fed.store, &scope, card).await;
	assert_eq!(exec.phase, ItemPhase::ReadyToJudge);
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_generation, candidate.exec.judge_generation + 1);
	let used = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(used.is_paid && used.applied && !used.failed);

	// The spent generation refuses a different judgment instead of losing it,
	// and the item's next local judgment does not collide with it.
	let local = JudgeRequestPayload::for_decision(&Decision::Hold(READ_HOLD), None);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let refused = enqueue_judge_request_in_tx(
		&mut *tx,
		&candidate,
		&local,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await;
	assert!(matches!(refused, Err(Error::Conflict(_))));
	let mut next = candidate.clone();
	next.exec = exec;
	let row = enqueue_judge_request_in_tx(
		&mut *tx,
		&next,
		&local,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	assert!(row.new);
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn an_ending_conductor_leaves_the_intervention_undelivered(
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
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	retain_unknown_outcome(&mut **access.tx, &candidate)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	let settle_wait = |waiting: bool| {
		let causes = if waiting {
			r#"jsonb_set(causes, '{current_wait}', '{"kind":"settle","detail":"Ending"}'::jsonb)"#
		} else {
			"causes - 'current_wait'"
		};
		Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(Alias::new("causes"), Expr::cust(causes))
			.and_where(Expr::col("id").eq(Expr::value(creator)))
			.to_string(PostgresQueryBuilder)
	};
	for ending in [true, false] {
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		native::query(&settle_wait(ending))
			.execute(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
		let request = only_request(&fed.store, &scope, candidate.item_task_id)
			.await
			.unwrap();
		assert!(request.failed);
		assert_eq!(request.routed, !ending);
	}
}

async fn seed_creator_stint(access: &mut Access, creator: Uuid) {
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
}

async fn cancel_task_for_test(store: &crate::store::Store, scope: &TenancyScope, task_id: Uuid) {
	let mut tx = store.pool.begin(scope).await.unwrap();
	lock_order::execute_update_for_mode(
		&mut *tx,
		LockResource::Tasks,
		vec![LockKey::Uuid(task_id)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("status"), TaskStatus::Cancelled.as_str())
				.and_where(Expr::col("id").eq(Expr::value(task_id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn normal_entry_point_retries_55p03_handoff_once_and_settles_via_card_writer(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let goal = "Verify the generated report.";
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		second_task,
		mut access,
		..
	} = judge_pair(&database, Some(goal)).await;
	seed_creator_stint(&mut access, creator).await;
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	// Inject transient 55P03 on the first `card_judge_requests` insert right
	// after the Stub Provider responds, proving the entire receipt + spend +
	// handoff transaction rolls back and retries cleanly.
	sqlx::raw_sql(
		r#"
		CREATE SEQUENCE judge_handoff_attempt;
		CREATE FUNCTION refuse_first_judge_handoff() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
		BEGIN
			IF nextval('judge_handoff_attempt') = 1 THEN
				RAISE EXCEPTION 'judge handoff busy' USING ERRCODE='55P03';
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER refuse_first_judge_handoff
			BEFORE INSERT ON card_judge_requests
			FOR EACH ROW EXECUTE FUNCTION refuse_first_judge_handoff();
		"#,
	)
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();

	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	tokio::time::timeout(
		Duration::from_secs(10),
		drive_settlement_with_provider(&fed, &scope, card, false, None, &|_| Ok(stub.clone())),
	)
	.await
	.unwrap()
	.unwrap();

	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let trigger_attempts: i64 =
		native::query_scalar("SELECT last_value FROM judge_handoff_attempt")
			.scalar_one(&mut *tx)
			.await
			.unwrap();
	assert_eq!(trigger_attempts, 2);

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

	let rows: Vec<(bool, Option<String>, bool, bool)> = native::query_as(
		&Query::select()
			.columns([Alias::new("is_paid"), Alias::new("receipt_key")])
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(first)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["is_paid", "receipt_key", "applied", "failed"])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(rows.len(), 1);
	assert!(rows[0].0 && rows[0].1.is_some() && rows[0].2 && !rows[0].3);

	let mut state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		state.runtime.queues["pages"].executions["p1"]
			.judge_until
			.is_none()
	);
	assert!(
		next_judge_candidate_at(
			&mut tx,
			&mut state,
			creator,
			card,
			&BTreeSet::new(),
			Utc::now() + chrono::Duration::minutes(6),
		)
		.await
		.unwrap()
		.is_none()
	);
	tx.rollback().await.unwrap();

	// Simulated restart and follow-up sweep must never invoke the provider or
	// charge spend a second time.
	let restarted = judge_test_federation(fed.store.clone());
	drive_settlement_with_provider(&restarted, &scope, card, false, None, &|_| Ok(stub.clone()))
		.await
		.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
	let item_task = restarted.store.task(&scope, first).await.unwrap();
	assert_eq!(item_task.status, TaskStatus::Completed);
}

#[rstest::rstest]
#[tokio::test]
async fn genuinely_undispatched_refusal_releases_promptly_with_pre_dispatch_proof(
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
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	// While CardHead stays busy past the short retry budget, revocation proof is
	// persisted and release is deferred without releasing a newer generation.
	let mut holder = fed.store.pool.begin(&scope).await.unwrap();
	assert!(CardHead::lock_ordered(&mut *holder, card).await.unwrap());
	release_unpaid_judge_lease(&fed, &scope, &candidate, true, true).await;
	holder.rollback().await.unwrap();

	// Once the Card unlocks, the next reconciliation releases the revoked lease.
	release_unpaid_judge_lease(&fed, &scope, &candidate, true, true).await;
	let mut check = fed.store.pool.begin(&scope).await.unwrap();
	let after = super::super::super::super::journal::read(&mut *check, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		after.runtime.queues["pages"].executions["p1"]
			.judge_until
			.is_none()
	);
	assert!(matches!(
		candidate.dispatch(&mut *check).await.unwrap(),
		Some(Dispatch::Revoked)
	));
	check.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn local_no_lease_fast_path_for_goal_none(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		second_task,
		access,
		..
	} = judge_pair(&database, None).await;
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	drive_settlement_with_provider(&fed, &scope, card, false, None, &|_| Ok(stub.clone()))
		.await
		.unwrap();

	assert_eq!(stub.0.load(Ordering::SeqCst), 0);
	let mut check = fed.store.pool.begin(&scope).await.unwrap();
	let state = super::super::super::super::journal::read(&mut *check, card)
		.await
		.unwrap()
		.unwrap();
	let exec = &state.runtime.queues["pages"].executions["p1"];
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_generation, 0);
	let remaining: i64 = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(first)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *check)
	.await
	.unwrap();
	assert_eq!(remaining, 0);
	check.rollback().await.unwrap();
	let item_task = fed.store.task(&scope, first).await.unwrap();
	assert_eq!(item_task.status, TaskStatus::Completed);
}

#[rstest::rstest]
#[tokio::test]
async fn local_no_lease_fast_path_for_snapshot_refusal(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		second_task,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Produce missing.txt")).await;
	let queue = saved.runtime.queues.get_mut("pages").unwrap();
	queue.update_progress("p1", |prog| {
		prog.evidence_requirements
			.push(aidash_domain::topology::EvidenceRequirement::File {
				path: "missing.txt".into(),
				participant: None,
			});
	});
	persist_state_in_tx(&mut **access.tx, card, &mut saved)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	drive_settlement_with_provider(&fed, &scope, card, false, None, &|_| Ok(stub.clone()))
		.await
		.unwrap();

	assert_eq!(stub.0.load(Ordering::SeqCst), 0);
	let mut check = fed.store.pool.begin(&scope).await.unwrap();
	let state = super::super::super::super::journal::read(&mut *check, card)
		.await
		.unwrap()
		.unwrap();
	let exec = &state.runtime.queues["pages"].executions["p1"];
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_generation, 0);
	assert_eq!(exec.judge_not_yet_attempts, 1);
	let remaining: i64 = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(first)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *check)
	.await
	.unwrap();
	assert_eq!(remaining, 0);
	check.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn paid_failed_at_after_give_up_is_retained_and_routed_to_intervention(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		second_task,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let request_id = Uuid::new_v4();
	let receipt_key = candidate.receipt_key();
	let receipt_identity = candidate.receipt_identity();
	let logical_id = candidate.logical_judgment_id(true, "verdict");
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	lock_order::execute_checked_insert_for(
		&mut *tx,
		LockResource::CardJudgeRequests,
		LockKey::Uuid(request_id),
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"card_id",
						"creator_run_id",
						"queue_name",
						"item_id",
						"item_task_id",
						"item_attempt_id",
						"judge_generation",
						"logical_judgment_id",
						"is_paid",
						"receipt_key",
						"receipt_identity",
						"retry_intent",
						"snapshot_revision",
						"snapshot_phase",
						"judge_round",
						"goal",
						"candidate_snapshot",
						"payload",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(request_id),
					Expr::value("acme"),
					Expr::value(card),
					Expr::value(creator),
					Expr::value("pages"),
					Expr::value("p1"),
					Expr::value(first),
					Expr::value(1_i32),
					Expr::value(candidate.exec.judge_generation as i64),
					Expr::value(logical_id),
					Expr::value(true),
					Expr::value(receipt_key.clone()),
					Expr::value(receipt_identity),
					Expr::value("crash_or_contention_recovery"),
					Expr::value(candidate.exec.revision),
					Expr::value(candidate.exec.phase.as_str()),
					Expr::value(0_i32),
					Expr::value(candidate.goal.clone()),
					Expr::value(serde_json::to_value(&candidate).unwrap()),
					// Deterministic non-transient decode failure hitting GIVE_UP_AFTER = 3.
					Expr::value(json!({"outcome": {"kind": "corrupt_payload"}})),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;

	let mut check = fed.store.pool.begin(&scope).await.unwrap();
	let row: (i32, bool, bool, bool) = native::query_as(
		&Query::select()
			.column(Alias::new("failures"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(
				Expr::col("intervention_routed_at").is_not_null(),
				Alias::new("routed"),
			)
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("id").eq(Expr::value(request_id)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["failures", "failed", "applied", "routed"])
	.fetch_one(&mut *check)
	.await
	.unwrap();
	assert_eq!(row.0, 3);
	assert!(row.1, "failed_at must be set after GIVE_UP_AFTER");
	assert!(!row.2, "failed paid row must not be marked applied");
	assert!(
		row.3,
		"failed paid row must be retained and routed to explicit intervention"
	);

	let mut state = super::super::super::super::journal::read(&mut *check, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		next_judge_candidate_at(
			&mut check,
			&mut state,
			creator,
			card,
			&BTreeSet::from([second_task]),
			Utc::now() + chrono::Duration::minutes(6),
		)
		.await
		.unwrap()
		.is_none(),
		"failed paid row must continue blocking automatic re-reservation"
	);
	check.rollback().await.unwrap();

	let ledger = fed.store.run_inputs(&scope, creator).await.unwrap();
	assert!(ledger.iter().any(|entry| {
		entry.content.contains("Intervention required") && entry.content.contains(&receipt_key)
	}));
}

/// The Card Writer gave up on a local judgment. Deciding it again restarts its
/// row, which would otherwise count as handed over and never be applied.
#[rstest::rstest]
#[tokio::test]
async fn a_failed_local_judgment_is_handed_over_again(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	let hold = Decision::Hold(CONTEXT_OVERFLOW_HOLD);
	let failed = enqueue_judge_request_in_tx(
		&mut **access.tx,
		&candidate,
		&JudgeRequestPayload::for_decision(&hold, None),
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	lock_order::execute_update_for_mode(
		&mut **access.tx,
		LockResource::CardJudgeRequests,
		vec![LockKey::Uuid(failed.id)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value(Alias::new("failures"), 3_i32)
				.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(failed.id)));
		},
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	assert!(
		hand_off_undispatched(&fed, &scope, &candidate, &hold, None)
			.await
			.unwrap()
	);
	let waiting = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(!waiting.failed && !waiting.applied);
	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let exec = first_execution(&fed.store, &scope, card).await;
	assert_eq!(exec.phase, ItemPhase::JudgmentHold);
	assert!(exec.judge_until.is_none());
}

/// A Card Writer took a local judgment, stalled, and comes back after the row
/// was given up and handed over again. Its old judgment settles nothing.
#[rstest::rstest]
#[tokio::test]
async fn a_late_card_writer_cannot_settle_the_next_delivery(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	let hold = JudgeRequestPayload::for_decision(&Decision::Hold(READ_HOLD), None);
	let first = enqueue_judge_request_in_tx(
		&mut **access.tx,
		&candidate,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	let old = discover_oldest_judge_request(&mut **access.tx, card, &BTreeSet::new())
		.await
		.unwrap()
		.unwrap();
	lock_order::execute_update_for_mode(
		&mut **access.tx,
		LockResource::CardJudgeRequests,
		vec![LockKey::Uuid(old.id)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(old.id)));
		},
	)
	.await
	.unwrap();
	// The same decision again: only the delivery tells the two apart.
	let again = enqueue_judge_request_in_tx(
		&mut **access.tx,
		&candidate,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	assert_eq!((again.id, again.new), (first.id, true));
	access.finish(Ok(())).await.unwrap();

	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	assert!(matches!(
		lock_and_verify_judge_request(&mut *tx, card, &old).await,
		Err(Error::RunLockContended)
	));
	assert!(matches!(
		complete_judge_request_in_tx(&mut *tx, &old).await,
		Err(Error::RunLockContended)
	));
	tx.rollback().await.unwrap();
	for _ in 0..3 {
		let gave_up = crate::apps::execution::repositories::settle::judge_failed(
			&fed.store,
			&scope,
			old.id,
			old.delivery,
			&Error::Forbidden,
			false,
		)
		.await
		.unwrap();
		assert!(!gave_up, "the failure of the old delivery is not counted");
	}
	let waiting = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(!waiting.failed && !waiting.applied);

	insert_active_subnode(&fed.store, &scope, card, creator).await;
	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	assert_eq!(
		first_execution(&fed.store, &scope, card).await.phase,
		ItemPhase::JudgmentHold
	);
	assert!(
		only_request(&fed.store, &scope, candidate.item_task_id)
			.await
			.is_none()
	);
}

/// The oldest judgment meets a temporary failure for as long as a later one
/// waits. The later one is applied, and the oldest is tried again after it.
#[rstest::rstest]
#[tokio::test]
async fn a_judgment_that_keeps_failing_lets_the_next_one_pass(#[future] database: DatabaseFixture) {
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
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	let hold = JudgeRequestPayload::for_decision(&Decision::Hold(READ_HOLD), None);
	enqueue_judge_request_in_tx(
		&mut **access.tx,
		&candidate,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	// Its own transaction, so that it arrived later. The second item is not
	// reserved, so applying this stale judgment only removes it.
	let mut behind = candidate.clone();
	behind.item_id = "p2".into();
	behind.item_task_id = second_task;
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	enqueue_judge_request_in_tx(
		&mut *tx,
		&behind,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::raw_sql(&format!(
		r#"
		CREATE FUNCTION refuse_while_another_waits() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF OLD.item_task_id = '{}'
				AND EXISTS (SELECT 1 FROM card_judge_requests WHERE id <> OLD.id) THEN
				RAISE EXCEPTION 'judgment busy' USING ERRCODE='55P03';
			END IF;
			RETURN OLD;
		END $$;
		CREATE TRIGGER refuse_while_another_waits
			BEFORE DELETE ON card_judge_requests
			FOR EACH ROW EXECUTE FUNCTION refuse_while_another_waits();
		"#,
		candidate.item_task_id
	))
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	for task in [second_task, candidate.item_task_id] {
		assert!(only_request(&fed.store, &scope, task).await.is_none());
	}
	assert_eq!(
		first_execution(&fed.store, &scope, card).await.phase,
		ItemPhase::JudgmentHold
	);
}

/// A held item is judged again while the queue is full. If its outcome is lost,
/// the Conductor still has to hear of it.
#[rstest::rstest]
#[tokio::test]
async fn a_full_queue_does_not_hide_a_lost_outcome(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		second_task,
		mut access,
		mut saved,
	} = two_items_ready_for_judgment(&database).await;
	saved
		.change_in(
			&fed.store,
			&mut **access.tx,
			JournalChange::JudgmentHold {
				queue: "pages".into(),
				item: "p1".into(),
				task: first,
				held: true,
			},
			"park-p1".into(),
		)
		.await
		.unwrap();
	sync_queue(&mut saved, "pages").unwrap();
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	assert_eq!(candidate.item_task_id, first);
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	saved
		.change(
			&mut **access.tx,
			JournalChange::LimitChanged {
				queue: "pages".into(),
				limit: Some(1),
			},
			"cap-one".into(),
		)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();

	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let mut state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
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
	assert!(next.is_none(), "the queue has no slot for another judgment");
	tx.commit().await.unwrap();
	let lost = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(lost.is_paid && lost.failed && !lost.routed);
}

/// A provider that cannot be built was never called, and its recorded model
/// call ends with the judgment instead of expiring as a lost one.
#[rstest::rstest]
#[tokio::test]
async fn an_unsent_judgment_ends_its_model_call(#[future] database: DatabaseFixture) {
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
	seed_creator_stint(&mut access, creator).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	let snapshot = evidence::collect(&fed, &scope, &candidate, false)
		.await
		.unwrap();
	let refused = run_item_goal_judge(&fed, &scope, &candidate, goal, &snapshot, false, &|_| {
		Err(Error::Invalid("no such provider".into()))
	})
	.await;
	assert!(refused.is_err());

	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let outcomes: Vec<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("outcome"))
			.from(Alias::new("inference_usage"))
			.and_where(
				Expr::col("attempt_id").eq(Expr::value(judge_attempt_identity(&candidate, 0).1)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(outcomes, ["rejected"]);
	let request = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(request.is_paid && !request.failed && !request.applied);
}

/// More notices than one turn may try wait for an ending Conductor. The one
/// behind them, whose item ended, is still reached.
#[rstest::rstest]
#[tokio::test]
async fn waiting_interventions_do_not_hide_the_ones_behind_them(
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
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(&fed.store, &scope, card, creator).await;
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	let mut ending = fed.store.pool.begin(&scope).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(
				Alias::new("causes"),
				Expr::cust(
					r#"jsonb_set(causes, '{current_wait}', '{"kind":"settle","detail":"Ending"}'::jsonb)"#,
				),
			)
			.and_where(Expr::col("id").eq(Expr::value(creator)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *ending)
	.await
	.unwrap();
	ending.commit().await.unwrap();
	// One transaction each, so that they failed in this order.
	for turn in 0..20 {
		let mut lost = candidate.clone();
		lost.exec.judge_generation += turn;
		if turn == 19 {
			lost.item_task_id = second_task;
		}
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		retain_unknown_outcome(&mut *tx, &lost).await.unwrap();
		tx.commit().await.unwrap();
	}

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let behind = only_request(&fed.store, &scope, second_task).await.unwrap();
	assert!(
		!behind.routed,
		"one turn tries a bounded number of requests"
	);
	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let behind = only_request(&fed.store, &scope, second_task).await.unwrap();
	assert!(behind.routed);
}

/// A judgment for a Card that closed is discarded, and its row says so.
#[rstest::rstest]
#[case::paid(true)]
#[case::local(false)]
#[tokio::test]
async fn a_closed_card_discards_its_waiting_judgment(
	#[future] database: DatabaseFixture,
	#[case] paid: bool,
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
	} = judge_pair(&database, Some("Verify output.")).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	enqueue_judge_request_in_tx(
		&mut **access.tx,
		&candidate,
		&JudgeRequestPayload::for_decision(&Decision::Hold(READ_HOLD), None),
		paid,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	lock_order::execute_update_for_mode(
		&mut *tx,
		LockResource::Threads,
		vec![LockKey::Uuid(card)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("closed_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(card)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	crate::apps::execution::repositories::settle::drain_all(&fed, &scope, card).await;
	let request = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(request.failed && request.routed && !request.applied);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let reason: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("last_error"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(candidate.item_task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(reason.as_deref(), Some(CARD_CLOSED));
	assert_eq!(
		first_execution(&fed.store, &scope, card).await.phase,
		ItemPhase::ReadyToJudge
	);
	assert!(
		!fed.store
			.run_inputs(&scope, creator)
			.await
			.unwrap()
			.iter()
			.any(|entry| entry.content.contains("Intervention required"))
	);
}
