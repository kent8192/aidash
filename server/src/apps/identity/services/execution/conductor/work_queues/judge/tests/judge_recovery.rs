use super::*;
use crate::apps::execution::models::CardHead;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use std::{
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

/// Ends the session it runs in. The function around it must run as its caller:
/// under `SECURITY DEFINER` it is the owner, who may not end a session of the
/// server role.
const END_SESSION: &str = "PERFORM pg_terminate_backend(pg_backend_pid());";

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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let mut head = begin_apart(&fed.store, &scope).await;
	assert!(CardHead::lock_ordered(&mut *head, card).await.unwrap());
	let mut thread = begin_apart(&fed.store, &scope).await;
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
	let error = crate::database::sweep::bounded(rooted(async |outside| {
		settle_candidate(
			outside,
			&fed,
			&scope,
			&candidate,
			Ok((Decision::Changed, None)),
			true,
		)
		.await
	}))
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
	let next = rooted(async |outside| {
		advance_under_lock(
			outside,
			&fed,
			&scope,
			card,
			creator,
			true,
			&mut SettlementPass::default(),
		)
		.await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(next.item_task_id, candidate.item_task_id);
	assert_eq!(
		next.exec.judge_generation,
		candidate.exec.judge_generation + 1
	);
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &fed, &scope, &candidate, true, true).await
	})
	.await;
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
		_: &mut aidash_application::OutsideTx,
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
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
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let decision = tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			run_item_goal_judge(outside, &fed, &scope, &candidate, &snapshot, false, &|_| {
				Ok(stub.clone())
			})
			.await
		}),
	)
	.await
	.unwrap()
	.unwrap();
	assert!(matches!(decision, Decision::Verdict(_)), "{decision:?}");
	let restarted = Federation::fixture(fed.store.clone());
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &restarted, &scope, &candidate, true, true).await
	})
	.await;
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
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &restarted, &scope, card)
			.await
	})
	.await
	.unwrap();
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
	let restarted = Federation::fixture(fed.store.clone());
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &restarted, &scope, &candidate, true, true).await
	})
	.await;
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
	// The item is held, and the Conductor hears of it exactly once.
	test_root(async |outside| {
		insert_active_subnode(outside, &restarted.store, &scope, card, creator).await
	})
	.await;
	for _ in 0..2 {
		let mut pass = SettlementPass::default();
		pass.judged.insert(second_task);
		let next = rooted(async |outside| {
			advance_under_lock_at(
				outside,
				&restarted,
				&scope,
				card,
				creator,
				true,
				&mut pass,
				Utc::now() + chrono::Duration::minutes(6),
			)
			.await
		})
		.await
		.unwrap();
		assert!(next.is_none());
	}
	let held = first_execution(&restarted.store, &scope, card).await;
	assert_eq!(held.phase, ItemPhase::JudgmentHold);
	assert_eq!(held.judge_generation, candidate.exec.judge_generation);
	assert!(
		only_request(&restarted.store, &scope, candidate.item_task_id)
			.await
			.is_none()
	);
	assert_eq!(
		lost_outcome_notices(&restarted.store, &scope, creator, &candidate).await,
		1
	);
}

