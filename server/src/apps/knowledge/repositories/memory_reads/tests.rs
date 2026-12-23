//! Issue #127: a failed Run read journal reports its exact cause, so a source
//! change is never reported as lost authority and lost authority never as a
//! source change.
use super::super::fixture::*;
use super::*;
use crate::apps::execution::{
	models::{HumanRequest, Invocation},
	services::states::{HumanRequestKind, InvocationStatus},
	test_database::{DatabaseFixture, database},
};
use crate::apps::knowledge::services::native_memory as memory;
use crate::authorization::{Authorization, identity::Actor};
use crate::store::Store;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::memory::*;
use reinhardt::db::orm::{Json, Model};
use rstest::rstest;
use serde_json::json;

async fn setup_recall(database: &DatabaseFixture, bounds: Bounds) -> (Store, Uuid) {
	// Read replay rechecks the Thread requester's Tenant authority.
	let (store, _, thread) = setup_endpoint_flags_with_window(
		database,
		bounds,
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	(store, thread)
}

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
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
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
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, store, actor, thread, async |lease| {
			invalidity(lease, run).await
		})
		.await
	}))
	.await
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn exact_run_filter_checks_only_the_selected_source_association(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = participant(&store, thread).await;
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

	let (matched, absent) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let matched = Lease::scoped(outside, &store, &actor, thread, async |lease| {
				has_associated_run(lease, thread, message, 1, RunAssociation::Exact(selected)).await
			})
			.await
			.unwrap();
			let absent = Lease::scoped(outside, &store, &actor, thread, async |lease| {
				has_associated_run(
					lease,
					thread,
					message,
					1,
					RunAssociation::Exact(unassociated),
				)
				.await
			})
			.await
			.unwrap();
			(matched, absent)
		}))
		.await;
	assert!(matched);
	assert!(!absent);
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
	let (store, thread) = setup_recall(&database, bounds).await;
	let bank = participant(&store, thread).await;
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
	let admin = administrator(&store).await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::mutate(
			outside,
			&store,
			&admin,
			mutation(
				&bank,
				Change::Add {
					id,
					content: original.clone(),
				},
			),
		)
		.await
	}))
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
		let admin = administrator(&store).await;
		crate::database::run_owner(crate::database::run_root(async |outside| {
			memory::mutate(outside, &store, &admin, change).await
		}))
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
			.connect_lazy("postgres://unused@127.0.0.1:1/unused")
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
) -> (Option<Failure>, Option<MemoryCause>) {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, store, actor, thread, async |lease| {
			let result = walk_invalidity(lease, run).await?;
			let cause = lease.access().and_then(|access| access.memory_cause);
			Ok((result, cause))
		})
		.await
	}))
	.await
	.unwrap()
}

async fn participant(store: &Store, thread: Uuid) -> Bank {
	let admin = administrator(store).await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::create_participant(
			outside,
			store,
			&admin,
			thread,
			memory::CreateParticipant {
				agent: reference("a"),
			},
		)
		.await
	}))
	.await
	.unwrap()
	.bank
}

// Restore facts that the manual mutation API cannot create, including old unsourced Units.
async fn restore_fact(lease: &mut Lease<'_>, bank: &Bank, evidence: Vec<Evidence>) -> Unit {
	use super::super::native_memory;
	let bank_id = native_memory::bank_id(lease, bank, true)
		.await
		.unwrap()
		.unwrap();
	let now = chrono::Utc::now();
	let unit = Unit {
		id: Uuid::now_v7(),
		bank: bank.clone(),
		revision: 1,
		content: Content {
			evidence,
			..content("Rotate the signing key every quarter.")
		},
		learned_at: now,
		updated_at: now,
		deleted: false,
		stale: false,
		deletion_marks: vec![],
	};
	native_memory::restore_body(lease, bank_id, &unit)
		.await
		.unwrap();
	unit
}

