//! Repository tests verify the real Delivery savepoint, rather than a Usage-only mock.
use super::super::fixture::*;
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::knowledge::services::native_memory as memory;
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::QueryStatementBuilder;
use rstest::rstest;
use serde_json::json;

async fn run(store: &Store, bank: &Bank) -> Uuid {
	let task = store
		.create_task(
			&TEST_FIXTURE,
			bank.thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Local Delivery".into(),
				description: "Native Usage".into(),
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
	let id = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	for (table, columns, values) in [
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
				Expr::value(id),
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
				Expr::value(id),
				Expr::value(bank.participant.unwrap()),
				Expr::value(1_i64),
				Expr::value(aidash_domain::registry::bindings::memory_defaults::MEMORY_ID),
				Expr::value(aidash_domain::registry::bindings::memory_defaults::VERSION),
				Expr::value("acme"),
			],
		),
	] {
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
	id
}
async fn deliveries(store: &Store, id: Uuid) -> Option<i64> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("deliveries"))
			.from(Alias::new("memory_unit_retention"))
			.and_where(Expr::col("unit_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
}

async fn competing_receipt_request(
	lease: &mut Lease<'_>,
	request: &memory::Operation,
	kind: &str,
	bounds: &Bounds,
	provenance: &Evidence,
) -> Result<memory::Outcome> {
	let memory::Action::Pin { id } = request.action else {
		unreachable!()
	};
	if kind == "mutation" {
		let mut correction = mutation(
			&request.bank,
			Change::Correct {
				id,
				expected_revision: 1,
				content: Content {
					evidence: vec![provenance.clone()],
					..content("Competing mutation must roll back on a receipt conflict")
				},
			},
		);
		correction.operation_id = request.operation_id;
		return repository::mutate(lease, &correction, bounds)
			.await
			.map(memory::Outcome::Units);
	}
	assert_eq!(kind, "control");
	let digest =
		aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(request).unwrap());
	super::control(
		lease,
		&request.bank,
		id,
		Some(true),
		request.operation_id,
		&digest,
	)
	.await
	.map(|unit| memory::Outcome::Units(vec![unit]))
}