/// A paid judgment that the Card Writer could not settle and gave up on.
async fn give_up_paid_request(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	candidate: &JudgeCandidate,
) {
	let payload = JudgeRequestPayload {
		outcome: JudgeRequestOutcome::Failure {
			error: "provider busy".into(),
		},
		evidence: None,
		model: None,
		same_family_judge: false,
		hold_cause: None,
	};
	let id = enqueue_judge_request_in_tx(
		tx,
		candidate,
		&payload,
		true,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	lock_order::execute_update_for_mode(
		tx,
		LockResource::CardJudgeRequests,
		vec![LockKey::Uuid(id)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
				.value(Alias::new("last_error"), "provider busy")
				.and_where(Expr::col("id").eq(Expr::value(id)));
		},
	)
	.await
	.unwrap();
}

/// Hand the decision on `candidate` over and let the Card Writer apply it, as
/// the driver does with a replayed receipt or a local decision.
async fn settle_through_card_writer(
	fed: &Federation,
	scope: &TenancyScope,
	candidate: &JudgeCandidate,
	outcome: Result<(Decision, Option<evidence::Snapshot>)>,
) {
	let (decision, snapshot) = outcome.unwrap();
	rooted(async |outside| {
		enqueue_judge_handoff(
			outside,
			fed,
			scope,
			candidate,
			&JudgeRequestPayload::for_decision(&decision, snapshot.as_ref()),
			candidate.receipt.is_some(),
			RetryIntent::CrashOrContentionRecovery,
		)
		.await?;
		crate::apps::execution::repositories::settle::drain_all(outside, fed, scope, candidate.root)
			.await
	})
	.await
	.unwrap();
}

/// What the Conductor heard of the lost outcome of `candidate`.
async fn lost_outcome_notices(
	store: &crate::store::Store,
	scope: &TenancyScope,
	conductor: Uuid,
	candidate: &JudgeCandidate,
) -> usize {
	let item = format!(r#""item_id":"{}""#, candidate.item_id);
	let generation = format!(r#""generation":{},"#, candidate.exec.judge_generation);
	let named = format!(r#""generation":{}}}"#, candidate.exec.judge_generation);
	test_root(async |outside| store.run_inputs(outside, scope, conductor).await)
		.await
		.unwrap()
		.iter()
		.filter(|entry| {
			entry
				.content
				.contains("Aidash notice [judgment_outcome_unknown]")
				&& entry.content.contains(&item)
				&& (entry.content.contains(&generation) || entry.content.contains(&named))
		})
		.count()
}

#[derive(Debug)]
struct RequestRow {
	is_paid: bool,
	applied: bool,
	failed: bool,
	routed: bool,
	#[allow(dead_code)]
	last_error: Option<String>,
	attempts: i32,
}

async fn only_request(
	store: &crate::store::Store,
	scope: &TenancyScope,
	item_task: Uuid,
) -> Option<RequestRow> {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let rows: Vec<(bool, bool, bool, bool, Option<String>, i32)> = native::query_as(
		&Query::select()
			.column(Alias::new("is_paid"))
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.expr_as(
				Expr::col("intervention_routed_at").is_not_null(),
				Alias::new("routed"),
			)
			.column(Alias::new("last_error"))
			.column(Alias::new("attempts"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(item_task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"is_paid",
		"applied",
		"failed",
		"routed",
		"last_error",
		"attempts",
	])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	assert!(rows.len() <= 1);
	rows.into_iter()
		.next()
		.map(
			|(is_paid, applied, failed, routed, last_error, attempts)| RequestRow {
				is_paid,
				applied,
				failed,
				routed,
				last_error,
				attempts,
			},
		)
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	let hold = Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD);
	assert!(
		rooted(async |outside| {
			hand_off_undispatched(outside, &fed, &scope, &candidate, &hold, None).await
		})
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

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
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
	};
	let met = RecordedOutcome::Verdict(Judgment {
		verdict: Verdict::Met,
		reason: "Verified.".into(),
		unmet_criterion: None,
		correction: None,
	});
	record_outcome_in_tx(&mut **access.tx, &candidate, &snapshot, &met, None, false)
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
	let exec = first_execution(&fed.store, &scope, card).await;
	assert_eq!(exec.phase, ItemPhase::ReadyToJudge);
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_generation, candidate.exec.judge_generation + 1);
	let used = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(used.is_paid && used.applied && !used.failed, "{used:?}");

	// The spent generation refuses a different judgment instead of losing it,
	// and the item's next local judgment does not collide with it.
	let local = JudgeRequestPayload::for_decision(
		&Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD),
		None,
	);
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
	enqueue_judge_request_in_tx(
		&mut *tx,
		&next,
		&local,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
}

/// Put a Run into its settle wait, where it takes no more input, or back.
async fn set_ending(store: &crate::store::Store, scope: &TenancyScope, run: Uuid, ending: bool) {
	let (state, causes) = if ending {
		(
			aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Settle {
				request_id: Uuid::new_v4(),
				resume: aidash_domain::ResumeState::Ready(Default::default()),
			})),
			r#"jsonb_set(causes, '{current_wait}', '{"kind":"settle","detail":"Ending"}'::jsonb)"#,
		)
	} else {
		(
			aidash_domain::RunState::default(),
			"causes - 'current_wait'",
		)
	};
	let pending = aidash_domain::run_state::encode(&state, &Default::default()).unwrap();
	let mut tx = store.pool.begin(scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), state.phase().as_str())
				.value(Alias::new("pending"), pending)
				.value_expr(Alias::new("causes"), Expr::cust(causes))
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// The hold does not wait for a Conductor that is ending, but the notice does.
#[rstest::rstest]
#[tokio::test]
async fn an_ending_conductor_hears_of_a_lost_outcome_later(#[future] database: DatabaseFixture) {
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
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	for (ending, heard) in [(true, 0), (false, 1), (false, 1)] {
		set_ending(&fed.store, &scope, creator, ending).await;
		let mut pass = SettlementPass::default();
		pass.judged.insert(second_task);
		rooted(async |outside| {
			advance_under_lock_at(
				outside,
				&fed,
				&scope,
				card,
				creator,
				true,
				&mut pass,
				Utc::now() + chrono::Duration::minutes(6),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(
			first_execution(&fed.store, &scope, card).await.phase,
			ItemPhase::JudgmentHold
		);
		assert_eq!(
			lost_outcome_notices(&fed.store, &scope, creator, &candidate).await,
			heard
		);
	}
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
	give_up_paid_request(&mut **access.tx, &candidate).await;
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	for ending in [true, false] {
		set_ending(&fed.store, &scope, creator, ending).await;
		rooted(async |outside| {
			crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card)
				.await
		})
		.await
		.unwrap();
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

async fn reservation_wave(database: &DatabaseFixture, items: usize) -> JudgePair {
	let mut pair = judge_wave(database, Some("Verify the page."), items).await;
	seed_creator_stint(&mut pair.access, pair.creator).await;
	pair
}

// Sequence increments survive a disconnect. An untouched sequence also reports
// last_value = 1, so require evidence that the fault injector actually ran.
async fn reservation_attempts(
	store: &crate::store::Store,
	scope: &TenancyScope,
	sequence: &str,
) -> i64 {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let attempts = native::query_scalar(
		&Query::select()
			.column(Alias::new("last_value"))
			.from(Alias::new(sequence))
			.and_where(Expr::col("is_called").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	attempts
}

#[rstest::rstest]
#[case::slow(false)]
#[case::unconfirmed(true)]
#[tokio::test]
async fn judge_reservation_survives_creator_load(
	#[future] database: DatabaseFixture,
	#[case] disconnect: bool,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		mut access,
		mut saved,
		first,
		..
	} = reservation_wave(&database, 146).await;
	let mut candidate = next_judge_candidate(
		access.tx.native_mut(),
		&mut saved,
		creator,
		card,
		&BTreeSet::new(),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(candidate.item_task_id, first);
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	// Fixture-only DDL. Interrupt or delay the first Run read before any Card lock.
	let owner = database.owner_connection.clone().into_postgres().unwrap();
	let interruption = if disconnect {
		END_SESSION
	} else {
		"PERFORM pg_sleep(0.25);"
	};
	sqlx::raw_sql(&format!(
		r#"
		CREATE SEQUENCE judge_creator_reads;
		CREATE FUNCTION slow_creator() RETURNS boolean LANGUAGE plpgsql AS $$
		BEGIN
			IF nextval('judge_creator_reads') = 1 THEN
				{interruption}
			END IF;
			RETURN true;
		END $$;
		CREATE POLICY slow_creator ON task_executions AS RESTRICTIVE FOR SELECT USING (slow_creator());
	"#,
	))
	.execute(&owner)
	.await
	.unwrap();
	let start = std::time::Instant::now();
	let (result, usable) = rooted(async |outside| {
		let result = crate::database::sweep::bounded(reserve_for_paid_judge(
			outside,
			&fed,
			&scope,
			&mut candidate,
			true,
		))
		.await;
		(result, outside.is_usable())
	})
	.await;
	if disconnect {
		assert!(!usable, "{result:?}");
		assert!(result.unwrap_err().is_database());
		assert_eq!(candidate.exec.judge_generation, 0);
		// A retry under the poisoned owner must stop before another Run read.
		assert_eq!(
			reservation_attempts(&fed.store, &scope, "judge_creator_reads").await,
			1
		);
		return;
	}
	assert!(result.unwrap());
	assert!(
		start.elapsed() >= Duration::from_millis(250),
		"expected a slow creator read"
	);
	assert!(reservation_attempts(&fed.store, &scope, "judge_creator_reads").await > 0);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	let queue = &state.runtime.queues["pages"];
	assert_eq!(queue.state.items.len(), 146);
	assert_eq!(queue.executions["p1"].judge_generation, 1);
	assert!(queue.executions["p1"].judge_until.is_some());
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn judge_reservation_survives_repeated_unconfirmed_rollbacks(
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
		access,
		..
	} = reservation_wave(&database, 2).await;
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	// Fixture-only trigger DDL. Disconnect just the reserving connection twice.
	sqlx::raw_sql(&format!(
		r#"
		CREATE SEQUENCE judge_reservations;
		CREATE FUNCTION disconnect_reservation() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF nextval('judge_reservations') <= 2 THEN
				{END_SESSION}
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER disconnect_reservation BEFORE INSERT ON subnode_journal_events
			FOR EACH ROW WHEN (NEW.dedup_key LIKE 'judge-lease:%:Reserve')
			EXECUTE FUNCTION disconnect_reservation();
	"#,
	))
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	for attempt in 1..=2 {
		let (result, usable) = rooted(async |outside| {
			let result =
				drive_settlement_with_provider(outside, &fed, &scope, card, true, None, &|_| {
					Ok(stub.clone())
				})
				.await;
			(result, outside.is_usable())
		})
		.await;
		assert!(!usable, "{result:?}");
		assert!(result.unwrap_err().is_database());
		assert_eq!(stub.0.load(Ordering::SeqCst), 0);
		assert_eq!(
			reservation_attempts(&fed.store, &scope, "judge_reservations").await,
			attempt
		);
		let exec = first_execution(&fed.store, &scope, card).await;
		assert_eq!(exec.judge_generation, 0);
		assert!(exec.judge_until.is_none());
	}
	let restarted = Federation::fixture(fed.store.clone());
	for _ in 0..2 {
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &restarted, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await
		})
		.await
		.unwrap();
		assert_eq!(stub.0.load(Ordering::SeqCst), 1);
		assert_eq!(
			test_root(async |outside| restarted.store.task(outside, &scope, first).await)
				.await
				.unwrap()
				.status,
			TaskStatus::Completed
		);
	}
}

/// The Journal mirror of a dispatch is optional and runs on a root of its own.
/// Neither a refused write nor the loss of its session keeps the judge from
/// calling the provider once.
#[rstest::rstest]
#[case::refused(false)]
#[case::session_lost(true)]
#[tokio::test]
async fn a_failed_dispatch_mirror_does_not_stop_the_judge(
	#[future] database: DatabaseFixture,
	#[case] disconnect: bool,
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
	} = judge_pair(&database, Some("Verify the page.")).await;
	seed_creator_stint(&mut access, creator).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();

	// Fixture-only trigger DDL targets the Journal mirror after the dispatch
	// receipt commits. Only the failing write's own connection can be lost.
	let failure = if disconnect {
		END_SESSION
	} else {
		"RAISE EXCEPTION 'mirror refused';"
	};
	sqlx::raw_sql(&format!(
		r#"
		CREATE FUNCTION refuse_judge_mirror() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			{failure}
			RETURN NEW;
		END $$;
		CREATE TRIGGER refuse_judge_mirror BEFORE INSERT ON subnode_journal_events
			FOR EACH ROW WHEN (NEW.dedup_key LIKE 'judge-lease:%:AuthorizeDispatch')
			EXECUTE FUNCTION refuse_judge_mirror();
		"#
	))
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let (result, usable) = rooted(async |outside| {
		let result =
			run_item_goal_judge(outside, &fed, &scope, &candidate, &snapshot, false, &|_| {
				Ok(stub.clone())
			})
			.await;
		(result, outside.is_usable())
	})
	.await;
	assert!(usable);
	assert!(matches!(result.unwrap(), Decision::Verdict(_)));
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn card_writer_disconnect_stops_settlement_pass_until_fresh_owner_reconciles(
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
		mut saved,
		..
	} = judge_pair(&database, Some(goal)).await;
	seed_creator_stint(&mut access, creator).await;
	let creator_task_id =
		crate::apps::execution::models::RunInput::read_run(&mut **access.tx, creator)
			.await
			.unwrap()
			.task_id;
	let (appended, _) = saved
		.append_in(
			&fed.store,
			&mut **access.tx,
			JournalChange::Enqueued {
				queue: "pages".into(),
				waiter: Some("feeder".into()),
				wave: Some("w2".into()),
				items: vec![aidash_domain::topology::QueueItemSpec {
					item_id: "p3".into(),
					instruction: "Read p3".into(),
					inputs: vec![],
					evidence_requirements: vec![],
					completion_criteria: None,
				}],
			},
			"enqueue-p3".into(),
			Some(creator_task_id),
			Utc::now(),
		)
		.await
		.unwrap();
	assert!(
		!matches!(
			appended.change,
			aidash_domain::topology::journal::Change::Refused(_)
		),
		"{:?}",
		appended.change
	);
	let behind = next_judge_candidate(
		access.tx.native_mut(),
		&mut saved,
		creator,
		card,
		&BTreeSet::from([first]),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(behind.item_id, "p2");
	assert_eq!(behind.item_task_id, second_task);
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	// Queue a sibling Card Writer request behind the paid handoff so a turn
	// that swallows a poisoned owner would process it after the disconnect.
	let hold = JudgeRequestPayload::for_decision(
		&Decision::Hold(HoldCause::ContextOverflow, "sibling behind"),
		None,
	);
	let mut enqueue_tx = fed.store.pool.begin(&scope).await.unwrap();
	let behind_id = enqueue_judge_request_in_tx(
		&mut *enqueue_tx,
		&behind,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	enqueue_tx.commit().await.unwrap();
	let mut order_tx = fed.store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		order_tx.as_mut(),
		crate::database::lock_order::LockResource::CardJudgeRequests,
		vec![crate::database::lock_order::LockKey::Uuid(behind_id)],
		crate::database::lock_order::LockMode::Update,
		false,
		|update| {
			update
				.value_expr(
					Alias::new("created_at"),
					Expr::cust("CURRENT_TIMESTAMP + INTERVAL '1 hour'"),
				)
				.and_where(Expr::col("id").eq(Expr::value(behind_id)));
		},
	)
	.await
	.unwrap();
	order_tx.commit().await.unwrap();

	// Fixture-only trigger DDL disconnects only the Card Writer's own backend
	// on the first attempt to mark the paid handoff applied.
	sqlx::raw_sql(&format!(
		r#"
		CREATE SEQUENCE card_writer_disconnect_attempt;
		CREATE FUNCTION disconnect_card_writer_on_paid_apply() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF NEW.item_task_id = '{first}' AND NEW.applied_at IS NOT NULL THEN
				IF nextval('card_writer_disconnect_attempt') = 1 THEN
					{END_SESSION}
				END IF;
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER disconnect_card_writer_on_paid_apply
			BEFORE UPDATE ON card_judge_requests
			FOR EACH ROW EXECUTE FUNCTION disconnect_card_writer_on_paid_apply();
		"#
	))
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();

	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let (result, usable) = tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			let result =
				drive_settlement_with_provider(outside, &fed, &scope, card, false, None, &|_| {
					Ok(stub.clone())
				})
				.await;
			(result, outside.is_usable())
		}),
	)
	.await
	.unwrap();
	assert!(!usable, "disconnecting Card Writer must poison owner");
	assert!(result.unwrap_err().is_database());
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	// No failure accounting on the paid handoff, no sibling processing, and no
	// wake (`continue_pending` dispatching p3) may run under the poisoned owner.
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	type FirstRow = (bool, Option<String>, bool, bool, i32, i32, Option<String>);
	let first_rows: Vec<FirstRow> = native::query_as(
		&Query::select()
			.columns([Alias::new("is_paid"), Alias::new("receipt_key")])
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.columns([
				Alias::new("attempts"),
				Alias::new("failures"),
				Alias::new("last_error"),
			])
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(first)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"is_paid",
		"receipt_key",
		"applied",
		"failed",
		"attempts",
		"failures",
		"last_error",
	])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(first_rows.len(), 1);
	assert!(
		first_rows[0].0
			&& first_rows[0].1.is_some()
			&& !first_rows[0].2
			&& !first_rows[0].3
			&& first_rows[0].4 == 0
			&& first_rows[0].5 == 0
			&& first_rows[0].6.is_none(),
		"{first_rows:?}"
	);

	let behind_rows: Vec<(bool, bool, bool, i32, i32, Option<String>)> = native::query_as(
		&Query::select()
			.column(Alias::new("is_paid"))
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.columns([
				Alias::new("attempts"),
				Alias::new("failures"),
				Alias::new("last_error"),
			])
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(second_task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"is_paid",
		"applied",
		"failed",
		"attempts",
		"failures",
		"last_error",
	])
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(behind_rows.len(), 1);
	assert!(
		!behind_rows[0].0
			&& !behind_rows[0].1
			&& !behind_rows[0].2
			&& behind_rows[0].3 == 0
			&& behind_rows[0].4 == 0
			&& behind_rows[0].5.is_none(),
		"{behind_rows:?}"
	);

	let state = super::super::super::super::journal::read(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		!state.runtime.queues["pages"].executions.contains_key("p3"),
		"poisoned owner must not wake pending queue items"
	);
	assert_eq!(
		state.runtime.queues["pages"].executions["p1"].phase,
		ItemPhase::ReadyToJudge
	);
	tx.rollback().await.unwrap();

	// A fresh owner reconciles the retained paid handoff and sibling request
	// without dispatching a second provider call or double-charging spend.
	let restarted = Federation::fixture(fed.store.clone());
	tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &restarted, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await?;
			crate::apps::execution::repositories::settle::drain_all(
				outside, &restarted, &scope, card,
			)
			.await?;
			Ok::<(), Error>(())
		}),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	let mut after_tx = restarted.store.pool.begin(&scope).await.unwrap();
	let spend: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("spent_nanocredits"))
			.from(Alias::new("budget_spend"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *after_tx)
	.await
	.unwrap();
	assert_eq!(spend.iter().sum::<i64>(), 17);

	let reconciled_rows: Vec<(bool, Option<String>, bool, bool, i32, i32)> = native::query_as(
		&Query::select()
			.columns([Alias::new("is_paid"), Alias::new("receipt_key")])
			.expr_as(Expr::col("applied_at").is_not_null(), Alias::new("applied"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("failed"))
			.columns([Alias::new("attempts"), Alias::new("failures")])
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("item_task_id").eq(Expr::value(first)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"is_paid",
		"receipt_key",
		"applied",
		"failed",
		"attempts",
		"failures",
	])
	.fetch_all(&mut *after_tx)
	.await
	.unwrap();
	assert_eq!(reconciled_rows.len(), 1);
	assert!(
		reconciled_rows[0].0
			&& reconciled_rows[0].1.is_some()
			&& reconciled_rows[0].2
			&& !reconciled_rows[0].3
			&& reconciled_rows[0].4 == 0
			&& reconciled_rows[0].5 == 0,
		"{reconciled_rows:?}"
	);
	let mut after_state = super::super::super::super::journal::read(&mut *after_tx, card)
		.await
		.unwrap()
		.unwrap();
	assert!(
		after_state.runtime.queues["pages"].executions["p1"]
			.judge_until
			.is_none()
	);
	assert!(
		next_judge_candidate_at(
			&mut after_tx,
			&mut after_state,
			creator,
			card,
			&BTreeSet::new(),
			Utc::now() + chrono::Duration::minutes(6),
		)
		.await
		.unwrap()
		.is_none()
	);
	after_tx.rollback().await.unwrap();
	assert!(
		only_request(&restarted.store, &scope, second_task)
			.await
			.is_none()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn settle_request_disconnect_stops_card_writer_before_accounting_and_sibling_judge(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::models::SettleRequest;
	use aidash_domain::deliverable::Completion;
	use reinhardt::db::orm::{Json, Model as _};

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
	} = judge_pair(&database, None).await;
	let behind = next_judge_candidate(
		access.tx.native_mut(),
		&mut saved,
		creator,
		card,
		&BTreeSet::from([first]),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(behind.item_id, "p2");
	assert_eq!(behind.item_task_id, second_task);
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	// Queue a sibling Judge request on the same Card so a Settle disconnect
	// that failed to poison the borrowed owner would continue and drain it.
	let hold = JudgeRequestPayload::for_decision(
		&Decision::Hold(HoldCause::ContextOverflow, "sibling behind"),
		None,
	);
	let mut judge_tx = fed.store.pool.begin(&scope).await.unwrap();
	enqueue_judge_request_in_tx(
		&mut *judge_tx,
		&behind,
		&hold,
		false,
		RetryIntent::CrashOrContentionRecovery,
	)
	.await
	.unwrap();
	judge_tx.commit().await.unwrap();

	// Create an OPEN Task, claim it via `local_run` with the registered worker
	// Entry, then move that Run into Settle Wait with one queued SettleRequest.
	let settle_task = fed
		.store
		.create_task(
			&scope,
			card,
			&crate::domain::NewTask {
				task_model: None,
				title: "Settle work".into(),
				description: "Complete work".into(),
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
	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let worker = crate::tenant_roots::registry_entry(&fed.registry, &acme, "worker", "1.0.0").await;
	let settle_run =
		crate::tenant_roots::local_run(&fed.store, &scope, &settle_task, &worker).await;
	let settle_task =
		test_root(async |outside| fed.store.task(outside, &scope, settle_task.id).await)
			.await
			.unwrap();
	let settle_owner = settle_task
		.owner
		.clone()
		.expect("local_run claims the OPEN task under the qualified worker owner");
	let settle_task = fed
		.store
		.transition(
			&scope,
			settle_task.id,
			settle_task.revision,
			&settle_owner,
			TaskStatus::Running,
		)
		.await
		.unwrap();
	let request_id = Uuid::new_v4();
	let settle_state =
		aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Settle {
			request_id,
			resume: aidash_domain::ResumeState::Ready(Default::default()),
		}));
	let pending = aidash_domain::run_state::encode(&settle_state, &Default::default()).unwrap();
	let mut run_tx = fed.store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		run_tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(settle_run.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(
					Alias::new("phase"),
					aidash_domain::RunPhase::Waiting.as_str(),
				)
				.value(Alias::new("pending"), pending)
				.value_expr(Alias::new("lease_owner"), Expr::cust("NULL"))
				.value(
					Alias::new("causes"),
					json!({"current_wait": {"kind": "settle", "detail": "Settling"}}),
				)
				.and_where(Expr::col("id").eq(Expr::value(settle_run.id)));
		},
	)
	.await
	.unwrap();
	run_tx.commit().await.unwrap();
	let settle_run = test_root(async |outside| fed.store.run(outside, &scope, settle_run.id).await)
		.await
		.unwrap();
	let key = format!("complete-{}", settle_task.id);
	let completion = Completion::new(settle_task.id, &key, "done".into(), None);
	let mut db = database.lease.handle();
	SettleRequest::objects()
		.create_with_conn(
			&mut db,
			&SettleRequest {
				run_id: settle_run.id,
				request_id,
				tenant: "acme".into(),
				card_id: card,
				task_id: settle_task.id,
				owner: settle_owner,
				completion_key: key,
				completion: Json(serde_json::to_value(&completion).unwrap()),
				abandon: Json(json!([])),
				tracked: false,
				control_revision: settle_run.control_revision,
				attempts: 0,
				failures: 0,
				last_error: None,
				failed_at: None,
				created_at: Utc::now(),
			},
		)
		.await
		.unwrap();

	// Fixture-only trigger DDL disconnects the Card Writer's own backend on
	// the first attempt to forget the SettleRequest inside `step`.
	sqlx::raw_sql(&format!(
		r#"
		CREATE SEQUENCE settle_writer_disconnect_attempt;
		CREATE FUNCTION disconnect_card_writer_on_settle_forget() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF OLD.run_id = '{}' THEN
				IF nextval('settle_writer_disconnect_attempt') = 1 THEN
					{END_SESSION}
				END IF;
			END IF;
			RETURN OLD;
		END $$;
		CREATE TRIGGER disconnect_card_writer_on_settle_forget
			BEFORE DELETE ON settle_requests
			FOR EACH ROW EXECUTE FUNCTION disconnect_card_writer_on_settle_forget();
		"#,
		settle_run.id
	))
	.execute(&database.owner_connection.clone().into_postgres().unwrap())
	.await
	.unwrap();

	let (result, usable) = tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			let result =
				crate::apps::execution::repositories::settle::drain_all_starting_at_settle(
					outside, &fed, &scope, card,
				)
				.await;
			(result, outside.is_usable())
		}),
	)
	.await
	.unwrap();
	assert!(!usable, "disconnecting Settle Request must poison owner");
	assert!(result.unwrap_err().is_database());
	let mut seq_tx = fed.store.pool.begin(&scope).await.unwrap();
	let disconnect_attempts: i64 =
		native::query_scalar("SELECT last_value FROM settle_writer_disconnect_attempt")
			.scalar_one(&mut *seq_tx)
			.await
			.unwrap();
	seq_tx.rollback().await.unwrap();
	assert_eq!(
		disconnect_attempts, 1,
		"disconnect trigger must have fired during SettleRequest forget"
	);

	// No Settle failure accounting, no Task completion, and no sibling Judge
	// processing may run under the poisoned owner.
	let settle_rows = SettleRequest::objects()
		.filter(SettleRequest::field_run_id().eq(settle_run.id))
		.all_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(settle_rows.len(), 1);
	assert_eq!(settle_rows[0].attempts, 0);
	assert_eq!(settle_rows[0].failures, 0);
	assert!(settle_rows[0].failed_at.is_none());
	assert!(settle_rows[0].last_error.is_none());
	assert_eq!(
		test_root(async |outside| fed.store.task(outside, &scope, settle_task.id).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Running
	);
	let sibling = only_request(&fed.store, &scope, second_task)
		.await
		.expect("sibling Judge request must stay untouched under poisoned owner");
	assert!(!sibling.applied && !sibling.failed);

	// A fresh owner settles both the SettleRequest and the sibling Judge request.
	let restarted = Federation::fixture(fed.store.clone());
	tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			crate::apps::execution::repositories::settle::drain_all(
				outside, &restarted, &scope, card,
			)
			.await
		}),
	)
	.await
	.unwrap()
	.unwrap();
	let remaining = SettleRequest::objects()
		.filter(SettleRequest::field_run_id().eq(settle_run.id))
		.all_with_db(&mut db)
		.await
		.unwrap();
	assert!(remaining.is_empty());
	let mut seq_tx = restarted.store.pool.begin(&scope).await.unwrap();
	let final_attempts: i64 =
		native::query_scalar("SELECT last_value FROM settle_writer_disconnect_attempt")
			.scalar_one(&mut *seq_tx)
			.await
			.unwrap();
	seq_tx.rollback().await.unwrap();
	assert_eq!(final_attempts, 2);
	assert_eq!(
		test_root(async |outside| restarted.store.task(outside, &scope, settle_task.id).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Completed
	);
	assert!(
		only_request(&restarted.store, &scope, second_task)
			.await
			.is_none()
	);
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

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
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &fed, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await
		}),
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
	let restarted = Federation::fixture(fed.store.clone());
	rooted(async |outside| {
		drive_settlement_with_provider(outside, &restarted, &scope, card, false, None, &|_| {
			Ok(stub.clone())
		})
		.await
	})
	.await
	.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
	let item_task = crate::database::test_root(async |outside| {
		restarted.store.task(outside, &scope, first).await
	})
	.await
	.unwrap();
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	// While CardHead stays busy past the short retry budget, revocation proof is
	// persisted and release is deferred without releasing a newer generation.
	let mut holder = begin_apart(&fed.store, &scope).await;
	assert!(CardHead::lock_ordered(&mut *holder, card).await.unwrap());
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &fed, &scope, &candidate, true, true).await
	})
	.await;
	holder.rollback().await.unwrap();

	// Once the Card unlocks, the next reconciliation releases the revoked lease.
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &fed, &scope, &candidate, true, true).await
	})
	.await;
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
	let attempt = after.state.current_attempt("pages", "p1").unwrap();
	assert_eq!(attempt.judge_failures, 0, "a refusal is no judge failure");
	assert!(attempt.judge_retry_at.is_none());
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	rooted(async |outside| {
		drive_settlement_with_provider(outside, &fed, &scope, card, false, None, &|_| {
			Ok(stub.clone())
		})
		.await
	})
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
	let item_task =
		crate::database::test_root(async |outside| fed.store.task(outside, &scope, first).await)
			.await
			.unwrap();
	assert_eq!(item_task.status, TaskStatus::Completed);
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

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
					Expr::value(candidate.revision()),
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

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();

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

	let ledger = test_root(async |outside| fed.store.run_inputs(outside, &scope, creator).await)
		.await
		.unwrap();
	assert!(ledger.iter().any(|entry| {
		entry.content.contains("[judge_intervention_required]")
			&& entry.content.contains(&receipt_key)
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
	let hold = Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD);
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
		vec![LockKey::Uuid(failed)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value(Alias::new("failures"), 3_i32)
				.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(failed)));
		},
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	assert!(
		rooted(async |outside| {
			hand_off_undispatched(outside, &fed, &scope, &candidate, &hold, None).await
		})
		.await
		.unwrap()
	);
	let waiting = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(!waiting.failed && !waiting.applied);
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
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
	let hold = JudgeRequestPayload::for_decision(
		&Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD),
		None,
	);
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
	assert_eq!(again, first);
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
		let gave_up = test_root(async |outside| {
			crate::apps::execution::repositories::settle::judge_failed(
				outside,
				&fed.store,
				&scope,
				old.id,
				old.delivery,
				&Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
				false,
			)
			.await
		})
		.await
		.unwrap();
		assert!(!gave_up, "the failure of the old delivery is not counted");
	}
	let waiting = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(!waiting.failed && !waiting.applied);

	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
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
	let hold = JudgeRequestPayload::for_decision(
		&Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD),
		None,
	);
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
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

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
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
				cause: None,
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	for _ in 0..2 {
		let mut pass = SettlementPass::default();
		pass.judged.insert(second_task);
		let next = rooted(async |outside| {
			advance_under_lock_at(
				outside,
				&fed,
				&scope,
				card,
				creator,
				true,
				&mut pass,
				Utc::now() + chrono::Duration::minutes(6),
			)
			.await
		})
		.await
		.unwrap();
		assert!(next.is_none(), "the queue has no slot for another judgment");
	}
	assert_eq!(
		lost_outcome_notices(&fed.store, &scope, creator, &candidate).await,
		1
	);
}

