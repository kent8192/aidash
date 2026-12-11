//! Issue #127: a failed Run read journal reports its exact cause, so a source
//! change is never reported as lost authority and lost authority never as a
//! source change.
use super::super::fixture::*;
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::knowledge::services::native_memory as memory;
use crate::authorization::{Authorization, identity::Actor};
use crate::store::Store;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::memory::*;
use rstest::rstest;
use serde_json::json;

/// A Run of Agent `a` bound to memory `provider` that read revision 1 of
/// `unit`, and a Subject allowed everything by policy revision 1.
async fn reader(store: &Store, bank: &Bank, unit: Uuid, provider: &str) -> (Uuid, Actor) {
	let actor = subject(store).await;
	(bound_run(store, bank, provider, Some(unit)).await, actor)
}

/// A Subject allowed everything by policy revision 1.
async fn subject(store: &Store) -> Actor {
	crate::registry::Registry::new(store.pool.clone(), &store.deployment)
		.unwrap()
		.seed_system()
		.await
		.unwrap();
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let owner = aidash_domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		"a",
		"1.0.0",
	);
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	for id in ["m", "e", "a"] {
		authorization
			.set_catalog(
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			)
			.await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let credential = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	authorization.authenticate(&credential.token).await.unwrap()
}

/// A completed Run of Agent `a` bound to memory `provider` that read revision 1
/// of `read`, when given.
async fn bound_run(store: &Store, bank: &Bank, provider: &str, read: Option<Uuid>) -> Uuid {
	let task = store
		.create_task(
			&TEST_FIXTURE,
			bank.thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Reader".into(),
				description: "Read one Unit".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"deployment_administrator",
			None,
		)
		.await
		.unwrap();
	let run = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut rows = vec![
		(
			"task_executions",
			vec![
				"id",
				"task_id",
				"thread_id",
				"home_node",
				"node",
				"agent_id",
				"agent_version",
				"phase",
				"pending",
				"revision",
				"tenant",
			],
			vec![
				Expr::value(run),
				Expr::value(task.id),
				Expr::value(bank.thread),
				Expr::value(
					aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
						.to_string(),
				),
				Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
				Expr::value("a"),
				Expr::value("1.0.0"),
				Expr::value("COMPLETED"),
				Expr::value(pending),
				Expr::value(1_i64),
				Expr::value("acme"),
			],
		),
		(
			"memory_run_bindings",
			vec![
				"run_id",
				"participant_id",
				"participant_revision",
				"provider_id",
				"provider_version",
				"tenant",
			],
			vec![
				Expr::value(run),
				Expr::value(bank.participant.unwrap()),
				Expr::value(1_i64),
				Expr::value(provider),
				Expr::value("1.0.0"),
				Expr::value("acme"),
			],
		),
	];
	if let Some(unit) = read {
		rows.push((
			"memory_run_reads",
			vec!["run_id", "unit_id", "revision", "tenant"],
			vec![
				Expr::value(run),
				Expr::value(unit),
				Expr::value(1_i64),
				Expr::value("acme"),
			],
		));
	}
	for (table, columns, values) in rows {
		let mut row = Query::select();
		for value in values {
			row.expr(value);
		}
		native::query(
			&Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.into_iter().map(Alias::new))
				.from_subquery(row)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	run
}

async fn cause(store: &Store, actor: &Actor, thread: Uuid, run: Uuid) -> Option<Failure> {
	let mut lease = Lease::begin(store, actor, thread).await.unwrap();
	let result = invalidity(&mut lease, run).await;
	lease.finish(result).await.unwrap()
}

#[rstest]
#[tokio::test]
async fn exact_run_filter_checks_only_the_selected_source_association(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let actor = subject(&store).await;
	let provider = aidash_domain::registry::bindings::memory_defaults::MEMORY_ID;
	let selected = bound_run(&store, &bank, provider, None).await;
	let other = bound_run(&store, &bank, provider, None).await;
	let unassociated = bound_run(&store, &bank, provider, None).await;
	let message = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key, message_id)
		 VALUES ($1, 'acme', 'alice', 'Shared source', 'input-shared', $3),
		        ($2, 'acme', 'alice', 'Shared source', 'input-shared', $3)",
	)
	.bind(selected)
	.bind(other)
	.bind(message)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let matched = has_associated_run(
		&mut lease,
		thread,
		message,
		1,
		RunAssociation::Exact(selected),
	)
	.await;
	assert!(lease.finish(matched).await.unwrap());

	let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let absent = has_associated_run(
		&mut lease,
		thread,
		message,
		1,
		RunAssociation::Exact(unassociated),
	)
	.await;
	assert!(!lease.finish(absent).await.unwrap());
}