#[derive(Debug, Clone, Copy)]
enum FactSource {
	Journal,
	Deliverable,
	Human,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hidden {
	Nothing,
	SenderThread,
	Thread,
	RedactedThread,
	Input,
	Completion,
	Response,
}

async fn completion(store: &Store, run: Uuid) -> Evidence {
	use aidash_domain::deliverable::Completion;
	let task_id = store.run(&TEST_FIXTURE, run).await.unwrap().task_id;
	let task = store.task(&TEST_FIXTURE, task_id).await.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let message = crate::apps::workspaces::models::Message::insert_completion_fixture(
		&mut *tx,
		&task,
		"a",
		"done",
		Some(run),
		&Completion::new(task_id, "done", "Rotate quarterly.".into(), None),
		&store.capacity,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let text = super::super::learning::deliverable_text(&message).unwrap();
	Evidence::Deliverable {
		id: message.id,
		revision: 1,
		digest: aidash_domain::semantic::indexing::content_digest(&text),
	}
}

async fn human_answer(database: &DatabaseFixture, thread: Uuid, run_id: Uuid) -> Evidence {
	let id = Uuid::now_v7();
	let request = HumanRequest::build()
		.tenant("acme")
		.id(id)
		.thread_id(thread)
		.run(run_id)
		.kind(HumanRequestKind::Question)
		.prompt("How often?")
		.response(Some(Json(json!({"text":"Quarterly."}))))
		.request_key("rotation")
		.answered_by(Some("alice".to_owned()))
		.participant_recipient(None)
		.finish();
	HumanRequest::objects()
		.create_with_conn(&mut database.lease.handle(), &request)
		.await
		.unwrap();
	let text = json!({"kind":"human_feedback","question":"How often?","answer":"Quarterly."});
	Evidence::HumanResponse {
		id,
		run_id,
		revision: 1,
		digest: aidash_domain::semantic::indexing::content_digest(&text.to_string()),
	}
}

/// #1449: a reader that only depends on what a Run recalled judges each Built-in Memory fact by
/// its sources. The recall rule (same Agent, Tenant scope, Duty) still decides the Run's own
/// recall, so the same fact is refused to `recall` and passes the walk.
#[rstest]
#[case::same_thread(true, FactSource::Journal, Hidden::Nothing)]
#[case::hidden_sender_thread(true, FactSource::Journal, Hidden::SenderThread)]
#[case::readable_other_thread(false, FactSource::Journal, Hidden::Nothing)]
#[case::unreadable_other_thread(false, FactSource::Journal, Hidden::Thread)]
#[case::redacted_other_thread(false, FactSource::Journal, Hidden::RedactedThread)]
#[case::unreadable_journal_dependency(false, FactSource::Journal, Hidden::Input)]
#[case::deliverable(true, FactSource::Deliverable, Hidden::Nothing)]
#[case::hidden_completion(true, FactSource::Deliverable, Hidden::Completion)]
#[case::hidden_producer_input(true, FactSource::Deliverable, Hidden::Input)]
#[case::human_response(true, FactSource::Human, Hidden::Nothing)]
#[case::hidden_response(true, FactSource::Human, Hidden::Response)]
#[tokio::test]
async fn a_consumer_judges_a_recalled_fact_by_its_sources(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] same_thread: bool,
	#[case] source: FactSource,
	#[case] hidden: Hidden,
) {
	// Arrange
	let database = database.await;
	let (store, thread) = setup_recall(&database, bounds).await;
	let tenancy = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let other = store
		.create_thread(&tenancy, "alice", "Other")
		.await
		.unwrap()
		.id;
	let provider = aidash_domain::registry::bindings::memory_defaults::MEMORY_ID;
	let source_thread = if same_thread { thread } else { other };
	let source_bank = participant(&store, source_thread).await;
	let provenance = bound_run(&store, &source_bank, provider, None).await;
	let own_bank = if same_thread {
		source_bank.clone()
	} else {
		participant(&store, thread).await
	};
	let evidence = match source {
		FactSource::Journal => journal_range(&store, provenance).await,
		FactSource::Deliverable => completion(&store, provenance).await,
		FactSource::Human => human_answer(&database, source_thread, provenance).await,
	};
	let (member, actor) = if matches!(source, FactSource::Journal) {
		// Older read journals stored only the Unit ID and revision.
		let id = Uuid::now_v7();
		let admin = administrator(&store).await;
		crate::database::run_owner(crate::database::run_root(async |outside| {
			memory::mutate(
				outside,
				&store,
				&admin,
				mutation(
					&source_bank,
					Change::Add {
						id,
						content: Content {
							evidence: vec![evidence.clone()],
							..content("Rotate the signing key every quarter.")
						},
					},
				),
			)
			.await
		}))
		.await
		.unwrap();
		reader(&store, &own_bank, id, provider).await
	} else {
		let actor = subject(&store).await;
		let member = bound_run(&store, &own_bank, provider, None).await;
		let fact = crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |seed| {
				Ok(restore_fact(seed, &source_bank, vec![evidence.clone()]).await)
			})
			.await
		}))
		.await
		.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				record(lease, member, &[fact]).await
			})
			.await
		}))
		.await
		.unwrap();
		(member, actor)
	};
	if !same_thread {
		// Same-Agent recall is allowed by default (#1274). Narrow the Tenant
		// scope after recall so replay and a consumer's source check diverge.
		assert_eq!(cause(&store, &actor, thread, member).await, None);
		let mut tx = store.pool.begin(&tenancy).await.unwrap();
		super::super::sharing::set(&mut *tx, "acme", SharingScope::Thread, 0)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(
			cause(&store, &actor, thread, member).await,
			Some(Failure::Authority)
		);
	}
	// The Conductor read a member's published Message. Record the same journal
	// edges the output and read paths record, then use the handoff service.
	use crate::apps::identity::models::AuthorizationRunRead;
	let conductor = bound_run(&store, &own_bank, provider, None).await;
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	crate::apps::workspaces::models::Thread::lock_live(&mut *tx, thread)
		.await
		.unwrap();
	let message = crate::apps::workspaces::models::Message::publish_message(
		&mut *tx,
		crate::apps::workspaces::models::NewMessage {
			thread,
			sender: "member",
			content: "Work returned",
			key: None,
			publisher: crate::apps::workspaces::models::Publisher::Run(member),
			cause: None,
		},
		aidash_domain::provenance::Audience::Run(conductor),
	)
	.await
	.unwrap();
	let deliver = async |tx: &mut crate::database::native::Transaction,
	                     target_thread: Uuid,
	                     id: Uuid,
	                     producer: Option<Uuid>,
	                     run: Uuid| {
		use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};
		crate::apps::identity::services::run_inputs::publish(
			&mut **tx,
			target_thread,
			&Publication {
				content: Content::new(ContentKind::Message, id),
				producer,
				audience: Audience::Run(run),
				subnode_handoff: false,
			},
		)
		.await
		.unwrap();
	};
	deliver(&mut tx, thread, message.id, Some(member), conductor).await;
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
	deliver(&mut tx, source_thread, journal_input.id, None, provenance).await;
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
	let redact_thread = hidden == Hidden::RedactedThread;
	let denial = match hidden {
		Hidden::Nothing => None,
		Hidden::SenderThread => Some(("thread.read", "thread", thread)),
		Hidden::Thread | Hidden::RedactedThread => Some(("thread.read", "thread", other)),
		Hidden::Input => Some(("message.read", "message", journal_input.id)),
		Hidden::Completion => {
			let Evidence::Deliverable { id, .. } = evidence else {
				unreachable!()
			};
			Some(("message.read", "message", id))
		}
		Hidden::Response => {
			let Evidence::HumanResponse { id, .. } = evidence else {
				unreachable!()
			};
			Some(("human.read", "human_request", id))
		}
	};
	if let Some((action, kind, id)) = denial {
		let subjects = if redact_thread {
			json!({"any":true})
		} else {
			json!({"ids":[recipient]})
		};
		policy["policies"].as_array_mut().unwrap().push(
			json!({"id":"hide-source","effect":"deny","subjects":subjects,
			"actions":[action],"resources":{"kinds":[kind],"ids":[id]}}),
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
	assert_eq!(
		recalled,
		(
			redact_thread.then_some(Failure::Authority),
			redact_thread.then_some(MemoryCause::Thread(other)),
		)
	);

	let conductor = store.run(&tenancy, conductor).await.unwrap().metadata();
	let task = store.task(&tenancy, conductor.task_id).await.unwrap();
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, &store, &actor, thread, async |lease| {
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
			if hidden == Hidden::SenderThread {
				let Err(Error::ToolRefused(refusal)) = result else {
					panic!("expected sender Thread refusal, got {result:?}");
				};
				assert_eq!(
					*refusal,
					aidash_domain::coordination::team::TeamToolRefusal::RecipientDependencyUnreadable {
						words: "recipient b@1.0.0; the sender's Thread".into(),
					}
					.refused()
					.as_ref()
					.clone()
				);
			} else if hidden != Hidden::Nothing {
				let source = if redact_thread {
					"another Thread".to_owned()
				} else {
					format!("Thread `{source_thread}`")
				};
				let Err(Error::ToolRefused(refusal)) = result else {
					panic!("expected handoff refusal, got {result:?}");
				};
				assert_eq!(
					*refusal,
					aidash_domain::coordination::team::TeamToolRefusal::RecipientMemoryUnreadable {
						words: format!(
							"recipient b@1.0.0; member Run {member} recalled (its source: {source})"
						),
					}
					.refused()
					.as_ref()
					.clone()
				);
			} else {
				result.unwrap();
			}
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;
}

#[rstest]
#[case::at_limit(&[InvocationStatus::Completed, InvocationStatus::Completed], 3, None)]
#[case::before_run_causes(&[], 3, None)]
#[case::before_lease_split(&[InvocationStatus::Completed], 3, None)]
#[case::over_limit(&[InvocationStatus::Completed, InvocationStatus::Completed], 2, Some((Failure::Authority, MemoryCause::Bound)))]
#[case::incomplete(&[InvocationStatus::Started], 2, Some((Failure::Invalidated, MemoryCause::Unavailable)))]
#[tokio::test]
async fn run_effects_distinguish_exhausted_visits_from_incomplete_work(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] effects: &[InvocationStatus],
	#[case] budget: usize,
	#[case] expected: Option<(Failure, MemoryCause)>,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = participant(&store, thread).await;
	let actor = subject(&store).await;
	let provider = builtin_memory();
	let producer = bound_run(&store, &bank, &provider.id, None).await;
	let run = store.run(&TEST_FIXTURE, producer).await.unwrap();
	for (index, status) in effects.iter().enumerate() {
		let invocation = Invocation::build()
			.tenant("acme")
			.idempotency_key(format!("effect-{index}"))
			.run(producer)
			.tool("thread_read")
			.input(Json(json!({})))
			.status(status.clone())
			.result((*status == InvocationStatus::Completed).then(|| Json(json!({"ok": true}))))
			.replay_safe(true)
			.tenant_secret_id(None)
			.tenant_secret_version(None)
			.tenant_secret_host(None)
			.connection_id(None)
			.delivery_failures(0)
			.agent_refusal(false)
			.delivery_pending(false)
			.uncertain_reason(None)
			.created_at(chrono::Utc::now())
			.finish();
		Invocation::objects()
			.create_with_conn(&mut database.lease.handle(), &invocation)
			.await
			.unwrap();
	}
	let (fact, (failure, cause)) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let fact = Lease::scoped(outside, &store, &actor, thread, async |lease| {
				let mut encoded = serde_json::to_string(&run).unwrap();
				if effects.is_empty() || effects == [InvocationStatus::Completed] {
					encoded = encoded.replace(
						r#""lease_owner":null,"updated_at":"#,
						r#""lease_owner":null,"lease_until":null,"updated_at":"#,
					);
					assert!(encoded.contains(r#""lease_until":null"#));
				}
				if effects.is_empty() {
					encoded = encoded.replace(
						r#""causes":{"current_wait":null,"last_transient_error":null,"terminal_cause":null}"#,
						r#""error":null"#,
					);
					assert!(encoded.contains(r#""error":null,"lease_owner":null"#));
				}
				if effects.is_empty() {
					let written = units::run_proof_digest(&run).unwrap();
					// The rollback reader compares its own serialized Run byte for byte.
					assert_eq!(
						written,
						aidash_domain::semantic::indexing::content_digest(&encoded)
					);
					let mut changed = run.clone();
					changed.step += 1;
					assert!(!units::run_digest_matches(&changed, &written).unwrap());
					let mut retried = run.clone();
					retried.causes.last_transient_error =
						Some(aidash_domain::run_state::TransientError::Database);
					let previous = serde_json::to_string(&retried).unwrap().replace(
						r#""lease_owner":null,"updated_at":"#,
						r#""lease_owner":null,"lease_until":null,"updated_at":"#,
					);
					assert_eq!(
						units::run_proof_digest(&retried).unwrap(),
						aidash_domain::semantic::indexing::content_digest(&previous)
					);
					assert!(!units::run_digest_matches(&retried, &written).unwrap());
				}
				let evidence = Evidence::Run {
					id: producer,
					revision: run.revision,
					digest: aidash_domain::semantic::indexing::content_digest(&encoded),
				};
				Ok(restore_fact(lease, &bank, vec![evidence]).await)
			})
			.await
			.unwrap();
			let member = bound_run(&store, &bank, &provider.id, Some(fact.id)).await;
			let outcome = Lease::scoped(outside, &store, &actor, thread, async |lease| {
				// A nested walk inherits the remaining visits, including one for the Unit.
				lease.access().unwrap().memory_source_budget = Some(budget);
				let result = walk_invalidity(lease, member).await?;
				let cause = lease.access().unwrap().memory_cause;
				Ok((result, cause))
			})
			.await
			.unwrap();
			(fact, outcome)
		}))
		.await;
	let _ = fact;
	assert_eq!(failure, expected.map(|(failure, _)| failure));
	assert_eq!(cause, expected.map(|(_, cause)| cause));
}

#[rstest]
#[tokio::test]
async fn recorded_file_and_unsourced_support_still_require_the_bank_thread(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, thread) = setup_recall(&database, bounds).await;
	let bank = participant(&store, thread).await;
	let actor = subject(&store).await;
	let provider = builtin_memory();
	let mixed_run = bound_run(&store, &bank, &provider.id, None).await;
	let file_run = bound_run(&store, &bank, &provider.id, None).await;
	let (file, mixed, file_only) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |seed| {
				let file = Evidence::DriveFile {
					file: crate::apps::drives::repository::publish_test_file(
						seed.access().unwrap(),
					)
					.await,
				};
				let support = restore_fact(seed, &bank, vec![]).await;
				let mixed = restore_fact(seed, &bank, vec![file.clone(), support.evidence()]).await;
				let file_only = restore_fact(seed, &bank, vec![file.clone()]).await;
				Ok((file, mixed, file_only))
			})
			.await
		}))
		.await
		.unwrap();
	for (run, fact, unsourced) in [(mixed_run, mixed, true), (file_run, file_only, false)] {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				record(lease, run, &[fact]).await?;
				let rows = read_page(lease, run, None, 1).await?;
				let snapshot: ReadSources = rows[0].try_get("source_references")?;
				assert_eq!(snapshot.evidence, std::slice::from_ref(&file));
				assert_eq!(snapshot.unsourced_support, Some(unsourced));
				Ok(())
			})
			.await
		}))
		.await
		.unwrap();
	}

	assert_eq!(
		walk_cause(&store, &actor, thread, mixed_run).await,
		(None, None)
	);

	Authorization { pool: store.pool.clone() }
		.replace(
			"acme",
			2,
			serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[
				{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"hide-thread","effect":"deny","subjects":{"any":true},"actions":["thread.read"],"resources":{"kinds":["thread"],"ids":[thread]}}
			]})).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();

	assert_eq!(
		walk_cause(&store, &actor, thread, mixed_run).await,
		(Some(Failure::Authority), Some(MemoryCause::Thread(thread)))
	);
	assert_eq!(
		walk_cause(&store, &actor, thread, file_run).await,
		(None, None)
	);
}