/// A hold from before the evidence cutover is judged again once its queue has a
/// free slot. Until then the pass goes on: it judges the item that has the slot.
#[rstest::rstest]
#[case::every_slot_taken(Some(1), "p2", ItemPhase::JudgmentHold)]
#[case::a_slot_is_free(None, "p1", ItemPhase::ReadyToJudge)]
#[tokio::test]
async fn a_hold_from_before_the_cutover_waits_for_a_slot(
	#[future] database: DatabaseFixture,
	#[case] limit: Option<u32>,
	#[case] judged: &str,
	#[case] first_phase: ItemPhase,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		mut access,
		mut saved,
		..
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
				cause: None,
			},
			"park-p1".into(),
		)
		.await
		.unwrap();
	saved
		.change(
			&mut **access.tx,
			JournalChange::LimitChanged {
				queue: "pages".into(),
				limit,
			},
			"cap".into(),
		)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	let mut pass = SettlementPass::default();
	let next = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&fed,
			&scope,
			card,
			creator,
			true,
			&mut pass,
			Utc::now(),
		)
		.await
	})
	.await
	.unwrap()
	.expect("one of the two items can be judged");
	assert_eq!(next.item_id, judged);
	assert_eq!(
		first_execution(&fed.store, &scope, card).await.phase,
		first_phase
	);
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();
	let refused = rooted(async |outside| {
		run_item_goal_judge(outside, &fed, &scope, &candidate, &snapshot, false, &|_| {
			Err(Error::Invalid("no such provider".into()))
		})
		.await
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	set_ending(&fed.store, &scope, creator, true).await;
	// One transaction each, so that they failed in this order.
	for turn in 0..20 {
		let mut lost = candidate.clone();
		lost.exec.judge_generation += turn;
		if turn == 19 {
			lost.item_task_id = second_task;
		}
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		give_up_paid_request(&mut *tx, &lost).await;
		tx.commit().await.unwrap();
	}

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
	let behind = only_request(&fed.store, &scope, second_task).await.unwrap();
	assert!(
		!behind.routed,
		"one turn tries a bounded number of requests"
	);
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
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
		&JudgeRequestPayload::for_decision(
			&Decision::Hold(HoldCause::ContextOverflow, CONTEXT_OVERFLOW_HOLD),
			None,
		),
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

	// A concurrent reader protects the same Thread against reopening. It
	// should not prevent the Card Writer from discarding the judgment.
	let mut reader = begin_apart(&fed.store, &scope).await;
	lock_order::query_one(
		&mut *reader,
		LockResource::Threads,
		vec![LockKey::Uuid(card)],
		LockMode::Share,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_owned(),
	)
	.await
	.unwrap();
	tokio::time::timeout(
		Duration::from_secs(10),
		rooted(async |outside| {
			crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card)
				.await
		}),
	)
	.await
	.expect("discard must not wait for a shared Thread lock")
	.unwrap();
	reader.rollback().await.unwrap();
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
		!test_root(async |outside| fed.store.run_inputs(outside, &scope, creator).await)
			.await
			.unwrap()
			.iter()
			.any(|entry| entry.content.contains("[judge_intervention_required]"))
	);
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

