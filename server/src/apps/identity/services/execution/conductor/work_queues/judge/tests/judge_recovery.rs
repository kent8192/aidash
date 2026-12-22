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
	let mut head = begin_apart(&fed.store, &scope).await;
	assert!(CardHead::lock(&mut *head, card).await.unwrap());
	let mut thread = begin_apart(&fed.store, &scope).await;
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
	let restarted = judge_test_federation(fed.store.clone());
	rooted(async |outside| {
		release_unpaid_judge_lease(outside, &restarted, &scope, &candidate, true, true).await
	})
	.await;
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
	let outcome =
		rooted(async |outside| judge_item(outside, &restarted, &scope, &replay, false).await).await;
	assert!(matches!(outcome, Ok((Decision::Verdict(_), _))));
	rooted(async |outside| {
		settle_candidate(outside, &restarted, &scope, &replay, outcome, false).await
	})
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
	command::run_matches(store, &matches, now).await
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
	let claimed = store
		.claim(scope, t1.id, t1.revision, "alice", agent)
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
					document: doc,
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
	sync_queue(&mut saved, "pages").unwrap();
	insert_conductor_stint(access.tx.native_mut(), creator_run.id).await;
	let candidate =
		reserve_first_judge_candidate(card.id, creator_run.id, &mut access, &mut saved).await;
	access.finish(Ok(())).await.unwrap();
	insert_active_subnode(store, scope, card.id, creator_run.id).await;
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
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let auth = crate::authorization::Authorization {
		pool: fed.store.pool.clone(),
	};
	let operator_token = auth
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap()
		.token;
	let node = crate::tenant_roots::default_node(&fed.store, "acme").await;
	let agent_subject = aidash_domain::qualified_agent(&node, "worker", "1.0.0");
	let agent_token = auth
		.issue_credential("acme", &agent_subject, 3600, "deployment_administrator")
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
	let restarted = judge_test_federation(fed.store.clone());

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
	rooted(async |outside| {
		settle_candidate(
			outside,
			&restarted,
			&scope,
			&sibling,
			sibling_outcome,
			false,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(stub.0.load(Ordering::SeqCst), 1);

	let attempt_id_str = judge_attempt_identity(&candidate, 0).1.to_string();
	let gen_str = candidate.exec.judge_generation.to_string();

	// An Agent subject credential is strictly refused (never accepts an agent-authored verdict).
	let agent_err = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&agent_token,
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
			"reconcile",
			"--request-digest",
			&request_digest,
			"--evidence-ref",
			"provider-req-001",
			"--fingerprint",
			&snapshot.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Agent attempt must be rejected.",
		],
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(matches!(agent_err, Error::Forbidden), "{agent_err:?}");

	// Untrusted/mismatched durable request_digest is refused.
	let bad_digest_err = run_recovery_cli(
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
			"reconcile",
			"--request-digest",
			"sha256:wrong",
			"--evidence-ref",
			"provider-req-001",
			"--fingerprint",
			&snapshot.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Mismatched digest must fail.",
		],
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
			"reconcile",
			"--request-digest",
			&request_digest,
			"--evidence-ref",
			"provider-req-001",
			"--fingerprint",
			&snapshot.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Reconciled from provider record.",
		],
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
	rooted(async |outside| {
		settle_candidate(outside, &restarted, &scope, &replay, outcome, false).await
	})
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
	insert_active_subnode(&fed.store, &scope, card_a, creator_a).await;

	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = fed.registry.get(&acme, "worker", "1.0.0").await.unwrap();
	let (card_b, creator_b, _, candidate_b) =
		seed_sibling_card_ready_for_judgment(&fed, &scope, &identity, &agent, goal).await;
	assert_ne!(card_a, card_b);

	let operator_token = crate::authorization::Authorization {
		pool: fed.store.pool.clone(),
	}
	.issue_credential("acme", "alice", 3600, "deployment_administrator")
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
	let restarted = judge_test_federation(fed.store.clone());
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
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&operator_token,
			"--card",
			&card_b_str,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			&gen_a,
			"--attempt-id",
			&attempt_a,
			"--action",
			"reconcile",
			"--request-digest",
			&digest_a,
			"--evidence-ref",
			"provider-req-a",
			"--fingerprint",
			&snap_a.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Cross-card attempt must fail.",
		],
		expired_now,
	)
	.await
	.unwrap_err();
	assert!(matches!(cross_err, Error::Conflict(_)), "{cross_err:?}");

	// Reconcile ONLY card_a via the real operator CLI entry.
	let resolved = run_recovery_cli(
		&restarted.store,
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			&gen_a,
			"--attempt-id",
			&attempt_a,
			"--action",
			"reconcile",
			"--request-digest",
			&digest_a,
			"--evidence-ref",
			"provider-req-a",
			"--fingerprint",
			&snap_a.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Reconciled card_a only.",
		],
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
	rooted(async |outside| {
		settle_candidate(outside, &restarted, &scope, &replay_a, outcome_a, false).await
	})
	.await
	.unwrap();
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
	insert_active_subnode(&fed.store, &scope, card, creator).await;

	let operator_token = crate::authorization::Authorization {
		pool: fed.store.pool.clone(),
	}
	.issue_credential("acme", "alice", 3600, "deployment_administrator")
	.await
	.unwrap()
	.token;

	let restarted = judge_test_federation(fed.store.clone());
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
	insert_active_subnode(&fed.store, &scope, card_a, creator_a).await;

	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = fed.registry.get(&acme, "worker", "1.0.0").await.unwrap();
	let (card_b, creator_b, _, candidate_b) =
		seed_sibling_card_ready_for_judgment(&fed, &scope, &identity, &agent, goal).await;

	let operator_token = crate::authorization::Authorization {
		pool: fed.store.pool.clone(),
	}
	.issue_credential("acme", "alice", 3600, "deployment_administrator")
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
	let restarted = judge_test_federation(fed.store.clone());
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
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			&gen_a,
			"--attempt-id",
			&attempt_0_str,
			"--action",
			"reconcile",
			"--request-digest",
			&digest_1,
			"--evidence-ref",
			"provider-req-attempt-0",
			"--fingerprint",
			&snap_a.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Attempt 0 evidence cannot clear attempt 1.",
		],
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
		&[
			"judge-dispatch-recovery",
			"resolve",
			"--token",
			&operator_token,
			"--card",
			&card_a_str,
			"--queue",
			"pages",
			"--item",
			"p1",
			"--attempt",
			"1",
			"--generation",
			&gen_a,
			"--attempt-id",
			&attempt_1_str,
			"--action",
			"reconcile",
			"--request-digest",
			&digest_1,
			"--evidence-ref",
			"provider-req-attempt-1",
			"--fingerprint",
			&snap_a.fingerprint,
			"--verdict",
			"met",
			"--reason",
			"Reconciled from parse-retry attempt 1.",
		],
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
	rooted(async |outside| {
		settle_candidate(outside, &restarted, &scope, &replay_a, outcome_a, false).await
	})
	.await
	.unwrap();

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
