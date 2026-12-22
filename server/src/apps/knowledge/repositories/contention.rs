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
use std::time::Duration;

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

#[rstest]
#[tokio::test]
async fn cached_stamp_waits_for_upgrade_without_holding_the_participant(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, _, thread) = fixture::setup_endpoint_flags_with_window(
		&database,
		fixture::bounds(),
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let actor = fixture::administrator(&store).await;
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let mut initial = Lease::begin(&store, &actor, thread).await.unwrap();
	let selection = aidash_domain::semantic::remote::NativeRequest {
		participant: participant.id,
		expected_revision: 1,
		provider: fixture::builtin_memory(),
	};
	let cached = remote_memory::bind(
		store.deployment.as_str(),
		&mut initial,
		thread,
		&selection,
		None,
	)
	.await
	.unwrap();
	initial.finish(Ok(())).await.unwrap();

	// Queue the upgrade first. A later SHARE request on the Thread waits
	// behind it, and must leave the participant available for UPDATE.
	let mut gate = Lease::within(&store, &TEST_FIXTURE).await.unwrap();
	native_memory::lock_thread(&mut gate, thread, true)
		.await
		.unwrap();
	let blocker = pid(&mut gate).await;
	let upgrade = memory::upgrade_participant(
		&store,
		&actor,
		participant.bank,
		memory::UpgradeParticipant {
			agent: fixture::reference("a"),
			expected_revision: 1,
		},
	);
	let reader = async {
		let writer = waiter(&store, blocker).await;
		let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
		let reader_pid = pid(&mut lease).await;
		let stamp = remote_memory::stamp(&store, &mut lease, &cached);
		let release = async {
			assert_eq!(waiter(&store, writer).await, reader_pid);
			let mut check = Query::select();
			check
				.column(Alias::new("id"))
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(selection.participant)));
			crate::database::lock_order::query_one(
				gate.tx().as_mut(),
				crate::database::lock_order::LockResource::MemoryParticipants,
				vec![crate::database::lock_order::LockKey::Uuid(
					selection.participant,
				)],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::Nowait),
				check,
			)
			.await
			.expect("stamp locked the participant before the Thread");
			gate.finish(Ok(())).await.unwrap();
		};
		let (result, ()) = tokio::join!(stamp, release);
		assert!(matches!(
			lease.finish(result).await,
			Err(Error::Conflict(_))
		));
	};
	let (updated, ()) = tokio::time::timeout(Duration::from_secs(25), async {
		tokio::join!(upgrade, reader)
	})
	.await
	.unwrap();
	assert_eq!(updated.unwrap().revision, 2);
}

#[rstest]
#[tokio::test]
async fn remote_memory_bind_orders_thread_before_participant_and_write_mode_avoids_upgrade(
	#[future] database: DatabaseFixture,
) {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};

	let database = database.await;
	let (store, _, thread) = fixture::setup_endpoint_flags_with_window(
		&database,
		fixture::bounds(),
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let actor = fixture::administrator(&store).await;
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let selection = aidash_domain::semantic::remote::NativeRequest {
		participant: participant.id,
		expected_revision: 1,
		provider: fixture::builtin_memory(),
	};

	let mut read_lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let bank_id = native_memory::bank_id(&mut read_lease, &participant.bank, false)
		.await
		.unwrap()
		.unwrap();
	let binding = remote_memory::bind(
		store.deployment.as_str(),
		&mut read_lease,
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
		LockResource::MemoryBankSettings,
		&LockKey::Uuid(bank_id),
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
	remote_memory::stamp(&store, &mut read_lease, &binding)
		.await
		.unwrap();
	read_lease.finish(Ok(())).await.unwrap();

	// Exclusive write binding acquires `Threads` as `NoKeyUpdate` up front so
	// `tools::mutate`'s subsequent `lock_thread(..., true)` never upgrades.
	let mut write_lease = Lease::begin(&store, &actor, thread).await.unwrap();
	remote_memory::bind_mode(
		store.deployment.as_str(),
		&mut write_lease,
		thread,
		&selection,
		None,
		true,
	)
	.await
	.unwrap();
	assert!(lock_order::is_held(
		write_lease.tx(),
		LockResource::Threads,
		&LockKey::Uuid(thread),
		LockMode::NoKeyUpdate,
	));
	native_memory::lock_thread(&mut write_lease, thread, true)
		.await
		.unwrap();
	write_lease.finish(Ok(())).await.unwrap();
}