/// Reconcile queue attempt 1 on p1. Keep the caller and dispatch proof explicit.
struct ReconcilePage<'a> {
	token: &'a str,
	card: &'a str,
	generation: &'a str,
	attempt_id: &'a str,
	request_digest: &'a str,
	evidence_ref: &'a str,
	fingerprint: &'a str,
	reason: &'a str,
}

impl<'a> ReconcilePage<'a> {
	fn args(self) -> [&'a str; 28] {
		[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			self.token,
			"--card",
			self.card,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			self.generation,
			"--attempt-id",
			self.attempt_id,
			"--action",
			"reconcile",
			"--request-digest",
			self.request_digest,
			"--evidence-ref",
			self.evidence_ref,
			"--fingerprint",
			self.fingerprint,
			"--verdict",
			"met",
			"--reason",
			self.reason,
		]
	}
}

async fn run_recovery_cli(
	store: &crate::store::Store,
	args: &[&str],
	now: chrono::DateTime<Utc>,
) -> Result<serde_json::Value> {
	let registry = crate::bootstrap::management_commands();
	let registered = registry
		.get_capability("judge-dispatch-recovery")
		.expect("judge-dispatch-recovery must be registered in management_commands()");
	let matches = registered
		.cli()
		.try_get_matches_from(args)
		.map_err(|e| Error::Invalid(e.to_string()))?;
	test_root(async |outside| command::run_matches(outside, store, &matches, now).await).await
}

