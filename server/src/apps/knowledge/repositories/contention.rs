//! Observe a real PostgreSQL lock wait before letting the holder proceed.
use super::{access::Lease, fixture, native_memory};
use crate::{
	Error,
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::services::{native_memory as memory, remote_memory},
	},
	database::native,
	store::Store,
};
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use rstest::rstest;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

pub(super) async fn pid(lease: &mut Lease<'_>) -> i32 {
	native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				Alias::new("pg_backend_pid").into_iden(),
				vec![],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await
	.unwrap()
}

pub(super) async fn waiter(store: &Store, holder: i32) -> i32 {
	let sql = Query::select()
		.column(Alias::new("pid"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::value(holder).eq(SimpleExpr::FunctionCall(
			Alias::new("ANY").into_iden(),
			vec![SimpleExpr::FunctionCall(
				Alias::new("pg_blocking_pids").into_iden(),
				vec![Expr::col("pid").into()],
			)],
		)))
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Duration::from_secs(10), async {
		loop {
			if let Some(pid) = sqlx::query_scalar(&sql)
				.fetch_optional(store.pool.fixture_driver())
				.await
				.unwrap()
			{
				return pid;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("no PostgreSQL waiter on the held row")
}

/// The shared fixture's Agent "a" has legacy exposure. A participant that
/// supplies Remote Grant memory needs the current Internal Preinstalled tools.
async fn lookup_home(database: &DatabaseFixture) -> (Store, Uuid) {
	let (store, registry, thread) = fixture::setup_endpoint_flags_with_window(
		database,
		fixture::bounds(),
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let mut agent = fixture::entry(
		"agent",
		"researcher",
		json!({"model": fixture::reference("m"), "instructions": "Use current evidence"}),
	);
	agent.config["exposure"] = json!({"version": "deferred@1"});
	let mut restricted = agent.clone();
	restricted.id = "node-only-reader".into();
	restricted.config["bindings"] = json!([{
		"kind":"tool",
		"target":aidash_domain::registry::bindings::QualifiedRef::builtin(store.deployment.as_str(), "memory_read"),
		"narrow":{"scope":{"scope":["node"]}}
	}]);
	registry
		.register(
			&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			restricted,
		)
		.await
		.unwrap();
	registry
		.register(
			&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			agent,
		)
		.await
		.unwrap();
	(store, thread)
}

#[rstest]
#[tokio::test]
async fn home_memory_binding_requires_installed_lookup_and_rechecks_the_tenant_switch(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::models::TenantExecutionSettings;
	use reinhardt::db::orm::Model;

	let database = database.await;
	let (store, thread) = lookup_home(&database).await;
	let actor = fixture::administrator(&store).await;
	let bind = async |agent: &str| {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let participant = memory::create_participant(
				outside,
				&store,
				&actor,
				thread,
				memory::CreateParticipant {
					agent: fixture::reference(agent),
				},
			)
			.await
			.unwrap();
			let selection = aidash_domain::semantic::remote::NativeRequest {
				participant: participant.id,
				expected_revision: participant.revision,
				provider: fixture::builtin_memory(),
			};
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				remote_memory::bind(store.deployment.as_str(), lease, thread, &selection, None)
					.await
			})
			.await
		}))
		.await
	};
	assert!(matches!(bind("a").await, Err(Error::Conflict(_))));
	assert!(matches!(
		bind("node-only-reader").await,
		Err(Error::Conflict(_))
	));
	let binding = bind("researcher").await.unwrap();
	assert_eq!(binding.participant.agent, fixture::reference("researcher"));
	assert_eq!(binding.participant.provider, fixture::builtin_memory());
	assert_eq!(
		binding.write_bank().participant,
		Some(binding.selection.participant)
	);
	assert!(
		binding
			.read_banks()
			.iter()
			.any(|b| b.bank.participant.is_none())
	);

	store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			TenantExecutionSettings::objects()
				.create_with_conn(
					tx,
					&TenantExecutionSettings {
						tenant: "acme".into(),
						lease_recovery_limit: 3,
						archived_thread_retention_days: 365,
						topology_max_rounds: 32,
						disabled_preinstalled_tools: Some(json!(["aidash.memory_lookup"]).into()),
						task_pod: None,
						revision: 1,
						updated_at: chrono::Utc::now(),
						updated_by: "alice".into(),
						journal_archive: None,
						journal_archive_days: None,
					},
				)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
	let recheck = crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, &store, &actor, thread, async |lease| {
			remote_memory::stamp(&store, lease, &binding).await
		})
		.await
	}))
	.await;
	assert!(matches!(recheck, Err(Error::Conflict(_))));
	assert!(matches!(bind("researcher").await, Err(Error::Conflict(_))));
}