/// #852 decision 8: Built-in Memory evicts, corrects, deletes and reconciles its
/// Units by itself, so a Unit a Run already read changing is not a reason to stop
/// that Run. Losing the authority to read memory still is.
#[rstest]
#[case::unchanged("unchanged", None)]
#[case::correction("correction", None)]
#[case::reconciliation("reconciliation", None)]
#[case::eviction("eviction", None)]
#[case::lost_read_authority("lost_read_authority", Some(Failure::Authority))]
#[tokio::test]
async fn builtin_memory_read_journal_fails_only_on_lost_authority(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] change: &str,
	#[case] expected: Option<Failure>,
) {
	// Arrange
	let database = database.await;
	// Read replay rechecks the Thread requester's Tenant authority.
	let (store, _, thread) = setup_endpoint_flags_with_window(
		&database,
		bounds,
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let id = Uuid::now_v7();
	// Built-in Memory admits a fact only with Journal provenance.
	let provenance = bound_run(
		&store,
		&bank,
		aidash_domain::registry::bindings::memory_defaults::MEMORY_ID,
		None,
	)
	.await;
	let original = Content {
		evidence: vec![journal_range(&store, provenance).await],
		..content("Rotate the signing key every quarter.")
	};
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: original.clone(),
			},
		),
	)
	.await
	.unwrap();
	let (run, actor) = reader(
		&store,
		&bank,
		id,
		aidash_domain::registry::bindings::memory_defaults::MEMORY_ID,
	)
	.await;
	assert_eq!(cause(&store, &actor, bank.thread, run).await, None);

	// Act
	let corrected = |edit: fn(&mut Content)| {
		let mut next = original.clone();
		edit(&mut next);
		mutation(
			&bank,
			Change::Correct {
				id,
				expected_revision: 1,
				content: next,
			},
		)
	};
	let change_unit = match change {
		"unchanged" | "lost_read_authority" => None,
		"correction" => Some(corrected(|next| {
			next.text = "Rotate the signing key monthly.".into()
		})),
		"reconciliation" => Some(corrected(|next| {
			next.verification = Verification::Contradicted
		})),
		"eviction" => Some(mutation(
			&bank,
			Change::Delete {
				id,
				expected_revision: 1,
			},
		)),
		_ => unreachable!(),
	};
	if let Some(change) = change_unit {
		memory::mutate(&store, &administrator(&store).await, change)
			.await
			.unwrap();
	}
	if change == "lost_read_authority" {
		Authorization {
			pool: store.pool.clone(),
		}
		.replace(
			"acme",
			2,
			serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[
				{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"no-memory","effect":"deny","subjects":{"any":true},"actions":["memory.read"],"resources":{"kinds":["*"]}}
			]}))
			.unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	}

	// Assert
	assert_eq!(
		cause(&store, &actor, bank.thread, run).await,
		expected,
		"{change} of a built-in Unit"
	);
}

/// Issue #275: a rejected record rolls back to its savepoint, which may release
/// the locks behind catalog admissions made inside it, so the transaction's lock
/// epoch must move although this module does not import `TransactionExecutor`.
#[tokio::test]
async fn a_rejected_record_moves_the_lock_epoch_of_its_transaction() {
	// Arrange
	let probe = crate::database::native::probe::SavepointProbe::default();
	let mut tx = probe.transaction(
		sqlx::postgres::PgPoolOptions::new()
			.connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
			.unwrap()
			.into(),
	);

	// Act
	let result = record(
		&mut Lease::BorrowedWithoutSubject(&mut tx),
		Uuid::new_v4(),
		&[],
	)
	.await;

	// Assert
	assert!(result.is_err(), "the probe refuses the run read");
	assert_eq!(
		probe.statements(),
		["SAVEPOINT", "ROLLBACK TO SAVEPOINT", "RELEASE SAVEPOINT"]
	);
	assert_eq!(tx.lock_epoch(), 1);
}

/// The same memory check the read walk uses for a reader of derived content.
async fn walk_cause(
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	run: Uuid,
) -> (
	Option<Failure>,
	Option<aidash_application::ports::authorization::visibility::provenance::MemoryCause>,
) {
	let mut lease = Lease::begin(store, actor, thread).await.unwrap();
	let result = walk_invalidity(&mut lease, run).await;
	let cause = lease.access().and_then(|access| access.memory_cause);
	(lease.finish(result).await.unwrap(), cause)
}