async fn seed_sibling_card_ready_for_judgment(
	fed: &Federation,
	scope: &TenancyScope,
	identity: &crate::authorization::identity::SubjectIdentity,
	agent: &crate::registry::Entry,
	goal: &str,
) -> (Uuid, Uuid, Uuid, JudgeCandidate) {
	let store = &fed.store;
	let card = store
		.create_thread(scope, "alice", "Sibling Card recovery")
		.await
		.unwrap();
	let creator_task = store
		.create_task(
			scope,
			card.id,
			&crate::domain::NewTask {
				task_model: None,
				title: "creator".into(),
				description: "conductor".into(),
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
	let creator_run = crate::tenant_roots::admitted_run(fed, "acme", &creator_task, agent).await;

	let t1 = store
		.create_task(
			scope,
			card.id,
			&crate::domain::NewTask {
				task_model: None,
				title: "pages/p1".into(),
				description: "p1".into(),
				goal: Some(goal.to_owned()),
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			Some("sibling-card-p1"),
		)
		.await
		.unwrap();
	let claimed = crate::database::test_root(async |outside| {
		store
			.claim(outside, scope, t1.id, t1.revision, "alice", agent)
			.await
	})
	.await
	.unwrap();
	store
		.transition(
			scope,
			claimed.id,
			claimed.revision,
			"alice",
			TaskStatus::Running,
		)
		.await
		.unwrap();

	let mut access = Access::begin(store, identity).await.unwrap();
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		access.tx.native_mut(),
		"acme",
		t1.id,
	)
	.await
	.unwrap();

	let doc = queue_doc();
	let stream = crate::apps::execution::models::subnode_journal::Stream {
		tenant: "acme".into(),
		node: card.node.to_string(),
		card: card.id,
		subnode: card.id,
	};
	let mut saved = Saved {
		document: doc.clone(),
		revision: 1,
		subnode: Some(aidash_domain::subnodes::SubnodeId(card.id)),
		stream: Some(stream),
		state: Default::default(),
		pending_stop_effects: false,
		runtime: super::super::teams::Runtime::default(),
	};
	let binding = aidash_domain::topology::journal::ParticipantBinding {
		agent: aidash_domain::registry::EntityRef {
			id: "worker".into(),
			version: "1.0.0".into(),
		},
		model: None,
		allowance: aidash_domain::subnodes::Allowance::default(),
		role_prompt: None,
		external_agent: None,
	};
	let now = Utc::now();
	saved
		.append_in(
			store,
			&mut **access.tx,
			JournalChange::TopologyApplied(Box::new(
				aidash_domain::topology::journal::AppliedTopology {
					document: doc.clone(),
					conductor: creator_run.id,
					links: BTreeMap::from([
						("feeder".into(), creator_task.id),
						("reader".into(), creator_task.id),
						("reviewer".into(), creator_task.id),
						("collector".into(), creator_task.id),
					]),
					limits: BTreeMap::new(),
					bindings: BTreeMap::from([
						("feeder".into(), binding.clone()),
						("reader".into(), binding.clone()),
						("reviewer".into(), binding.clone()),
						("collector".into(), binding),
					]),
					confirmed_inputs: Default::default(),
				},
			)),
			"topo-1".into(),
			None,
			now,
		)
		.await
		.unwrap();
	saved
		.append_in(
			store,
			&mut **access.tx,
			JournalChange::ParticipantJoined {
				participant: "feeder".into(),
				task: creator_task.id,
			},
			"join-feeder".into(),
			None,
			now,
		)
		.await
		.unwrap();
	saved
		.append_in(
			store,
			&mut **access.tx,
			JournalChange::Enqueued {
				queue: "pages".into(),
				waiter: Some("feeder".into()),
				wave: Some("w1".into()),
				items: vec![aidash_domain::topology::QueueItemSpec {
					item_id: "p1".into(),
					instruction: "Read p1".into(),
					inputs: vec![],
					evidence_requirements: vec![],
					completion_criteria: None,
				}],
			},
			"enqueue-1".into(),
			Some(creator_task.id),
			now,
		)
		.await
		.unwrap();
	saved
		.append_in(
			store,
			&mut **access.tx,
			JournalChange::ItemDispatched {
				queue: "pages".into(),
				item: "p1".into(),
				task: t1.id,
				investigate: false,
				budget_refused: false,
				thread: None,
			},
			"dispatch-p1".into(),
			None,
			now,
		)
		.await
		.unwrap();
	saved
		.append_in(
			store,
			&mut **access.tx,
			JournalChange::ItemPhaseChanged {
				queue: "pages".into(),
				item: "p1".into(),
				attempt: 1,
				phase: ItemPhase::ReadyToJudge,
			},
			"ready-p1".into(),
			None,
			now,
		)
		.await
		.unwrap();
	sync_queues(&doc, &BTreeMap::new(), &mut saved.runtime).unwrap();
	sync_queue(&mut saved, "pages").unwrap();
	insert_conductor_stint(access.tx.native_mut(), creator_run.id).await;
	let candidate =
		reserve_first_judge_candidate(card.id, creator_run.id, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, store, scope, card.id, creator_run.id).await
	})
	.await;
	(card.id, creator_run.id, t1.id, candidate)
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
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	let auth = crate::authorization::Authorization {
		pool: fed.store.pool.clone(),
	};
	let operator_token = test_root(async |outside| {
		auth.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let node = crate::tenant_roots::default_node(&fed.store, "acme").await;
	let agent_subject = aidash_domain::qualified_agent(&node, "worker", "1.0.0");
	let agent_token = test_root(async |outside| {
		auth.issue_credential(
			outside,
			"acme",
			&agent_subject,
			3600,
			"deployment_administrator",
		)
		.await
	})
	.await
	.unwrap()
	.token;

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

	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let err = rooted(async |outside| {
		run_item_goal_judge(outside, &fed, &scope, &candidate, &snapshot, false, &|_| {
			Ok(stub.clone())
		})
		.await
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
	let restarted = Federation::fixture(fed.store.clone());

	// Cleanup refuses to release a Started generation.
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &restarted, &scope, &candidate, true, true).await
	})
	.await;

	// Once the lease expires, recovery transitions p1 into a durable
	// unknown-outcome JudgmentHold (distinct from ReadyToJudge), frees its
	// concurrency slot, keeps generation 1 + Dispatch::Started intact, and
	// lets sibling p2 advance with zero duplicate provider calls on p1.
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	let mut pass = SettlementPass::default();
	let first_step = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card,
			creator,
			true,
			&mut pass,
			expired_now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		first_step.is_none(),
		"first recovery pass transitions p1 into unknown-outcome JudgmentHold without redispatching"
	);
	assert!(pass.wake, "parking p1 frees its slot and wakes siblings");
	pass.visited.append(&mut pass.selected);

	// Discover through the REAL registered operator CLI entry.
	let card_str = card.to_string();
	let listed = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"list",
			"--token",
			&operator_token,
			"--card",
			&card_str,
		],
		expired_now,
	)
	.await
	.unwrap();
	let entries = listed["unknown_dispatches"].as_array().unwrap();
	assert_eq!(entries.len(), 1);
	let entry = &entries[0];
	assert_eq!(entry["card_id"], json!(card));
	assert_eq!(entry["queue_name"], json!("pages"));
	assert_eq!(entry["item_id"], json!("p1"));
	assert_eq!(entry["attempt"], json!(1));
	assert_eq!(entry["generation"], json!(candidate.exec.judge_generation));
	assert_eq!(
		entry["attempt_id"],
		json!(judge_attempt_identity(&candidate, 0).1)
	);
	assert_eq!(entry["held"], json!(true));
	let request_digest = entry["request_digest"]
		.as_str()
		.expect("durable model_calls.request_digest must be reported by discovery")
		.to_owned();

	// Verify durable unknown-outcome hold state on the Card.
	let mut inspect = Access::begin(&restarted.store, &identity).await.unwrap();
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
	inspect.finish(Ok(())).await.unwrap();

	// Sibling p2 advances and settles cleanly while p1 stays held with no duplicate call/debit.
	let sibling = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card,
			creator,
			true,
			&mut pass,
			expired_now,
		)
		.await
	})
	.await
	.unwrap()
	.expect("sibling p2 must still advance");
	assert_eq!(sibling.item_task_id, second_task);
	let sibling_outcome =
		rooted(async |outside| judge_item(outside, &restarted, &scope, &sibling, false).await)
			.await;
	assert!(matches!(sibling_outcome, Ok((Decision::Verdict(_), _))));
	settle_through_card_writer(&restarted, &scope, &sibling, sibling_outcome).await;
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	let attempt_id_str = judge_attempt_identity(&candidate, 0).1.to_string();
	let gen_str = candidate.exec.judge_generation.to_string();

	// An Agent subject credential is strictly refused (never accepts an agent-authored verdict).
	let agent_err = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &agent_token,
			card: &card_str,
			generation: &gen_str,
			attempt_id: &attempt_id_str,
			request_digest: &request_digest,
			evidence_ref: "provider-req-001",
			fingerprint: &snapshot.fingerprint,
			reason: "Agent attempt must be rejected.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(agent_err.is_forbidden(), "{agent_err:?}");

	// Untrusted/mismatched durable request_digest is refused.
	let bad_digest_err = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_str,
			generation: &gen_str,
			attempt_id: &attempt_id_str,
			request_digest: "sha256:wrong",
			evidence_ref: "provider-req-001",
			fingerprint: &snapshot.fingerprint,
			reason: "Mismatched digest must fail.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(
		matches!(bad_digest_err, Error::Conflict(_)),
		"{bad_digest_err:?}"
	);

	// Operator reconciles generation 1 via the real registered CLI entry using
	// the durable request_digest proved by model_calls + inference_usage.
	let resolved = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_str,
			generation: &gen_str,
			attempt_id: &attempt_id_str,
			request_digest: &request_digest,
			evidence_ref: "provider-req-001",
			fingerprint: &snapshot.fingerprint,
			reason: "Reconciled from provider record.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap();
	assert_eq!(resolved["resolved"], json!(true));
	assert_eq!(resolved["card_id"], json!(card));

	// Re-running recovery discovers the reconciled receipt on generation 1 and settles once.
	let mut settle_pass = SettlementPass::default();
	settle_pass.judged.insert(second_task);
	let replay = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card,
			creator,
			false,
			&mut settle_pass,
			expired_now,
		)
		.await
	})
	.await
	.unwrap()
	.expect("reconciled generation 1 must be selected for replay");
	assert_eq!(replay.item_task_id, candidate.item_task_id);
	assert_eq!(
		replay.exec.judge_generation,
		candidate.exec.judge_generation
	);
	assert!(replay.receipt.is_some());

	let outcome =
		rooted(async |outside| judge_item(outside, &restarted, &scope, &replay, false).await).await;
	assert!(matches!(outcome, Ok((Decision::Verdict(_), _))));
	settle_through_card_writer(&restarted, &scope, &replay, outcome).await;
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
async fn sibling_cards_sharing_queue_and_item_reconcile_only_selected_card_after_restart(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let goal = "Verify the page.";
	let JudgePair {
		fed,
		scope,
		card: card_a,
		creator: creator_a,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some(goal)).await;
	let identity = access.identity.clone();
	insert_conductor_stint(access.tx.native_mut(), creator_a).await;
	let candidate_a =
		reserve_first_judge_candidate(card_a, creator_a, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card_a, creator_a).await
	})
	.await;

	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = crate::tenant_roots::registry_entry(&fed.registry, &acme, "worker", "1.0.0").await;
	let (card_b, creator_b, _, candidate_b) =
		seed_sibling_card_ready_for_judgment(&fed, &scope, &identity, &agent, goal).await;
	assert_ne!(card_a, card_b);

	let operator_token = test_root(async |outside| {
		crate::authorization::Authorization {
			pool: fed.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;

	// Fail receipt writes on both sibling Cards after one real provider call each.
	let owner_pool = database.owner_connection.clone().into_postgres().unwrap();
	sqlx::raw_sql(
		r#"
		CREATE FUNCTION fail_sibling_judge_receipt() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
		BEGIN
			IF NEW.call_key LIKE 'wq-judge-result:%' AND NEW.call_key NOT LIKE '%:dispatch' AND NEW.call_key NOT LIKE '%:unknown-hold' THEN
				RAISE EXCEPTION 'simulated process stop before receipt commit' USING ERRCODE = 'P0001';
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER fail_sibling_judge_receipt
			BEFORE INSERT ON subnode_operation_receipts
			FOR EACH ROW EXECUTE FUNCTION fail_sibling_judge_receipt();
		"#,
	)
	.execute(&owner_pool)
	.await
	.unwrap();

	let snap_a =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate_a, false).await)
			.await
			.unwrap();
	let snap_b =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate_b, false).await)
			.await
			.unwrap();
	let stub_a = Arc::new(Stub(AtomicUsize::new(0)));
	let stub_b = Arc::new(Stub(AtomicUsize::new(0)));
	assert!(
		rooted(async |outside| run_item_goal_judge(
			outside,
			&fed,
			&scope,
			&candidate_a,
			&snap_a,
			false,
			&|_| { Ok(stub_a.clone()) }
		)
		.await)
		.await
		.is_err()
	);
	assert!(
		rooted(async |outside| run_item_goal_judge(
			outside,
			&fed,
			&scope,
			&candidate_b,
			&snap_b,
			false,
			&|_| { Ok(stub_b.clone()) }
		)
		.await)
		.await
		.is_err()
	);
	assert_eq!(stub_a.0.load(Ordering::SeqCst), 1);
	assert_eq!(stub_b.0.load(Ordering::SeqCst), 1);

	// Restart process and expire both Cards into unknown-outcome JudgmentHold.
	sqlx::raw_sql(
		"DROP TRIGGER fail_sibling_judge_receipt ON subnode_operation_receipts; DROP FUNCTION fail_sibling_judge_receipt();",
	)
	.execute(&owner_pool)
	.await
	.unwrap();
	let restarted = Federation::fixture(fed.store.clone());
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_a,
			creator_a,
			true,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_b,
			creator_b,
			true,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);

	// Real operator CLI discovers BOTH sibling Cards with identical queue/item names
	// disambiguated by exact local card_id, attempt_id, and request_digest.
	let card_a_str = card_a.to_string();
	let card_b_str = card_b.to_string();
	let listed = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"list",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--card",
			&card_b_str,
		],
		expired_now,
	)
	.await
	.unwrap();
	let entries = listed["unknown_dispatches"].as_array().unwrap();
	assert_eq!(entries.len(), 2);
	let entry_a = entries
		.iter()
		.find(|e| e["card_id"] == json!(card_a))
		.expect("card_a discovered");
	let entry_b = entries
		.iter()
		.find(|e| e["card_id"] == json!(card_b))
		.expect("card_b discovered");
	assert_eq!(entry_a["queue_name"], json!("pages"));
	assert_eq!(entry_a["item_id"], json!("p1"));
	assert_eq!(entry_b["queue_name"], json!("pages"));
	assert_eq!(entry_b["item_id"], json!("p1"));
	let attempt_a = entry_a["attempt_id"].as_str().unwrap().to_owned();
	let digest_a = entry_a["request_digest"].as_str().unwrap().to_owned();
	let gen_a = entry_a["generation"].as_u64().unwrap().to_string();

	// Cross-Card mismatch (card_b with card_a's attempt_id) is strictly refused.
	let cross_err = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_b_str,
			generation: &gen_a,
			attempt_id: &attempt_a,
			request_digest: &digest_a,
			evidence_ref: "provider-req-a",
			fingerprint: &snap_a.fingerprint,
			reason: "Cross-card attempt must fail.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(matches!(cross_err, Error::Conflict(_)), "{cross_err:?}");

	// Reconcile ONLY card_a via the real operator CLI entry.
	let resolved = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_a_str,
			generation: &gen_a,
			attempt_id: &attempt_a,
			request_digest: &digest_a,
			evidence_ref: "provider-req-a",
			fingerprint: &snap_a.fingerprint,
			reason: "Reconciled card_a only.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap();
	assert_eq!(resolved["resolved"], json!(true));
	assert_eq!(resolved["card_id"], json!(card_a));

	// Settle card_a: replays once with zero provider resends.
	let mut pass_a = SettlementPass::default();
	let replay_a = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_a,
			creator_a,
			false,
			&mut pass_a,
			expired_now,
		)
		.await
	})
	.await
	.unwrap()
	.expect("reconciled card_a generation must replay");
	assert_eq!(replay_a.item_task_id, candidate_a.item_task_id);
	assert_eq!(
		replay_a.exec.judge_generation,
		candidate_a.exec.judge_generation
	);
	assert!(replay_a.receipt.is_some());
	let outcome_a =
		rooted(async |outside| judge_item(outside, &restarted, &scope, &replay_a, false).await)
			.await;
	assert!(matches!(outcome_a, Ok((Decision::Verdict(_), _))));
	settle_through_card_writer(&restarted, &scope, &replay_a, outcome_a).await;
	assert_eq!(stub_a.0.load(Ordering::SeqCst), 1);

	// Verify card_b remains untouched in its unknown-outcome JudgmentHold with zero resends.
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_b,
			creator_b,
			true,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);
	assert_eq!(stub_b.0.load(Ordering::SeqCst), 1);
	let remaining = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"list",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--card",
			&card_b_str,
		],
		expired_now,
	)
	.await
	.unwrap();
	let left = remaining["unknown_dispatches"].as_array().unwrap();
	assert_eq!(left.len(), 1);
	assert_eq!(left[0]["card_id"], json!(card_b));
	assert_eq!(left[0]["held"], json!(true));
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
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	candidate
		.fence(&mut **access.tx, Dispatch::Started)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;

	let operator_token = test_root(async |outside| {
		crate::authorization::Authorization {
			pool: fed.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;

	let restarted = Federation::fixture(fed.store.clone());
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	let mut pass = SettlementPass::default();
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card,
			creator,
			true,
			&mut pass,
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);

	// Explicit operator resolution via registered CLI allows a fresh generation
	// while keeping generation 1's Dispatch::Started fence intact as audit history.
	let card_str = card.to_string();
	let gen_str = candidate.exec.judge_generation.to_string();
	let attempt_id_str = judge_attempt_identity(&candidate, 0).1.to_string();
	let resolved = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&operator_token,
			"--card",
			&card_str,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			&gen_str,
			"--attempt-id",
			&attempt_id_str,
			"--action",
			"authorize-fresh-attempt",
			"--reason",
			"Operator confirmed provider did not record a result.",
		],
		expired_now,
	)
	.await
	.unwrap();
	assert_eq!(resolved["resolved"], json!(true));

	let mut next_pass = SettlementPass::default();
	next_pass.judged.insert(second_task);
	let fresh = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card,
			creator,
			true,
			&mut next_pass,
			expired_now,
		)
		.await
	})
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

struct ParseRetryStub(AtomicUsize);
#[async_trait::async_trait]
impl aidash_application::ports::ModelProvider for ParseRetryStub {
	async fn infer(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: ModelRequest,
		_: &dyn aidash_application::ports::InferenceProgressSink,
	) -> aidash_application::Result<aidash_domain::provider::ModelResponse> {
		let call = self.0.fetch_add(1, Ordering::SeqCst);
		let mut reply = if call == 0 {
			model_text_response("not valid json from first physical attempt")
		} else {
			model_text_response(r#"{"verdict":"met","reason":"Verified on parse retry."}"#)
		};
		reply.reported.cost = Some(aidash_domain::provider::usage::ProviderCost {
			nanocredits: 17,
			upstream_nanocredits: None,
		});
		Ok(reply)
	}
}

/// A crash after charging malformed JSON but before dispatching the retry
/// leaves a known result. The next evaluator can spend only attempt one.
#[rstest::rstest]
#[tokio::test]
async fn restart_resumes_only_the_unsent_parse_retry(#[future] database: DatabaseFixture) {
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
	} = judge_pair(&database, Some("Verify the page.")).await;
	insert_conductor_stint(access.tx.native_mut(), creator).await;
	let candidate = reserve_first_judge_candidate(card, creator, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();
	let owner = database.owner_connection.clone().into_postgres().unwrap();
	// Fixture-only trigger DDL aborts the transaction that would arm attempt 1.
	let retry = judge_attempt_identity(&candidate, 1).1;
	sqlx::raw_sql(&format!(
		r#"
		CREATE FUNCTION stop_before_parse_retry() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			RAISE EXCEPTION 'simulated stop before sending parse retry';
		END $$;
		CREATE TRIGGER stop_before_parse_retry BEFORE INSERT ON inference_usage
			FOR EACH ROW WHEN (NEW.attempt_id = '{retry}'::uuid)
			EXECUTE FUNCTION stop_before_parse_retry();
	"#
	))
	.execute(&owner)
	.await
	.unwrap();
	let stub = Arc::new(ParseRetryStub(AtomicUsize::new(0)));
	assert!(
		rooted(async |outside| {
			run_item_goal_judge(outside, &fed, &scope, &candidate, &snapshot, false, &|_| {
				Ok(stub.clone())
			})
			.await
		})
		.await
		.is_err()
	);
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
	sqlx::raw_sql("DROP TRIGGER stop_before_parse_retry ON inference_usage; DROP FUNCTION stop_before_parse_retry();")
		.execute(&owner).await.unwrap();

	let restarted = Federation::fixture(fed.store.clone());
	for _ in 0..2 {
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &restarted, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await
		})
		.await
		.unwrap();
	}
	assert_eq!(stub.0.load(Ordering::SeqCst), 2);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let attempts = durable_judge_attempts(&mut *tx, &candidate, creator)
		.await
		.unwrap();
	assert_eq!(attempts.len(), 2);
	assert_eq!(attempts[1].attempt_id, retry);
	tx.rollback().await.unwrap();
	let request = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(request.is_paid && request.applied && !request.failed);
}

