//! What keeps a disposal pending, and what ends it, when its observer cannot
//! reach the database, loses its connection or never gets one.
use super::*;
use crate::database::{
	dispatch_provider,
	fixture::PoolFixture as _,
	native::tests::DelayProxy,
	provider_io::isolated_task_under,
	run_root,
	scope::TEST_FIXTURE,
	test_database::{DatabaseFixture, database},
	workload,
};
use aidash_application::task_group::DrainSupervisor;
use futures_util::FutureExt as _;
use reinhardt::query::{
	Expr, ExprTrait as _, IntoIden as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use rstest::rstest;
use sqlx::postgres::PgConnectOptions;
use std::panic::AssertUnwindSafe;

/// Longer than an observer waits for an answer, so a slow host does not fail it.
const LIMIT: Duration = Duration::from_secs(20);

async fn eventually(what: &str, mut reached: impl FnMut() -> bool) {
	tokio::time::timeout(LIMIT, async {
		while !reached() {
			tokio::time::sleep(Duration::from_millis(15)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{what}"));
}

async fn drained(supervisor: &DrainSupervisor, what: &str) {
	tokio::time::timeout(LIMIT, supervisor.abort_and_drain())
		.await
		.unwrap_or_else(|_| panic!("{what}"));
}

/// Open a backend and leave its disposal to the observer, as a cancelled
/// transaction does whose connection never came back to its pool. `supervisor`
/// waits for it. The observer connects with `observed`.
async fn abandon_backend(
	url: &str,
	supervisor: &DrainSupervisor,
	observed: PgConnectOptions,
) -> (sqlx::PgConnection, BackendIdentity) {
	let mut backend = sqlx::PgConnection::connect_with(&workload::options(url).unwrap())
		.await
		.unwrap();
	let mut select = Query::select();
	select_backend_identity(&mut select);
	let lookup = select.to_string(PostgresQueryBuilder);
	let row: BackendIdentityRow = sqlx::query_as(&lookup)
		.fetch_one(&mut backend)
		.await
		.unwrap();
	let identity = row.into_identity();
	let abandoned = identity.clone();
	isolated_task_under(supervisor, async move {
		drop(
			take_slot_with_probe(abandoned, Some(Arc::new(observed)))
				.expect("a supervised task holds its drain"),
		);
	})
	.await
	.unwrap();
	assert_eq!(supervisor.active_count(), 1, "the disposal is pending");
	(backend, identity)
}

/// An observer without an answer proves nothing, even once the backend is gone.
#[rstest]
#[case::while_connecting(false, "connect timed out")]
#[case::while_probing(true, "probe query timed out")]
#[tokio::test]
async fn an_unanswered_observer_keeps_the_drain_closed_until_it_gets_an_answer(
	#[case] connected: bool,
	#[case] reason: &str,
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let _serial = test_lock().await;
	let proxy = DelayProxy::start(&db.url).await;
	let observed = workload::options(&proxy.url).unwrap();
	let stats = endpoint_stats(&EndpointKey::from_options(&observed));
	let supervisor = DrainSupervisor::new(1);
	let mut silence = None;
	if !connected {
		silence = Some(proxy.pause().await);
	}
	let (backend, identity) = abandon_backend(&db.url, &supervisor, observed).await;
	if connected {
		eventually("the observer must probe", || {
			stats.batch_queries.load(Ordering::SeqCst) > 0
		})
		.await;
		silence = Some(proxy.pause().await);
	}

	// Act
	let blocker = ProbeBlocker::ProbeUnavailable(reason.to_owned());
	eventually("the observer must report why it waits", || {
		blocker_for(&identity).as_ref() == Some(&blocker)
	})
	.await;
	sqlx::Connection::close(backend).await.unwrap();
	assert_eq!(supervisor.active_count(), 1, "{reason}");
	drop(silence);

	// Assert
	drained(&supervisor, "an answered probe must open the drain").await;
	assert!(!has_identity_entry(&identity));
}

/// The observer cannot sign in, so only the pool can still confirm the disposal.
#[rstest]
#[tokio::test]
async fn an_unreachable_observer_leaves_the_confirmation_to_the_pool(
	#[future] database: DatabaseFixture,
) {
	// Arrange: an address that hangs up on everyone.
	let db = database.await;
	let _serial = test_lock().await;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let calls = Arc::new(AtomicUsize::new(0));
	let answered = calls.clone();
	let hangs_up = tokio::spawn(async move {
		while let Ok((caller, _)) = listener.accept().await {
			answered.fetch_add(1, Ordering::SeqCst);
			drop(caller);
		}
	});
	let observed = workload::options(&db.url)
		.unwrap()
		.host("127.0.0.1")
		.port(port);
	let endpoint = EndpointKey::from_options(&observed);
	let supervisor = DrainSupervisor::new(1);

	// Act
	let (backend, identity) = abandon_backend(&db.url, &supervisor, observed).await;
	sqlx::Connection::close(backend).await.unwrap();
	eventually("the observer must keep trying", || {
		calls.load(Ordering::SeqCst) >= 3
	})
	.await;

	// Assert
	assert!(
		matches!(
			blocker_for(&identity),
			Some(ProbeBlocker::ProbeUnavailable(_))
		),
		"{:?}",
		blocker_for(&identity)
	);
	assert_eq!(
		supervisor.active_count(),
		1,
		"a failed probe proves nothing"
	);
	confirm_identity(&identity);
	drained(&supervisor, "the pool's confirmation must open the drain").await;
	eventually("the observer must retire", || {
		!lock_observers().contains_key(&endpoint)
	})
	.await;
	hangs_up.abort();
}

/// A terminated observer session is no proof about the backend it watches.
#[rstest]
#[tokio::test]
async fn an_observer_that_loses_its_session_connects_again_and_keeps_watching(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let _serial = test_lock().await;
	let options = workload::options(&db.url).unwrap();
	let name = format!("observer-{}", uuid::Uuid::new_v4().simple());
	let supervisor = DrainSupervisor::new(1);
	let mut admin = sqlx::PgConnection::connect_with(&options).await.unwrap();
	let session = Query::select()
		.column("pid")
		.from("pg_stat_activity")
		.and_where(Expr::col("application_name").eq(name.as_str()))
		.to_string(PostgresQueryBuilder);
	let mut other_session = async |than: Option<i32>| -> i32 {
		tokio::time::timeout(LIMIT, async {
			loop {
				let pid: Option<i32> = sqlx::query_scalar(&session)
					.fetch_optional(&mut admin)
					.await
					.unwrap();
				match pid {
					Some(pid) if than != Some(pid) => break pid,
					_ => tokio::time::sleep(Duration::from_millis(15)).await,
				}
			}
		})
		.await
		.expect("the observer must have a session")
	};
	let (backend, identity) = abandon_backend(
		&db.url,
		&supervisor,
		options.clone().application_name(&name),
	)
	.await;
	let first = other_session(None).await;

	// Act
	let terminate = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_terminate_backend".into_iden(),
			vec![Expr::value(first).into(), Expr::value(5000_i64).into()],
		))
		.to_string(PostgresQueryBuilder);
	let mut killer = sqlx::PgConnection::connect_with(&options).await.unwrap();
	let terminated: bool = sqlx::query_scalar(&terminate)
		.fetch_one(&mut killer)
		.await
		.unwrap();
	assert!(terminated);
	other_session(Some(first)).await;

	// Assert
	assert!(has_identity_entry(&identity));
	assert_eq!(supervisor.active_count(), 1, "the backend still lives");
	sqlx::Connection::close(backend).await.unwrap();
	drained(&supervisor, "the new session must see the backend's end").await;
}

/// A disposal that the pool confirms while its observer still queues for a
/// connection must not leave the observer, or its place in the queue, behind.
#[rstest]
#[case::while_it_queues(false)]
#[case::as_its_turn_comes(true)]
#[tokio::test]
async fn an_observer_with_nothing_left_to_watch_gives_up_its_place(
	#[case] turn_comes: bool,
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let _serial = test_lock().await;
	let observed = workload::options(&db.url).unwrap();
	let endpoint = EndpointKey::from_options(&observed);
	let stats = endpoint_stats(&endpoint);
	let saturated = OBSERVER_BUDGET.wait_acquire_all_for_test().await;
	let supervisor = DrainSupervisor::new(1);
	let (backend, identity) = abandon_backend(&db.url, &supervisor, observed).await;
	eventually("the observer must queue", || {
		blocker_for(&identity) == Some(ProbeBlocker::ObserverBudgetSaturated)
	})
	.await;

	// Act
	confirm_identity(&identity);
	let saturated = if turn_comes {
		drop(saturated);
		None
	} else {
		Some(saturated)
	};
	drained(&supervisor, "the pool's confirmation must open the drain").await;
	eventually("the observer must retire", || {
		!lock_observers().contains_key(&endpoint)
	})
	.await;

	// Assert
	drop(saturated);
	assert_eq!(stats.peak_connections.load(Ordering::SeqCst), 0);
	drop(OBSERVER_BUDGET.wait_acquire_all_for_test().await);
	sqlx::Connection::close(backend).await.unwrap();
}

/// An observer that unwinds leaves its disposals to a new one.
#[rstest]
#[tokio::test]
async fn a_lost_observer_is_replaced_while_a_disposal_is_pending(
	#[future] database: DatabaseFixture,
) {
	// Arrange: an observer is registered for the endpoint and does nothing.
	let db = database.await;
	let _serial = test_lock().await;
	let observed = workload::options(&db.url).unwrap();
	let endpoint = EndpointKey::from_options(&observed);
	let stats = endpoint_stats(&endpoint);
	let observer_id = NEXT_OBSERVER_ID.fetch_add(1, Ordering::Relaxed);
	let (alive_tx, alive_rx) = tokio::sync::mpsc::channel(1);
	lock_observers().insert(
		endpoint.clone(),
		ObserverHandle {
			id: observer_id,
			wake: Arc::default(),
			alive_tx,
		},
	);
	let lost = ObserverGuard {
		endpoint: endpoint.clone(),
		observer_id,
		retired: false,
		_alive_rx: alive_rx,
	};
	let supervisor = DrainSupervisor::new(1);
	let (backend, _) = abandon_backend(&db.url, &supervisor, observed).await;
	sqlx::Connection::close(backend).await.unwrap();
	assert_eq!(stats.batch_queries.load(Ordering::SeqCst), 0);

	// Act
	drop(lost);

	// Assert
	drained(&supervisor, "the new observer must confirm the disposal").await;
	assert!(stats.batch_queries.load(Ordering::SeqCst) > 0);
}

/// `BEGIN` reached a backend that was gone. Its transaction may have been opened,
/// so the drain waits until the server no longer knows the backend.
#[rstest]
#[tokio::test]
async fn a_begin_whose_backend_is_gone_opens_the_drain_once_that_is_proven(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let _serial = test_lock().await;
	let pool = crate::database::runtime::open_for_test(
		&db.url,
		1,
		Duration::from_secs(60),
		crate::database::runtime::TestReleaseHook::default(),
	)
	.await
	.unwrap();
	let backend_pid = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_backend_pid".into_iden(),
			vec![],
		))
		.to_string(PostgresQueryBuilder);
	let mut warm = pool.begin(&TEST_FIXTURE).await.unwrap();
	let victim: i32 = crate::database::native::query_scalar(&backend_pid)
		.scalar_one(&mut *warm)
		.await
		.unwrap();
	warm.rollback().await.unwrap();
	let entered = Arc::new(tokio::sync::Notify::new());
	let proceed = Arc::new(tokio::sync::Notify::new());
	pool.pause_next_begin(crate::database::limits::TestBeginPause {
		entered: entered.clone(),
		proceed: proceed.clone(),
	});
	let supervisor = DrainSupervisor::new(1);
	let opening = pool.clone();
	let begin = isolated_task_under(&supervisor, async move {
		opening.begin(&TEST_FIXTURE).await.map(drop)
	});
	let lose_backend = async {
		entered.notified().await;
		let terminate = Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_terminate_backend".into_iden(),
				vec![Expr::value(victim).into(), Expr::value(5000_i64).into()],
			))
			.to_string(PostgresQueryBuilder);
		let mut killer = sqlx::PgConnection::connect_with(&workload::options(&db.url).unwrap())
			.await
			.unwrap();
		let terminated: bool = sqlx::query_scalar(&terminate)
			.fetch_one(&mut killer)
			.await
			.unwrap();
		assert!(terminated);
		proceed.notify_one();
	};

	// Act
	let (opened, ()) = tokio::time::timeout(LIMIT, async { tokio::join!(begin, lose_backend) })
		.await
		.expect("a lost backend must end BEGIN");

	// Assert
	let error = opened.unwrap().value.expect_err("the backend is gone");
	assert!(error.is_transient_database(), "{error:?}");
	assert!(error.is_database_unreachable(), "{error:?}");
	drained(&supervisor, "the backend's end must open the drain").await;
	assert_eq!(in_flight_count(), 0);
	let fresh = pool.begin(&TEST_FIXTURE).await.unwrap();
	fresh.rollback().await.unwrap();
}