#[rstest]
#[case("control", "control", true)]
#[case("control", "mutation", true)]
#[case("mutation", "control", true)]
#[case("mutation", "mutation", true)]
#[case("control", "control", false)]
#[case("control", "mutation", false)]
#[tokio::test]
async fn concurrent_receipt_writers_respect_the_winning_transaction_and_rollback_losing_effects(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] winner_kind: &'static str,
	#[case] contender_kind: &'static str,
	#[case] commit_winner: bool,
) {
	use reinhardt::query::SimpleExpr;
	use reinhardt::query::prelude::IntoIden;
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds.clone()).await;
	let other = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			"deployment_administrator",
			"Other",
		)
		.await
		.unwrap();
	let admin = administrator(&store).await;
	let index = crate::database::run_owner(crate::database::run_root(async |outside| {
		let index = crate::semantic::service::get_index(outside, &store, &admin, thread)
			.await
			.unwrap();
		crate::semantic::service::configure(
			outside,
			&store,
			&admin,
			other.id,
			crate::semantic::ConfigureIndex {
				expected_revision: 0,
				acknowledge_memory_embeddings: false,
				spec: serde_json::from_value(index.spec.clone()).unwrap(),
			},
		)
		.await
		.unwrap();
		index
	}))
	.await;
	let _ = index;
	let operation_id = Uuid::now_v7();
	let mut requests = Vec::new();
	let mut provenance = Vec::new();
	for thread in [thread, other.id] {
		let admin = administrator(&store).await;
		let bank = crate::database::run_owner(crate::database::run_root(async |outside| {
			memory::create_participant(
				outside,
				&store,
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
		.bank;
		let id = Uuid::now_v7();
		// Built-in Memory admits a fact only with Journal provenance.
		let journal = journal_range(&store, run(&store, &bank).await).await;
		crate::database::run_owner(crate::database::run_root(async |outside| {
			memory::mutate(
				outside,
				&store,
				&admin,
				mutation(
					&bank,
					Change::Add {
						id,
						content: Content {
							evidence: vec![journal.clone()],
							..content("Concurrent receipt reservation")
						},
					},
				),
			)
			.await
		}))
		.await
		.unwrap();
		provenance.push(journal);
		requests.push(memory::Operation {
			operation_id,
			provider: builtin_memory(),
			bank,
			action: memory::Action::Pin { id },
		});
	}
	let memory::Action::Pin { id: losing_id } = requests[1].action else {
		unreachable!()
	};
	let retention = || {
		Query::select()
			.columns(["pinned", "reactivated_at"].map(Alias::new))
			.from(Alias::new("memory_unit_retention"))
			.and_where(Expr::col("unit_id").eq(Expr::value(losing_id)))
			.to_string(PostgresQueryBuilder)
	};
	let before: Option<(bool, Option<DateTime<Utc>>)> = native::query_as(&retention())
		.columns(&["pinned", "reactivated_at"])
		.fetch_optional(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert!(before.is_none());
	let projection = || {
		Query::select()
			.columns(["revision", "point_id"].map(Alias::new))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(losing_id)))
			.to_string(PostgresQueryBuilder)
	};
	let projected_before: (i64, Uuid) = native::query_as(&projection())
		.columns(&["revision", "point_id"])
		.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	let (unit_before, bank_before, losing_bank) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |baseline| {
				let unit_before = units::load(baseline, losing_id, false)
					.await
					.unwrap()
					.unwrap();
				let losing_bank = repository::bank_id(baseline, &requests[1].bank, false)
					.await
					.unwrap()
					.unwrap();
				let bank_before: i64 = native::query_scalar(
					&Query::select()
						.column(Alias::new("revision"))
						.from(Alias::new("memory_banks"))
						.and_where(Expr::col("id").eq(Expr::value(losing_bank)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **baseline.tx())
				.await
				.unwrap();
				Ok((unit_before, bank_before, losing_bank))
			})
			.await
			.unwrap()
		}))
		.await;
	let bank_revision = || {
		Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("id").eq(Expr::value(losing_bank)))
			.to_string(PostgresQueryBuilder)
	};
	let (winner_ready_tx, winner_ready_rx) = tokio::sync::oneshot::channel();
	let (winner_go_tx, winner_go_rx) = tokio::sync::oneshot::channel();
	let winner_store = store.clone();
	let winner_request = requests[0].clone();
	let winner_bounds = bounds.clone();
	let winner_provenance = provenance[0].clone();
	let winner_task = tokio::spawn(async move {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &winner_store, &TEST_FIXTURE, async |winner| {
				competing_receipt_request(
					winner,
					&winner_request,
					winner_kind,
					&winner_bounds,
					&winner_provenance,
				)
				.await
				.unwrap();
				winner_ready_tx.send(()).unwrap();
				winner_go_rx.await.unwrap();
				if commit_winner {
					Ok(())
				} else {
					Err(Error::Conflict("abandoned control".into()))
				}
			})
			.await
		}))
		.await
	});
	winner_ready_rx.await.unwrap();
	let (send, receive) = tokio::sync::oneshot::channel();
	let contender_store = store.clone();
	let contender_request = requests[1].clone();
	let contender_bounds = bounds.clone();
	let contender_provenance = provenance[1].clone();
	let contender = tokio::spawn(async move {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &contender_store, &TEST_FIXTURE, async |lease| {
				let pid: i32 = native::query_scalar(
					&Query::select()
						.expr(SimpleExpr::FunctionCall(
							Alias::new("pg_backend_pid").into_iden(),
							vec![],
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **lease.tx())
				.await
				.unwrap();
				send.send(pid).unwrap();
				competing_receipt_request(
					lease,
					&contender_request,
					contender_kind,
					&contender_bounds,
					&contender_provenance,
				)
				.await
			})
			.await
		}))
		.await
	});
	let release = async {
		let pid = receive.await.unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(30), async {
			loop {
				let row = native::query(
					&Query::select()
						.columns(["wait_event_type", "query"].map(Alias::new))
						.from(Alias::new("pg_stat_activity"))
						.and_where(Expr::col("pid").eq(pid))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
				.await
				.unwrap();
				if row
					.try_get::<Option<String>>("wait_event_type")
					.unwrap()
					.as_deref() == Some("Lock")
					&& row
						.try_get::<String>("query")
						.unwrap()
						.contains("INSERT INTO \"memory_receipts\"")
				{
					break;
				}
				tokio::time::sleep(std::time::Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("contender must pass the empty receipt read and wait on the reservation");
		winner_go_tx.send(()).unwrap();
		let winner_result = winner_task.await.unwrap();
		if commit_winner {
			winner_result.unwrap();
		} else {
			assert!(matches!(winner_result, Err(Error::Conflict(_))));
		}
	};
	let (result, ()) = tokio::join!(contender, release);
	let result = result.unwrap();
	let after: Option<(bool, Option<DateTime<Utc>>)> = native::query_as(&retention())
		.columns(&["pinned", "reactivated_at"])
		.fetch_optional(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	let projected_after: (i64, Uuid) = native::query_as(&projection())
		.columns(&["revision", "point_id"])
		.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	let (unit_after, bank_after, expected_bank, actual_bank) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
				let unit_after = units::load(lease, losing_id, false).await.unwrap().unwrap();
				let bank_after: i64 = native::query_scalar(&bank_revision())
					.scalar_one(&mut **lease.tx())
					.await
					.unwrap();
				let expected_bank =
					repository::bank_id(lease, &requests[usize::from(!commit_winner)].bank, false)
						.await
						.unwrap()
						.unwrap();
				let actual_bank: Uuid = native::query_scalar(
					&Query::select()
						.column(Alias::new("bank_id"))
						.from(Alias::new("memory_receipts"))
						.and_where(Expr::col("operation_id").eq(Expr::value(operation_id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **lease.tx())
				.await
				.unwrap();
				Ok((unit_after, bank_after, expected_bank, actual_bank))
			})
			.await
			.unwrap()
		}))
		.await;
	if commit_winner {
		assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
		assert_eq!(
			after, before,
			"a losing reservation must not change retention"
		);
		assert_eq!(
			unit_after, unit_before,
			"losing mutations must roll back canonical content"
		);
		assert_eq!(
			bank_after, bank_before,
			"losing mutations must roll back Bank revisions"
		);
		assert_eq!(
			projected_after, projected_before,
			"losing mutations must roll back projections"
		);
	} else {
		assert!(
			matches!(result, Ok(memory::Outcome::Units(_))),
			"{result:?}"
		);
		if contender_kind == "control" {
			assert!(after.is_some_and(|(pinned, anchor)| pinned && anchor.is_some()));
		} else {
			assert_eq!(contender_kind, "mutation");
			assert_eq!(projected_after.0, projected_before.0 + 1);
			assert_ne!(projected_after.1, projected_before.1);
			assert_eq!(unit_after.revision, unit_before.revision + 1);
			assert_eq!(bank_after, bank_before + 1);
		}
	}
	assert_eq!(actual_bank, expected_bank);
}

#[rstest]
#[tokio::test]
async fn local_usage_deduplicates_runs_across_revisions_and_rolls_back_with_failed_journal(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	// Delivery rechecks the Thread requester's Tenant authority.
	let (store, _, thread) = setup_endpoint_flags_with_window(
		&database,
		bounds,
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let admin = administrator(&store).await;
	let bank = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::create_participant(
			outside,
			&store,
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
	.bank;
	let id = Uuid::now_v7();
	// Built-in Memory admits a fact only with Journal provenance.
	let journal = journal_range(&store, run(&store, &bank).await).await;
	let admitted = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::mutate(
			outside,
			&store,
			&admin,
			mutation(
				&bank,
				Change::Add {
					id,
					content: Content {
						evidence: vec![journal.clone()],
						..content("Usage follows the Unit identity")
					},
				},
			),
		)
		.await
	}))
	.await
	.unwrap();
	let first = run(&store, &bank).await;
	for _ in 0..2 {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
				super::super::memory_reads::record(lease, first, &admitted).await
			})
			.await
			.unwrap();
		}))
		.await;
	}
	assert_eq!(deliveries(&store, id).await, Some(1));
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			native::query(
				&Query::update()
					.table(Alias::new("memory_unit_retention"))
					.value(
						Alias::new("dormant_policy"),
						serde_json::to_value(builtin_memory()).unwrap(),
					)
					.and_where(Expr::col("unit_id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await
			.unwrap();
			assert!(
				super::super::memory_reads::visible(lease, first)
					.await
					.unwrap()
			);
			assert_eq!(
				units::load(lease, id, false).await.unwrap().unwrap(),
				admitted[0]
			);
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;
	let corrected = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::mutate(
			outside,
			&store,
			&admin,
			mutation(
				&bank,
				Change::Correct {
					id,
					expected_revision: 1,
					content: Content {
						evidence: vec![journal.clone()],
						..content("Same Unit next revision")
					},
				},
			),
		)
		.await
	}))
	.await
	.unwrap();
	// Built-in Memory keeps a Run's read of the old revision valid (#852
	// decision 8), and the same Run reading the next revision is still one
	// Delivery of the same Unit.
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			super::super::memory_reads::record(lease, first, &corrected).await
		})
		.await
		.unwrap();
	}))
	.await;
	assert_eq!(deliveries(&store, id).await, Some(1));
	let second = run(&store, &bank).await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			let bank_id = repository::bank_id(lease, &bank, false)
				.await
				.unwrap()
				.unwrap();
			super::ensure(lease, bank_id, id).await.unwrap();
			native::query(
				&Query::update()
					.table(Alias::new("memory_unit_retention"))
					.value(
						Alias::new("dormant_policy"),
						serde_json::to_value(builtin_memory()).unwrap(),
					)
					.and_where(Expr::col("unit_id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await
			.unwrap();
			super::super::memory_reads::record(lease, second, &corrected).await
		})
		.await
		.unwrap();
	}))
	.await;
	assert_eq!(deliveries(&store, id).await, Some(2));
	// Rolling back the enclosing completed-Delivery transaction rolls back Usage too.
	let third = run(&store, &bank).await;
	let _: Result<()> = crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			super::super::memory_reads::record(lease, third, &corrected)
				.await
				.unwrap();
			Err(Error::Conflict("abandoned delivery".into()))
		})
		.await
	}))
	.await;
	assert_eq!(deliveries(&store, id).await, Some(2));
}