#[rstest]
#[tokio::test]
async fn cached_stamp_waits_for_upgrade_without_holding_the_participant(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, thread) = lookup_home(&database).await;
	let actor = fixture::administrator(&store).await;
	let (participant, cached) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let participant = memory::create_participant(
				outside,
				&store,
				&actor,
				thread,
				memory::CreateParticipant {
					agent: fixture::reference("researcher"),
				},
			)
			.await
			.unwrap();
			let selection = aidash_domain::semantic::remote::NativeRequest {
				participant: participant.id,
				expected_revision: 1,
				provider: fixture::builtin_memory(),
			};
			let cached = Lease::scoped(outside, &store, &actor, thread, async |initial| {
				remote_memory::bind(store.deployment.as_str(), initial, thread, &selection, None)
					.await
			})
			.await
			.unwrap();
			(participant, cached)
		}))
		.await;
	let selection_participant = participant.id;

	// Queue the upgrade first. A later SHARE request on the Thread waits
	// behind it, and must leave the participant available for UPDATE.
	let (blocker_tx, blocker_rx) = tokio::sync::oneshot::channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel();
	let gate_store = store.clone();
	let gate_task = tokio::spawn(async move {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped_within(outside, &gate_store, &TEST_FIXTURE, async |gate| {
				native_memory::lock_thread(gate, thread, true)
					.await
					.unwrap();
				let blocker = pid(gate).await;
				blocker_tx.send(blocker).unwrap();
				release_rx.await.unwrap();
				let mut check = Query::select();
				check
					.column(Alias::new("id"))
					.from(Alias::new("memory_participants"))
					.and_where(Expr::col("id").eq(Expr::value(selection_participant)));
				crate::database::lock_order::query_one(
					gate.tx().as_mut(),
					crate::database::lock_order::LockResource::MemoryParticipants,
					vec![crate::database::lock_order::LockKey::Uuid(
						selection_participant,
					)],
					crate::database::lock_order::LockMode::Update,
					Some(crate::database::lock_order::NonBlocking::Nowait),
					check,
				)
				.await
				.expect("stamp locked the participant before the Thread");
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;
	});
	let blocker = blocker_rx.await.unwrap();
	let upgrade_store = store.clone();
	let upgrade_actor = actor.clone();
	let upgrade_bank = participant.bank;
	let upgrade = tokio::spawn(async move {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			memory::upgrade_participant(
				outside,
				&upgrade_store,
				&upgrade_actor,
				upgrade_bank,
				memory::UpgradeParticipant {
					agent: fixture::reference("researcher"),
					expected_revision: 1,
				},
			)
			.await
		}))
		.await
	});
	let reader_store = store.clone();
	let reader_actor = actor.clone();
	let (reader_pid_tx, reader_pid_rx) = tokio::sync::oneshot::channel();
	let reader_task = tokio::spawn(async move {
		let writer = waiter(&reader_store, blocker).await;
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(
				outside,
				&reader_store,
				&reader_actor,
				thread,
				async |lease| {
					let reader_pid = pid(lease).await;
					reader_pid_tx.send((writer, reader_pid)).unwrap();
					remote_memory::stamp(&reader_store, lease, &cached).await
				},
			)
			.await
		}))
		.await
	});
	let (updated, reader_result) = tokio::time::timeout(Duration::from_secs(25), async {
		let (writer, reader_pid) = reader_pid_rx.await.unwrap();
		assert_eq!(waiter(&store, writer).await, reader_pid);
		release_tx.send(()).unwrap();
		let (gate, updated, reader_result) = tokio::join!(gate_task, upgrade, reader_task);
		gate.unwrap();
		(updated.unwrap(), reader_result.unwrap())
	})
	.await
	.unwrap();
	assert!(matches!(reader_result, Err(Error::Conflict(_))));
	assert_eq!(updated.unwrap().revision, 2);
}
#[rstest]
#[tokio::test]
async fn remote_memory_bind_orders_thread_before_bank_and_participant(
	#[future] database: DatabaseFixture,
) {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};

	let database = database.await;
	let (store, thread) = lookup_home(&database).await;
	let actor = fixture::administrator(&store).await;
	let participant = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::create_participant(
			outside,
			&store,
			&actor,
			thread,
			memory::CreateParticipant {
				agent: fixture::reference("researcher"),
			},
		)
		.await
	}))
	.await
	.unwrap();
	let selection = aidash_domain::semantic::remote::NativeRequest {
		participant: participant.id,
		expected_revision: 1,
		provider: fixture::builtin_memory(),
	};

	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped(outside, &store, &actor, thread, async |read_lease| {
			let bank_id = native_memory::bank_id(read_lease, &participant.bank, false)
				.await
				.unwrap()
				.unwrap();
			let binding = remote_memory::bind(
				store.deployment.as_str(),
				read_lease,
				thread,
				&selection,
				None,
			)
			.await
			.unwrap();
			assert!(lock_order::is_held(
				read_lease.tx(),
				LockResource::Threads,
				&LockKey::Uuid(thread),
				LockMode::Share,
			));
			assert!(lock_order::is_held(
				read_lease.tx(),
				LockResource::AuthorizationThreads,
				&LockKey::Uuid(thread),
				LockMode::Share,
			));
			assert!(lock_order::is_held(
				read_lease.tx(),
				LockResource::MemoryBanks,
				&LockKey::Uuid(bank_id),
				LockMode::Share,
			));
			assert!(lock_order::is_held(
				read_lease.tx(),
				LockResource::MemoryParticipants,
				&LockKey::Uuid(participant.id),
				LockMode::Share,
			));
			// `stamp` re-validates banks after participant; with banks pre-locked in
			// `bind`, it must succeed without triggering a rank inversion.
			remote_memory::stamp(&store, read_lease, &binding)
				.await
				.unwrap();
			Ok(())
		})
		.await
	}))
	.await
	.unwrap();
}