#[rstest::rstest]
#[tokio::test]
async fn parse_retry_unknown_receipt_reconciles_only_second_attempt_proof_after_restart(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let goal = "Verify the page.";
	let JudgePair {
		fed,
		scope,
		card: card_a,
		creator: creator_a,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some(goal)).await;
	let identity = access.identity.clone();
	insert_conductor_stint(access.tx.native_mut(), creator_a).await;
	let candidate_a =
		reserve_first_judge_candidate(card_a, creator_a, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card_a, creator_a).await
	})
	.await;

	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = crate::tenant_roots::registry_entry(&fed.registry, &acme, "worker", "1.0.0").await;
	let (card_b, creator_b, _, candidate_b) =
		seed_sibling_card_ready_for_judgment(&fed, &scope, &identity, &agent, goal).await;

	let operator_token = test_root(async |outside| {
		crate::authorization::Authorization {
			pool: fed.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;

	// Fail final result receipt inserts while allowing dispatch fences and
	// attempt 0's unreadable response accounting to commit, so card_a persists
	// both attempt 0 and parse-retry attempt 1 with no final JudgeReceipt.
	let owner_pool = database.owner_connection.clone().into_postgres().unwrap();
	sqlx::raw_sql(
		r#"
		CREATE FUNCTION fail_parse_retry_receipt() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
		BEGIN
			IF NEW.call_key LIKE 'wq-judge-result:%' AND NEW.call_key NOT LIKE '%:dispatch' AND NEW.call_key NOT LIKE '%:unknown-hold' THEN
				RAISE EXCEPTION 'simulated process stop after parse retry dispatch' USING ERRCODE = 'P0001';
			END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER fail_parse_retry_receipt
			BEFORE INSERT ON subnode_operation_receipts
			FOR EACH ROW EXECUTE FUNCTION fail_parse_retry_receipt();
		"#,
	)
	.execute(&owner_pool)
	.await
	.unwrap();

	let snap_a =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate_a, false).await)
			.await
			.unwrap();
	let snap_b =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate_b, false).await)
			.await
			.unwrap();
	let stub_a = Arc::new(ParseRetryStub(AtomicUsize::new(0)));
	let stub_b = Arc::new(Stub(AtomicUsize::new(0)));
	assert!(
		rooted(async |outside| run_item_goal_judge(
			outside,
			&fed,
			&scope,
			&candidate_a,
			&snap_a,
			false,
			&|_| { Ok(stub_a.clone()) }
		)
		.await)
		.await
		.is_err()
	);
	assert_eq!(
		stub_a.0.load(Ordering::SeqCst),
		2,
		"card_a must have executed attempt 0 (unreadable) and parse-retry attempt 1"
	);
	assert!(
		rooted(async |outside| run_item_goal_judge(
			outside,
			&fed,
			&scope,
			&candidate_b,
			&snap_b,
			false,
			&|_| { Ok(stub_b.clone()) }
		)
		.await)
		.await
		.is_err()
	);
	assert_eq!(stub_b.0.load(Ordering::SeqCst), 1);

	let spend_before_restart: i64 = {
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		let rows: Vec<i64> = native::query_scalar(
			&Query::select()
				.column(Alias::new("spent_nanocredits"))
				.from(Alias::new("budget_spend"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await
		.unwrap();
		tx.rollback().await.unwrap();
		rows.into_iter().sum()
	};

	sqlx::raw_sql(
		"DROP TRIGGER fail_parse_retry_receipt ON subnode_operation_receipts; DROP FUNCTION fail_parse_retry_receipt();",
	)
	.execute(&owner_pool)
	.await
	.unwrap();
	let restarted = Federation::fixture(fed.store.clone());
	let expired_now = Utc::now() + chrono::Duration::minutes(6);
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_a,
			creator_a,
			true,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		rooted(async |outside| advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_b,
			creator_b,
			true,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);

	// Discovery must expose BOTH physical attempts on card_a and point its
	// active attempt_id at parse-retry attempt 1 (not stale attempt 0).
	let card_a_str = card_a.to_string();
	let card_b_str = card_b.to_string();
	let listed = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"list",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--card",
			&card_b_str,
		],
		expired_now,
	)
	.await
	.unwrap();
	let entries = listed["unknown_dispatches"].as_array().unwrap();
	assert_eq!(entries.len(), 2);
	let entry_a = entries
		.iter()
		.find(|e| e["card_id"] == json!(card_a))
		.expect("card_a discovered");
	let attempts_a = entry_a["attempts"].as_array().unwrap();
	assert_eq!(attempts_a.len(), 2);
	assert_eq!(attempts_a[0]["attempt_index"], json!(0));
	assert_eq!(attempts_a[1]["attempt_index"], json!(1));
	let attempt_0_id = judge_attempt_identity(&candidate_a, 0).1;
	let attempt_1_id = judge_attempt_identity(&candidate_a, 1).1;
	assert_ne!(attempt_0_id, attempt_1_id);
	assert_eq!(attempts_a[0]["attempt_id"], json!(attempt_0_id));
	assert_eq!(attempts_a[1]["attempt_id"], json!(attempt_1_id));
	assert_eq!(entry_a["attempt_id"], json!(attempt_1_id));
	let digest_1 = attempts_a[1]["request_digest"].as_str().unwrap().to_owned();
	let gen_a = entry_a["generation"].as_u64().unwrap().to_string();

	// Attempting to reconcile with attempt 0's ID must be refused because
	// parse-retry attempt 1 is the unresolved physical attempt.
	let attempt_0_str = attempt_0_id.to_string();
	let stale_attempt_err = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_a_str,
			generation: &gen_a,
			attempt_id: &attempt_0_str,
			request_digest: &digest_1,
			evidence_ref: "provider-req-attempt-0",
			fingerprint: &snap_a.fingerprint,
			reason: "Attempt 0 evidence cannot clear attempt 1.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(
		matches!(stale_attempt_err, Error::Conflict(_)),
		"{stale_attempt_err:?}"
	);

	// Reconciling with attempt 1's proof succeeds and settles card_a once with
	// no extra provider call or debit, leaving sibling card_b unchanged.
	let attempt_1_str = attempt_1_id.to_string();
	let resolved = run_recovery_cli(
		&restarted.store,
		&ReconcilePage {
			token: &operator_token,
			card: &card_a_str,
			generation: &gen_a,
			attempt_id: &attempt_1_str,
			request_digest: &digest_1,
			evidence_ref: "provider-req-attempt-1",
			fingerprint: &snap_a.fingerprint,
			reason: "Reconciled from parse-retry attempt 1.",
		}
		.args(),
		expired_now,
	)
	.await
	.unwrap();
	assert_eq!(resolved["resolved"], json!(true));
	assert_eq!(resolved["attempt_id"], json!(attempt_1_id));

	let replay_a = rooted(async |outside| {
		advance_under_lock_at(
			outside,
			&restarted,
			&scope,
			card_a,
			creator_a,
			false,
			&mut SettlementPass::default(),
			expired_now,
		)
		.await
	})
	.await
	.unwrap()
	.expect("reconciled parse-retry generation must replay");
	let outcome_a =
		rooted(async |outside| judge_item(outside, &restarted, &scope, &replay_a, false).await)
			.await;
	assert!(matches!(outcome_a, Ok((Decision::Verdict(_), _))));
	settle_through_card_writer(&restarted, &scope, &replay_a, outcome_a).await;

	assert_eq!(
		stub_a.0.load(Ordering::SeqCst),
		2,
		"no extra provider call may occur during parse-retry reconciliation"
	);
	assert_eq!(stub_b.0.load(Ordering::SeqCst), 1);

	let mut verify_tx = restarted.store.pool.begin(&scope).await.unwrap();
	let spend_after: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("spent_nanocredits"))
			.from(Alias::new("budget_spend"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *verify_tx)
	.await
	.unwrap();
	assert_eq!(
		spend_after.into_iter().sum::<i64>(),
		spend_before_restart,
		"no extra debit may occur during reconciliation"
	);
	let state_a = super::super::super::super::journal::read(&mut *verify_tx, card_a)
		.await
		.unwrap()
		.unwrap();
	assert!(
		state_a.runtime.queues["pages"].state.items["p1"]
			.status
			.is_terminal()
	);
	let state_b = super::super::super::super::journal::read(&mut *verify_tx, card_b)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		state_b.runtime.queues["pages"].executions["p1"].phase,
		ItemPhase::JudgmentHold
	);
	assert!(state_b.runtime.queues["pages"].state.items["p1"].judgment_hold);
	verify_tx.rollback().await.unwrap();
}

/// `file` in the item's output folder, from the root of the Layer. The judge
/// looks at no other file a Participant read.
fn output_file(candidate: &JudgeCandidate, file: &str) -> String {
	format!(
		"{}{file}",
		candidate.output_dir.trim_start_matches("/work/")
	)
}

/// The Layer of `p1`'s only participant, holding the `out.txt` it wrote and
/// read back.
struct ReaderLayer {
	fed: Federation,
	candidate: JudgeCandidate,
	id: Uuid,
	_blobs: tempfile::TempDir,
}