#[rstest]
#[tokio::test]
async fn person_only_actions_reject_agent_tokens_even_with_explicit_grants_and_dormant_reads_default_deny(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let admin = administrator(&store).await;
	let bank = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::create_participant(
			outside,
			&store,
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
	.bank;
	let id = Uuid::now_v7();
	// Built-in Memory admits a fact only with Journal provenance.
	let journal = journal_range(&store, run(&store, &bank).await).await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::mutate(
			outside,
			&store,
			&admin,
			mutation(
				&bank,
				Change::Add {
					id,
					content: Content {
						evidence: vec![journal],
						..content("Person-controlled Pinning")
					},
				},
			),
		)
		.await
	}))
	.await
	.unwrap();
	let authorization = crate::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let bundle = serde_json::from_value(json!({"tenant":"acme","subjects":{"agent":{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")},"reader":{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")},"person":{"kind":"user"},"admin":{"kind":"user"}},"policies":[
        {"id":"explicit-agent","effect":"allow","subjects":{"ids":["agent"]},"actions":["*"],"resources":{"kinds":["*"]}},
        {"id":"thread-admin","effect":"allow","subjects":{"ids":["admin"]},"actions":["thread.read","thread.update","run.read","task.read","file.read","human.read","memory.read","memory.pin","memory.reactivate","registry.read"],"resources":{"kinds":["*"]}},
        {"id":"default-read","effect":"allow","subjects":{"ids":["reader","person"]},"actions":["thread.read","memory.read","memory.pin","memory.reactivate","registry.read"],"resources":{"kinds":["*"]}}
    ]})).unwrap();
	// Built-in Memory facts carry Journal provenance, so controlling one also
	// needs the authority to read the Run that recorded it.
	authorization
		.replace("acme", 1, bundle, "deployment_administrator")
		.await
		.unwrap();
	for role in ["a", "m", "e"] {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(role),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	for subject in ["agent", "reader", "person"] {
		let credential = authorization
			.issue_credential("acme", subject, 3600, "deployment_administrator")
			.await
			.unwrap();
		let actor = authorization.authenticate(&credential.token).await.unwrap();
		if subject == "agent" {
			assert!(matches!(
				memory::operate(
					&store,
					&actor,
					memory::Operation {
						operation_id: Uuid::now_v7(),
						provider: builtin_memory(),
						bank: bank.clone(),
						action: memory::Action::Dormant,
					}
				)
				.await
				.unwrap(),
				memory::Outcome::Units(_)
			));
		}
		for action in [
			memory::Action::Pin { id },
			memory::Action::Unpin { id },
			memory::Action::Reactivate { id },
		] {
			let outcome = memory::operate(
				&store,
				&actor,
				memory::Operation {
					operation_id: Uuid::now_v7(),
					provider: builtin_memory(),
					bank: bank.clone(),
					action,
				},
			)
			.await;
			assert!(
				outcome.as_ref().is_err_and(Error::is_forbidden),
				"{}",
				subject
			);
		}
		if subject == "reader" {
			for action in [
				memory::Action::Dormant,
				memory::Action::RecallIncludingDormant {
					query: RecallQuery {
						text: "fixture".into(),
						time: None,
						kinds: vec![],
						max_tokens: 8192,
					},
				},
			] {
				assert!(
					memory::operate(
						&store,
						&actor,
						memory::Operation {
							operation_id: Uuid::now_v7(),
							provider: builtin_memory(),
							bank: bank.clone(),
							action
						}
					)
					.await
					.is_err_and(|error| error.is_forbidden())
				);
			}
		}
	}
	let credential = authorization
		.issue_credential("acme", "admin", 3600, "deployment_administrator")
		.await
		.unwrap();
	let actor = authorization.authenticate(&credential.token).await.unwrap();
	for action in [
		memory::Action::Pin { id },
		memory::Action::Unpin { id },
		memory::Action::Reactivate { id },
	] {
		assert!(matches!(
			memory::operate(
				&store,
				&actor,
				memory::Operation {
					operation_id: Uuid::now_v7(),
					provider: builtin_memory(),
					bank: bank.clone(),
					action,
				}
			)
			.await
			.unwrap(),
			memory::Outcome::Units(_)
		));
	}
	// Federation's request contract has no operation/state-control extension.
	for field in ["read_dormant", "pin", "reactivate", "include_dormant"] {
		let mut request = json!({"participant": bank.participant,"expected_revision":1,"provider":builtin_memory()});
		request[field] = json!(true);
		assert!(
			serde_json::from_value::<aidash_domain::semantic::remote::NativeRequest>(request)
				.is_err()
		);
	}
}