#[test]
fn unknown_tool_effects_disqualify_otherwise_clean_memory_evidence() {
	use aidash_domain::run_state::{RunCauses, TransientError, UnrecordedCall};
	let mut causes = RunCauses {
		last_transient_error: Some(TransientError::Delivery),
		..Default::default()
	};
	assert!(units::clean_evidence(&causes));
	causes.unrecorded_calls.push(UnrecordedCall {
		tool: "workspace_write".into(),
		moved_on: false,
	});
	assert!(!units::clean_evidence(&causes));
}
/// The recheck reads the recorded Units page by page. A page must keep the rows
/// of the earlier ones in lock order, whatever order they were recorded in.
#[rstest]
#[tokio::test]
async fn a_run_that_read_more_units_than_a_page_passes_the_recheck(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, thread) = setup_recall(&database, bounds).await;
	let bank = participant(&store, thread).await;
	let actor = subject(&store).await;
	let run = bound_run(&store, &bank, &builtin_memory().id, None).await;
	let mut facts = crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, &store, &actor, thread, async |lease| {
			let mut facts = Vec::new();
			for _ in 0..5 {
				facts.push(restore_fact(lease, &bank, vec![]).await);
			}
			Ok(facts)
		})
		.await
	}))
	.await
	.unwrap();
	facts.sort_by_key(|fact| std::cmp::Reverse(fact.id));

	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, &store, &actor, thread, async |lease| {
			record(lease, run, &facts).await
		})
		.await
	}))
	.await
	.unwrap();
	assert_eq!(walk_cause(&store, &actor, thread, run).await, (None, None));
}