/// The connection of an unsupervised transaction is closed without a proof that
/// its rollback happened. Nothing watches it, so only its owner stays refused.
#[tokio::test]
async fn an_unproven_rollback_refuses_its_owner_and_nobody_else() {
	// Arrange
	let _serial = test_lock().await;
	let identity = BackendIdentity {
		key: BackendKey {
			system_id: 900_010,
			backend_pid: 45,
		},
		backend_start: "2026-01-01T00:00:01.000000Z".into(),
		instance: InstanceIdentity {
			system_id: 900_010,
			postmaster_start: "2026-01-01T00:00:00.000000Z".into(),
			in_recovery: false,
			server_addr: None,
			server_port: None,
		},
	};
	let lost = identity.clone();
	let refused = crate::database::run_owner(async {
		run_root(async |outside| {
			let slot = Arc::new(Mutex::new(Some(outside.disposal_fence("lost rollback"))));
			// The end of work nested in the owner does not end the owner.
			scope(
				slot,
				run_owner(async {
					drop(take_slot_with_probe(lost, None).expect("the loan has a fence"));
				}),
			)
			.await;
		})
		.await;
		assert!(has_identity_entry(&identity), "the owner still waits");

		// Act
		await_backend_termination(&identity);

		assert!(!has_identity_entry(&identity));
		AssertUnwindSafe(run_root(async |_| {}))
			.catch_unwind()
			.await
	})
	.await;

	// Assert
	let panic = refused.expect_err("the owner's rollback is not proven");
	let message = panic
		.downcast_ref::<String>()
		.expect("a panic with a message");
	assert!(
		message.contains("unconfirmed disposal of lost rollback"),
		"{message}"
	);
	crate::database::run_owner(run_root(async |_| {})).await;
}

/// A transaction that never sent its `BEGIN` ends without a trace, and its loan
/// may open the next one.
#[tokio::test]
async fn a_disposal_confirmed_before_it_was_registered_frees_its_loan() {
	let _serial = test_lock().await;
	let backend = BackendKey {
		system_id: 900_011,
		backend_pid: 46,
	};

	let dispatched = crate::database::run_owner(run_root(async |outside| {
		let slot = Arc::new(Mutex::new(Some(outside.disposal_fence("never opened"))));
		scope(slot, async {
			let mut first = take_slot(backend).expect("the loan has a fence");
			assert!(
				take_slot(backend).is_none(),
				"one loan opens one transaction at a time"
			);
			first.confirm();
			assert!(!has_entry(backend));
			let mut next = take_slot(backend).expect("the loan is free again");
			// A late second confirmation of the first leaves the next alone.
			next.register_before_terminal();
			first.confirm();
			assert!(has_entry(backend));
			next.confirm();
		})
		.await;
		dispatch_provider(outside, async || 1_u8).await
	}))
	.await;

	assert_eq!(dispatched, 1);
	assert!(!has_entry(backend));
}