impl ReaderLayer {
	/// Bind a reader to `p1` whose Layer keeps its `out.txt`. The candidate
	/// holds a lease.
	async fn bind(
		fed: &Federation,
		scope: &TenancyScope,
		card: Uuid,
		creator: Uuid,
		first: Uuid,
		saved: &mut Saved,
	) -> Self {
		use crate::apps::execution::repositories::task_pods::version_fixtures as fixtures;

		let candidate =
			bind_reader_participant(fed, scope, card, creator, first, saved, Seat::Started).await;
		let blobs = tempfile::tempdir().unwrap();
		let mut store = fed.store.clone();
		store.capabilities = store.capabilities.clone().with_blob_store(Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
		let space =
			crate::database::test_root(async |outside| store.thread(outside, scope, card).await)
				.await
				.unwrap()
				.scratch_space_id;
		let digests = fixtures::store_blobs(&store, "acme", [b"done".to_vec()]).await;
		let files = BTreeMap::from([(output_file(&candidate, "out.txt"), digests[0])]);
		let base = fixtures::store_version(&store, "acme", space, files, true).await;
		let source = candidate.exec.participants["reader"].source().unwrap();
		let id = Uuid::new_v4();
		let mut tx = store.control_pool.begin(scope).await.unwrap();
		native::query(
			&Query::insert()
				.into_table(Alias::new("execution_task_layers"))
				.columns(
					[
						"id",
						"tenant",
						"scratch_space_id",
						"task_id",
						"task_generation",
						"base_version_id",
						"storage_bytes",
						"last_active_at",
						"state",
						"outcome",
						"has_volume",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(id),
					Expr::value("acme"),
					Expr::value(space),
					Expr::value(source.task),
					Expr::value(1_i64),
					Expr::value(base.id),
					Expr::value(1_i64 << 30),
					Expr::value(Utc::now()),
					Expr::value("released"),
					Expr::value("empty"),
					Expr::value(false),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let layer = Self {
			fed: Federation::fixture(store),
			candidate,
			id,
			_blobs: blobs,
		};
		layer.read_back(scope, "out.txt").await;
		layer
	}

	/// Record that the reader read `file`, "done", from its own Layer.
	async fn read_back(&self, scope: &TenancyScope, file: &str) {
		let run = self.candidate.exec.participants["reader"].run.unwrap();
		let path = output_file(&self.candidate, file);
		let context = test_root(async |outside| {
			crate::apps::identity::services::execution::testing::seed_read_back_event(
				outside,
				&self.fed.store,
				"acme",
				run,
				&path,
				"done",
			)
			.await
		})
		.await
		.unwrap();
		let mut tx = self.fed.store.pool.begin(scope).await.unwrap();
		lock_order::execute_update_for_mode(
			&mut *tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(run)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("context"), json!(context))
					.and_where(Expr::col("id").eq(Expr::value(run)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// Whether the Layer's ended Task still waits for its files to be saved.
	async fn saving(&self, scope: &TenancyScope, saving: bool) {
		let mut tx = self.fed.store.control_pool.begin(scope).await.unwrap();
		native::query(
			&Query::update()
				.table(Alias::new("execution_task_layers"))
				.value(Alias::new("fold_pending"), saving)
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
}

/// A paid verdict whose files are being saved when it is applied keeps its
/// lease and its receipt, and applies unchanged once they are.
#[rstest::rstest]
#[tokio::test]
async fn a_paid_verdict_waits_for_the_files_it_rests_on(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	access.finish(Ok(())).await.unwrap();
	let layer = ReaderLayer::bind(&fed, &scope, card, creator, first, &mut saved).await;
	let candidate = &layer.candidate;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot = rooted(async |outside| {
		evidence::collect(outside, &layer.fed, &scope, candidate, false).await
	})
	.await
	.unwrap();
	assert_eq!(
		snapshot.data["aidash_item_evidence"]["verified_read_backs"]
			.as_array()
			.map(Vec::len),
		Some(1),
		"the verdict rests on the reader's file"
	);
	let met = RecordedOutcome::Verdict(Judgment {
		verdict: Verdict::Met,
		reason: "Verified.".into(),
		unmet_criterion: None,
		correction: None,
	});
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	candidate.fence(&mut *tx, Dispatch::Started).await.unwrap();
	record_outcome_in_tx(&mut *tx, candidate, &snapshot, &met, None, false)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	layer.saving(&scope, true).await;
	// A restarted server defers it too.
	for fed in [
		layer.fed.clone(),
		Federation::fixture(layer.fed.store.clone()),
	] {
		rooted(async |outside| {
			crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card)
				.await
		})
		.await
		.unwrap();
		let waiting = only_request(&fed.store, &scope, candidate.item_task_id)
			.await
			.unwrap();
		assert!(waiting.is_paid && !waiting.applied && !waiting.failed);
		let exec = first_execution(&fed.store, &scope, card).await;
		assert_eq!(exec.phase, ItemPhase::ReadyToJudge);
		assert!(exec.judge_until.is_some(), "the paid lease is kept");
		assert_eq!(exec.judge_generation, candidate.exec.judge_generation);
	}

	layer.saving(&scope, false).await;
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &layer.fed, &scope, card)
			.await
	})
	.await
	.unwrap();
	let used = only_request(&fed.store, &scope, candidate.item_task_id)
		.await
		.unwrap();
	assert!(used.is_paid && used.applied && !used.failed, "{used:?}");
	let exec = first_execution(&fed.store, &scope, card).await;
	assert!(exec.judge_until.is_none());
	assert_ne!(
		exec.phase,
		ItemPhase::ReadyToJudge,
		"the verdict took effect"
	);
}

/// An item whose files are being saved is judged by a later evaluation: it is
/// neither held nor failed, nothing is paid, and its sibling proceeds.
#[rstest::rstest]
#[tokio::test]
async fn an_item_is_judged_once_its_files_are_saved(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	seed_creator_stint(&mut access, creator).await;
	access.finish(Ok(())).await.unwrap();
	let layer = ReaderLayer::bind(&fed, &scope, card, creator, first, &mut saved).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &layer.fed, &scope, &layer.candidate, true, true).await
	})
	.await;
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	let evaluate = async || {
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &layer.fed, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await
		})
		.await
		.unwrap();
	};
	let read = async || {
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		let state = super::super::super::super::journal::read(&mut *tx, card)
			.await
			.unwrap()
			.unwrap();
		tx.rollback().await.unwrap();
		state
	};

	layer.saving(&scope, true).await;
	evaluate().await;
	assert_eq!(stub.0.load(Ordering::SeqCst), 0);
	assert!(only_request(&fed.store, &scope, first).await.is_none());
	let state = read().await;
	let executions = &state.runtime.queues["pages"].executions;
	assert_eq!(executions["p1"].phase, ItemPhase::ReadyToJudge);
	assert!(executions["p1"].judge_until.is_none());
	assert_eq!(
		state
			.state
			.current_attempt("pages", "p1")
			.unwrap()
			.judge_failures,
		0
	);
	assert_ne!(
		executions["p2"].phase,
		ItemPhase::ReadyToJudge,
		"the sibling is judged in the same evaluation"
	);

	layer.saving(&scope, false).await;
	evaluate().await;
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
	let used = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(used.is_paid && used.applied && !used.failed, "{used:?}");
	evaluate().await;
	assert_eq!(stub.0.load(Ordering::SeqCst), 1, "judged once");
}

struct InvestigatingJudge(AtomicUsize, bool, bool);

#[async_trait::async_trait]
impl aidash_application::ports::ModelProvider for InvestigatingJudge {
	async fn infer(
		&self,
		_: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		_: &dyn aidash_application::ports::InferenceProgressSink,
	) -> aidash_application::Result<aidash_domain::provider::ModelResponse> {
		let n = self.0.fetch_add(1, Ordering::SeqCst);
		assert!(request.tools.iter().any(|t| t.name == "journal_read"));
		assert!(!request.tools.iter().any(|t| t.name == "file_write"));
		let ModelContext::Native(context) = request.context else {
			panic!("expected quoted native context")
		};
		let packet: Value = serde_json::from_str(&context.volatile).unwrap();
		let progress = &packet["investigation"];
		assert_eq!(
			progress["remaining_dispatches"],
			if self.2 {
				2 - n
			} else if self.1 {
				1
			} else {
				40 - n
			}
		);
		let mut reply = model_text_response(r#"{"verdict":"met","reason":"criteria_satisfied"}"#);
		if n == 0 {
			assert_eq!(progress["sources"][0]["participant"], "reader");
			assert!(
				!context.volatile.contains("synthetic reader observation"),
				"intermediate readers do not supply initial context"
			);
			reply.tool_calls.push(aidash_domain::provider::ToolCall {
				id: "inspect".into(),
				name: "journal_read".into(),
				arguments: json!({"run":progress["sources"][0]["run"],
                    "from":progress["sources"][0]["journal_head"],
                    "through":progress["sources"][0]["journal_head"]}),
			});
			if self.2 {
				let mut next = reply.tool_calls[0].clone();
				reply.tool_calls[0].arguments["run"] = json!(Uuid::nil());
				next.id = "remaining".into();
				reply.tool_calls.push(next);
			}
		} else {
			assert_eq!(n, 1);
			assert_eq!(progress["turn"], 1);
			let lookup = &progress["observations"][usize::from(self.2)];
			assert_eq!(lookup["operation"], "journal_read");
			assert_eq!(
				lookup["result"]["entries"][0]["data"]["claim"],
				"synthetic reader observation"
			);
			assert!(!context.volatile.contains("synthetic private reasoning"));
		}
		reply.reported.cost = Some(aidash_domain::provider::usage::ProviderCost {
			nanocredits: 17,
			upstream_nanocredits: None,
		});
		Ok(reply)
	}
}

#[rstest::rstest]
#[case::within_allowance(None, false)]
#[case::human_approves(Some(true), false)]
#[case::human_refuses(Some(false), false)]
#[case::half_done_approved(Some(true), true)]
#[case::half_done_refused(Some(false), true)]
#[tokio::test]
async fn item_investigation_recovers_a_tool_result_before_the_next_dispatch(
	#[future] database: DatabaseFixture,
	#[case] approval: Option<bool>,
	#[case] timed: bool,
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
	} = judge_pair_with_policy(&database, Some("Verify the synthetic result."), true).await;
	let person = access.identity.clone();
	if approval.is_some() {
		let mut settings = aidash_domain::goal::investigation::Settings::default();
		settings.defaults.dispatches = if timed { 2 } else { 1 };
		settings.ceilings.dispatches = 2;
		if timed {
			settings.defaults.active_seconds = 10;
			settings.ceilings.active_seconds = 20;
		}
		goal_judge::set_settings(&mut **access.tx, "acme", &settings)
			.await
			.unwrap();
	}
	insert_conductor_stint(access.tx.native_mut(), creator).await;
	access.finish(Ok(())).await.unwrap();
	let candidate =
		bind_live_reader_participant(&fed, &scope, card, creator, first, &mut saved).await;
	assert!(candidate.exec.investigate);
	let source = candidate.exec.participants["reader"].source().unwrap();
	let mut reader = test_root(async |outside| fed.store.run(outside, &scope, source.run).await)
		.await
		.unwrap();