/// #1449: a reader that only depends on what a Run recalled judges each Built-in Memory fact by
/// its sources. The recall rule (same Agent, Tenant scope, Duty) still decides the Run's own
/// recall, so the same fact is refused to `recall` and passes the walk.
#[rstest]
#[case::same_thread(true, false, false, false)]
#[case::readable_other_thread(false, false, false, false)]
#[case::unreadable_other_thread(false, true, false, false)]
#[case::redacted_other_thread(false, true, true, false)]
#[case::unreadable_journal_dependency(false, false, false, true)]
#[tokio::test]
async fn a_consumer_judges_a_recalled_fact_by_its_sources(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] same_thread: bool,
	#[case] deny_thread: bool,
	#[case] redact_thread: bool,
	#[case] deny_journal_read: bool,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let other = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			"alice",
			"Other",
		)
		.await
		.unwrap()
		.id;
	let provider = aidash_domain::registry::bindings::memory_defaults::MEMORY_ID;
	let source_thread = if same_thread { thread } else { other };
	let source_bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		source_thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let provenance = bound_run(&store, &source_bank, provider, None).await;
	let id = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&source_bank,
			Change::Add {
				id,
				content: Content {
					evidence: vec![journal_range(&store, provenance).await],
					..content("Rotate the signing key every quarter.")
				},
			},
		),
	)
	.await
	.unwrap();
	// The member Run recalled that fact while working in the first Thread.
	let own_bank = if same_thread {
		source_bank.clone()
	} else {
		memory::create_participant(
			&store,
			&administrator(&store).await,
			thread,
			memory::CreateParticipant {
				agent: reference("a"),
			},
		)
		.await
		.unwrap()
		.bank
	};
	let (member, actor) = reader(&store, &own_bank, id, provider).await;
	if !same_thread {
		assert_eq!(
			cause(&store, &actor, thread, member).await,
			Some(Failure::Authority)
		);
	}
	// The Conductor read a member's published Message. Record the same journal
	// edges the output and read paths record, then use the handoff service.
	use crate::apps::identity::models::AuthorizationRunRead;
	let conductor = bound_run(&store, &own_bank, provider, None).await;
	let tenancy = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let message = store
		.message_in(&mut tx, thread, "member", "Work returned", None)
		.await
		.unwrap();
	let output = Query::select()
		.expr(Expr::value(member))
		.expr(Expr::value(thread))
		.expr(Expr::value("message"))
		.expr(Expr::value(message.id))
		.expr(Expr::value("acme"))
		.to_owned();
	native::query(
		&Query::insert()
			.into_table(Alias::new("authorization_run_outputs"))
			.columns(
				[
					"run_id",
					"thread_id",
					"resource_kind",
					"resource_id",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(output)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	AuthorizationRunRead::record_sources(
		&mut *tx,
		conductor,
		thread,
		&[("message".into(), message.id)],
	)
	.await
	.unwrap();
	let journal_input = store
		.message_in(&mut tx, source_thread, "alice", "Request", None)
		.await
		.unwrap();
	AuthorizationRunRead::record_sources(
		&mut *tx,
		provenance,
		source_thread,
		&[("message".into(), journal_input.id)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let node = aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme");
	let recipient = aidash_domain::qualified_agent(&node, "b", "1.0.0");
	let node_name = aidash_domain::nodes::NodeName::derived("acme");
	let mut policy = json!({"tenant":"acme","subjects":{
		"alice":{"kind":"user"},(recipient.as_str()):{"kind":"agent","node":node_name}
	},"policies":[
		{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
		{"id":"private-bank","effect":"deny","subjects":{"ids":[recipient]},"actions":["memory.read"],"resources":{"kinds":["*"]}}
	]});
	let policies = policy["policies"].as_array_mut().unwrap();
	if deny_thread {
		let subjects = if redact_thread {
			json!({"any":true})
		} else {
			json!({"ids":[recipient]})
		};
		policies.push(
			json!({"id":"hide-thread","effect":"deny","subjects":subjects,
			"actions":["thread.read"],"resources":{"kinds":["thread"],"ids":[other]}}),
		);
	}
	if deny_journal_read {
		policies.push(
			json!({"id":"hide-journal-input","effect":"deny","subjects":{"ids":[recipient]},
			"actions":["message.read"],"resources":{"kinds":["message"],"ids":[journal_input.id]}}),
		);
	}
	Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		"acme",
		2,
		serde_json::from_value(policy).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let recalled = walk_cause(&store, &actor, thread, member).await;
	assert_eq!(recalled, (
		redact_thread.then_some(Failure::Authority),
		redact_thread.then_some(aidash_application::ports::authorization::visibility::provenance::MemoryCause::Thread(other)),
	));

	let conductor = store.run(&tenancy, conductor).await.unwrap().metadata();
	let task = store.task(&tenancy, conductor.task_id).await.unwrap();
	let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let access = lease.access().unwrap();
	access.read_run = Some(conductor.id);
	let result = crate::authorization::execution::conductor::require_handoff_reads(
		access,
		&conductor,
		&reference("b"),
		&node.to_string(),
		&task,
	)
	.await;
	if deny_thread || deny_journal_read {
		let source = if redact_thread {
			"another Thread".to_owned()
		} else {
			format!("Thread `{other}`")
		};
		let Err(Error::Refused(message)) = result else {
			panic!("expected handoff refusal, got {result:?}");
		};
		assert_eq!(
			message,
			format!(
				"Cannot hand work to b@1.0.0: the recipient cannot read a Built-in Memory fact that member Run `{member}` recalled (its source: {source}). This recipient can never be handed work in this Run: choose a recipient that does not refuse, or finish and report."
			)
		);
	} else {
		result.unwrap();
	}
	lease.finish(Ok(())).await.unwrap();
}