	reader
		.context
		.push(aidash_domain::context::ContextEvent::Assistant {
			epoch: 1,
			text: "synthetic reader observation".into(),
			calls: vec![],
			reasoning: Some(aidash_domain::provider::reasoning::Reasoning::ChatDetails {
				details: vec![json!({"text":"synthetic private reasoning"})],
			}),
			provider_activity: vec![],
		});
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(reader.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("context"), json!(reader.context))
				.and_where(Expr::col("id").eq(Expr::value(reader.id)));
		},
	)
	.await
	.unwrap();
	crate::apps::execution::repositories::context_journal::append(
		&mut tx,
		reader.id,
		&reader.context,
		false,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	cancel_task_for_test(&fed.store, &scope, second_task).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let stub = Arc::new(InvestigatingJudge(
		AtomicUsize::new(0),
		approval.is_some(),
		timed,
	));
	rooted(async |outside| {
		let snapshot = evidence::collect(outside, &fed, &scope, &candidate, false).await?;
		let initial = investigation::resume(outside, &fed, &scope, &candidate, &snapshot)
			.await?
			.unwrap();
		let step = judge_step(
			outside,
			&fed,
			&scope,
			&candidate,
			&snapshot,
			false,
			&|_| Ok(stub.clone()),
			0,
			Some(initial),
		)
		.await?;
		assert!(step.is_none());
		if timed {
			// Simulate a worker loss immediately after the first tool consumed the last millisecond.
			fed.store
				.control_pool
				.atomic_with(outside, &scope, async |tx| {
					let prior = candidate.checkpoint(tx).await?.unwrap();
					let mut half = prior.clone();
					let mut first =
						aidash_application::ports::execution::investigation::refused(0, 0);
					first.result["refused"] = json!("checkpointed once");
					let remaining = half.state.remaining().1;
					half.state.observe(first, remaining)?;
					candidate.write_checkpoint(tx, Some(&prior), &half).await
				})
				.await?;
		}
		let saved = investigation::resume(outside, &fed, &scope, &candidate, &snapshot).await?;
		assert_eq!(saved.is_none(), approval.is_some());
		Ok::<_, Error>(())
	})
	.await
	.unwrap();
	assert!(only_request(&fed.store, &scope, first).await.is_none());
	let restarted = Federation::fixture(fed.store.clone());
	let read_checkpoint = async || {
		let mut tx = fed.store.pool.begin(&scope).await.unwrap();
		let saved = candidate.checkpoint(&mut *tx).await.unwrap().unwrap();
		tx.rollback().await.unwrap();
		saved.state
	};
	let before = read_checkpoint().await;
	assert_eq!(
		before.observations.len(),
		usize::from(approval.is_none() || timed)
	);
	assert_eq!(before.turn, u32::from(approval.is_none()));
	assert_eq!(before.spent, 1);
	let evaluate = async || {
		rooted(async |outside| {
			drive_settlement_with_provider(outside, &restarted, &scope, card, false, None, &|_| {
				Ok(stub.clone())
			})
			.await
		})
		.await
		.unwrap();
	};
	if let Some(approved) = approval {
		let exec = first_execution(&fed.store, &scope, card).await;
		assert_eq!(exec.phase, ItemPhase::JudgmentHold);
		assert_eq!(
			exec.judgment_hold_cause,
			Some(HoldCause::InvestigationAllowanceExhausted)
		);
		let id = before.pending.as_ref().unwrap().request;
		let auth = crate::authorization::Authorization {
			pool: fed.store.pool.clone(),
		};
		let node = crate::tenant_roots::default_node(&fed.store, "acme").await;
		let agent = aidash_domain::qualified_agent(&node, "worker", "1.0.0");
		let token = test_root(async |outside| {
			auth.issue_credential(outside, "acme", &agent, 3600, "deployment_administrator")
				.await
		})
		.await
		.unwrap()
		.token;
		let crate::authorization::identity::Actor::Subject(machine) =
			test_root(async |outside| auth.authenticate(outside, &token).await)
				.await
				.unwrap()
		else {
			panic!("expected agent credential")
		};
		let invalid = rooted(async |outside| {
			crate::authorization::interaction::answer(
				outside,
				&restarted,
				&machine,
				id,
				json!({"approved":true}),
			)
			.await
		})
		.await;
		assert!(matches!(
			invalid,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed
			))
		));
		evaluate().await;
		assert_eq!(stub.0.load(Ordering::SeqCst), 1, "waiting for a person");
		assert_eq!(before, read_checkpoint().await);
		let answer = rooted(async |outside| {
			crate::authorization::interaction::answer(
				outside,
				&restarted,
				&person,
				id,
				json!({"approved": approved}),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(answer.answered_by.as_deref(), Some("alice"));
		assert!(answer.prompt.contains(if timed {
			"1 of 2 dispatches and 10000 of 10000"
		} else {
			"1 of 1 dispatches"
		}));
		evaluate().await;
		let after = read_checkpoint().await;
		assert_eq!(after.id, before.id);
		assert!(after.answered.contains(&id));
		assert!(after.pending.is_none());
		assert!(after.observations.starts_with(&before.observations));
		if !approved {
			evaluate().await;
			assert_eq!(read_checkpoint().await.observations, before.observations);
			assert!(after.incomplete);
			assert_eq!(after.spent, 1);
			assert_eq!(stub.0.load(Ordering::SeqCst), 1);
			assert!(only_request(&fed.store, &scope, first).await.is_none());
			return;
		}
		assert_eq!(after.allowance.dispatches, 2);
	}
	for _ in 0..2 {
		evaluate().await;
	}
	assert_eq!(stub.0.load(Ordering::SeqCst), 2);
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let attempts = durable_judge_attempts(&mut *tx, &candidate, creator)
		.await
		.unwrap();
	assert_eq!(attempts.len(), 2);
	assert_ne!(attempts[0].attempt_id, attempts[1].attempt_id);
	let saved = candidate.checkpoint(&mut *tx).await.unwrap().unwrap();
	assert_eq!(saved.state.activity().costs, vec![Some(17), Some(17)]);
	assert_eq!(saved.state.observations.len(), 1 + usize::from(timed));
	assert_eq!(saved.state.turn, 1);
	let observed = saved.state.observations.last().unwrap();
	assert_eq!(observed.source_run, Some(reader.id));
	assert_eq!(observed.operation, "journal_read");
	assert!(
		!json!(saved.state.activity())
			.to_string()
			.contains("synthetic reader observation")
	);
	assert!(
		!saved
			.state
			.report()
			.to_string()
			.contains("synthetic reader observation")
	);
	assert!(saved.state.calls.is_empty());
	if timed {
		assert_eq!(
			saved.state.observations[0].result["refused"],
			"checkpointed once"
		);
		assert_eq!(saved.state.observations[1].ordinal, 1);
	}
	tx.rollback().await.unwrap();
	let request = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(request.is_paid && request.applied && !request.failed);
}

/// The Message of a Participant reaches its item alone, so the creator's Run
/// never receives a file attached to it. The judge misses that file and still
/// gets everything else the Participant left (#2254).
#[rstest::rstest]
#[tokio::test]
async fn a_file_the_creator_never_received_hides_nothing_else_from_the_judge(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::workspaces::models::{Message, NewMessage, Publisher};

	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	access.finish(Ok(())).await.unwrap();
	let layer = ReaderLayer::bind(&fed, &scope, card, creator, first, &mut saved).await;
	let source = layer.candidate.exec.participants["reader"]
		.source()
		.unwrap();
	let run = rooted(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await;
		let run = fed.store.run(outside, &scope, source.run).await.unwrap();
		fed.store
			.record_outside_version(
				outside,
				&scope,
				&run,
				&format!("{}:0:0", run.id),
				&aidash_domain::deliverable::OutsideVersion {
					system: "github".into(),
					item: "reader-pr".into(),
					version: "1".into(),
					url: None,
				},
			)
			.await
			.unwrap();
		run
	})
	.await;
	let judged = async || {
		rooted(async |outside| {
			evidence::collect(outside, &layer.fed, &scope, &layer.candidate, false).await
		})
		.await
		.unwrap()
		.data
	};
	let before = judged().await;
	let kept = &before["aidash_deliverable_record"]["outside_versions"][0];
	assert_eq!(kept["participant"], "reader");
	assert_eq!(kept["item"], "reader-pr");

	let sender = run.executor_subject(fed.store.deployment.as_str());
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	let message = Message::publish_message(
		&mut *tx,
		NewMessage {
			thread: run.thread_id,
			sender: &sender,
			content: "attached",
			key: None,
			publisher: Publisher::Run(run.id),
			cause: None,
		},
		aidash_domain::provenance::Audience::Item(first),
	)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("channel_attachments"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"message_id",
					"uploaded_by",
					"idempotency_key",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"content",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(Uuid::new_v4()),
				Expr::value("acme"),
				Expr::value(message.thread_id),
				Expr::value(message.id),
				Expr::value(sender),
				Expr::value(Uuid::new_v4()),
				Expr::value("result.json"),
				Expr::value("application/json"),
				Expr::value("a".repeat(64)),
				Expr::value(2_i64),
				Expr::value("{}"),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let after = judged().await;
	assert_eq!(
		after["aidash_deliverable_record"],
		before["aidash_deliverable_record"]
	);
	let omitted = |data: &Value| data["aidash_item_evidence"]["omitted"].as_u64().unwrap();
	assert_eq!(omitted(&after), omitted(&before) + 1);
}

/// A Participant without a Run here, such as one on another Deployment, leaves
/// nothing to read. The judge gets the item without it (#2254).
#[rstest::rstest]
#[tokio::test]
async fn a_participant_without_a_run_is_left_out_of_the_evidence(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	access.finish(Ok(())).await.unwrap();
	let task = seed_reader_task(&fed, &scope, card, first).await;
	let candidate = bind_reader(&fed, &scope, card, creator, (task.id, None), &mut saved).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, false).await)
			.await
			.unwrap();
	assert_eq!(snapshot.data["goal"], "Verify output.");
	assert_eq!(snapshot.data["aidash_item_evidence"]["omitted"], 1);
}

/// A file the reader named but does not have is one more observation. The judge
/// still decides, and the host spends no correction round on it (ADR 0274).
#[rstest::rstest]
#[tokio::test]
async fn a_missing_file_is_left_to_the_judge(#[future] database: DatabaseFixture) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Produce missing.txt")).await;
	seed_creator_stint(&mut access, creator).await;
	access.finish(Ok(())).await.unwrap();
	let layer = ReaderLayer::bind(&fed, &scope, card, creator, first, &mut saved).await;
	layer.read_back(&scope, "missing.txt").await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &layer.fed, &scope, &layer.candidate, true, true).await
	})
	.await;
	let stub = Arc::new(Stub(AtomicUsize::new(0)));
	rooted(async |outside| {
		drive_settlement_with_provider(outside, &layer.fed, &scope, card, false, None, &|_| {
			Ok(stub.clone())
		})
		.await
	})
	.await
	.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);
	assert_eq!(
		first_execution(&fed.store, &scope, card)
			.await
			.judge_not_yet_attempts,
		0
	);
	assert_eq!(
		test_root(async |outside| fed.store.task(outside, &scope, first).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Completed
	);
}

/// "Met" ends every seat of the item, also one whose Run has not begun: a file that
/// comes back or a note wakes a seat with a new Run, and the judge may decide before
/// that Run takes its first step.
#[rstest::rstest]
#[case::started(Seat::Started, TaskStatus::Completed)]
#[case::claimed(Seat::Claimed, TaskStatus::Completed)]
#[case::unclaimed(Seat::Unclaimed, TaskStatus::Abandoned)]
#[tokio::test]
async fn a_met_verdict_ends_every_seat_of_the_item(
	#[future] database: DatabaseFixture,
	#[case] seat: Seat,
	#[case] ended: TaskStatus,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		mut access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	seed_creator_stint(&mut access, creator).await;
	access.finish(Ok(())).await.unwrap();
	let candidate =
		bind_reader_participant(&fed, &scope, card, creator, first, &mut saved, seat).await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, true).await)
			.await
			.unwrap();
	let met = RecordedOutcome::Verdict(Judgment {
		verdict: Verdict::Met,
		reason: "Verified.".into(),
		unmet_criterion: None,
		correction: None,
	});
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	candidate.fence(&mut *tx, Dispatch::Started).await.unwrap();
	record_outcome_in_tx(&mut *tx, &candidate, &snapshot, &met, None, false)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();

	let used = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(used.is_paid && used.applied && !used.failed);
	let reader = &candidate.exec.participants["reader"];
	let (item, reader_task) = test_root(async |outside| {
		let item = fed.store.task(outside, &scope, first).await.unwrap();
		let reader = fed.store.task(outside, &scope, reader.task).await.unwrap();
		(item, reader)
	})
	.await;
	assert_eq!(item.status, TaskStatus::Completed);
	assert_eq!(reader_task.status, ended);
	if let Some(run) = reader.run {
		let run = test_root(async |outside| fed.store.run(outside, &scope, run).await)
			.await
			.unwrap();
		assert_eq!(run.control, crate::domain::RunControl::Cancelled);
	}
}

/// The Card Writer never waits for the creator's Run, which its own worker
/// holds from time to time. It refuses at once, tries again within its turn,
/// and applies the paid judgment unchanged.
#[rstest::rstest]
#[tokio::test]
async fn a_busy_creator_run_delays_a_paid_judgment_without_losing_it(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let JudgePair {
		fed,
		scope,
		card,
		creator,
		first,
		access,
		mut saved,
		..
	} = judge_pair(&database, Some("Verify output.")).await;
	access.finish(Ok(())).await.unwrap();
	let candidate = bind_reader_participant(
		&fed,
		&scope,
		card,
		creator,
		first,
		&mut saved,
		Seat::Started,
	)
	.await;
	test_root(async |outside| {
		insert_active_subnode(outside, &fed.store, &scope, card, creator).await
	})
	.await;
	let snapshot =
		rooted(async |outside| evidence::collect(outside, &fed, &scope, &candidate, true).await)
			.await
			.unwrap();
	let not_yet = RecordedOutcome::Verdict(Judgment {
		verdict: Verdict::NotYet,
		reason: "Retry verification.".into(),
		unmet_criterion: Some("Complete verification".into()),
		correction: Some("Re-verify output".into()),
	});
	let mut tx = fed.store.pool.begin(&scope).await.unwrap();
	candidate.fence(&mut *tx, Dispatch::Started).await.unwrap();
	record_outcome_in_tx(&mut *tx, &candidate, &snapshot, &not_yet, None, false)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let holder = lock_creator_run_nowait(&fed.store, &scope, creator).await;
	let release = tokio::spawn({
		let (store, scope) = (fed.store.clone(), scope.clone());
		async move {
			let refused = tokio::time::timeout(Duration::from_secs(20), async {
				loop {
					let request = only_request(&store, &scope, first).await.unwrap();
					if request.attempts > 0 {
						break request;
					}
					tokio::time::sleep(Duration::from_millis(20)).await;
				}
			})
			.await;
			holder.rollback().await.unwrap();
			refused.expect("the Card Writer refuses a busy creator Run")
		}
	});
	rooted(async |outside| {
		crate::apps::execution::repositories::settle::drain_all(outside, &fed, &scope, card).await
	})
	.await
	.unwrap();
	let refused = release.await.unwrap();
	assert!(!refused.applied && !refused.failed);

	let used = only_request(&fed.store, &scope, first).await.unwrap();
	assert!(used.is_paid && used.applied && !used.failed);
	let exec = first_execution(&fed.store, &scope, card).await;
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_not_yet_attempts, 1);
	assert_eq!(exec.phase, ItemPhase::Running);
}
