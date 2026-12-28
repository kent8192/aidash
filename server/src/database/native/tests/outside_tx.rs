use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::{dispatch_provider, provider_io::open, run_owner, run_root};
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query as Statement,
	QueryStatementBuilder,
};

fn lock_label() -> String {
	Statement::select()
		.column("label")
		.from("nodes")
		.and_where(Expr::col("tenant").eq("boundary"))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder)
}

async fn write(tx: &mut Transaction, label: &str) -> Result<()> {
	let sql = Statement::update()
		.table(Alias::new("nodes"))
		.value("label", label.to_owned())
		.and_where(Expr::col("tenant").eq("boundary"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(query(&sql).execute(&mut **tx).await?.rows_affected(), 1);
	Ok(())
}

#[rstest]
#[tokio::test]
async fn locks_end_before_provider_dispatch(#[future] database: DatabaseFixture) {
	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	db.tenant("boundary").await;
	let pool = db.pool().await;
	let observer = db.pool().await;
	let lock = lock_label();
	// The fixture provider uses its own connection and must acquire the
	// very same lock before it can reply to the request.
	let (request, input) = tokio::sync::oneshot::channel::<String>();
	let provider = tokio::spawn(async move {
		let input = input.await.unwrap();
		let observed: String = query_scalar(&lock_label())
			.scalar_one(observer.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
		assert_eq!(observed, input);
		format!("{input} confirmed")
	});
	let task = run_owner(run_root(async move |outside| {
		let label: String = pool
			.scoped_with(outside, &TEST_FIXTURE, async |tx| {
				assert_eq!(open(), 1);
				query_scalar(&lock).scalar_one(&mut **tx).await
			})
			.await?;
		let reply = dispatch_provider(outside, async move || {
			assert_eq!(open(), 0);
			request.send(label).unwrap();
			provider.await.unwrap()
		})
		.await;
		pool.scoped_with(outside, &TEST_FIXTURE, async |tx| {
			assert_eq!(open(), 1);
			write(tx, &reply).await
		})
		.await?;
		let stored: String = query_scalar(&lock)
			.scalar_one(pool.in_scope_with(outside, &TEST_FIXTURE))
			.await?;
		assert_eq!(open(), 0);
		Ok::<_, Error>(stored)
	}));
	assert_eq!(
		tokio::spawn(task).await.unwrap().unwrap(),
		"Default confirmed"
	);
}

pub(crate) struct DelayProxy {
	pub(crate) url: String,
	gate: Arc<tokio::sync::Mutex<()>>,
	tasks: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl DelayProxy {
	pub(crate) async fn start(upstream_url: &str) -> Self {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let mut parsed = reqwest::Url::parse(upstream_url).unwrap();
		let host = parsed.host_str().unwrap().to_owned();
		let port = parsed.port().unwrap();
		let upstream_addr = format!("{host}:{port}");
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let proxy_port = listener.local_addr().unwrap().port();
		parsed.set_port(Some(proxy_port)).unwrap();

		let gate = Arc::new(tokio::sync::Mutex::new(()));
		let tasks = Arc::new(std::sync::Mutex::new(Vec::new()));
		let accept_gate = gate.clone();
		let accept_tasks = tasks.clone();
		let accept = tokio::spawn(async move {
			loop {
				let Ok((client, _)) = listener.accept().await else {
					break;
				};
				let Ok(upstream) = tokio::net::TcpStream::connect(&upstream_addr).await else {
					break;
				};
				let (mut client_read, mut client_write) = client.into_split();
				let (mut server_read, mut server_write) = upstream.into_split();
				let forward_gate = accept_gate.clone();
				let c2s = tokio::spawn(async move {
					let mut buf = [0u8; 8192];
					loop {
						match client_read.read(&mut buf).await {
							Ok(0) => {
								let _guard = forward_gate.lock().await;
								let _ = server_write.shutdown().await;
								break;
							}
							Ok(read) => {
								let _guard = forward_gate.lock().await;
								if server_write.write_all(&buf[..read]).await.is_err() {
									break;
								}
							}
							Err(_) => break,
						}
					}
				});
				let s2c = tokio::spawn(async move {
					let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
				});
				let mut handles = accept_tasks.lock().unwrap();
				handles.push(c2s.abort_handle());
				handles.push(s2c.abort_handle());
			}
		});
		tasks.lock().unwrap().push(accept.abort_handle());

		Self {
			url: parsed.to_string(),
			gate,
			tasks,
		}
	}

	pub(crate) async fn pause(&self) -> tokio::sync::OwnedMutexGuard<()> {
		self.gate.clone().lock_owned().await
	}
}

impl Drop for DelayProxy {
	fn drop(&mut self) {
		for handle in self.tasks.lock().unwrap().drain(..) {
			handle.abort();
		}
	}
}

fn assert_poisoned(
	result: std::result::Result<(), Box<dyn std::any::Any + Send>>,
	expected_operation: &str,
) {
	let panic = result.expect_err("expected poisoned OutsideTx to panic");
	let message = panic
		.downcast_ref::<String>()
		.map(String::as_str)
		.or_else(|| panic.downcast_ref::<&str>().copied())
		.expect("string panic payload");
	assert!(
		message.contains(&format!("unconfirmed disposal of {expected_operation}")),
		"unexpected panic message: {message}"
	);
}

/// A fallible entry point answers a root whose disposal is unconfirmed with a
/// retryable error, not a panic, and opens nothing.
fn assert_refused<T: std::fmt::Debug>(result: Result<T>, expected_operation: &str) {
	let error = result.expect_err("expected the poisoned OutsideTx to be refused");
	assert!(
		error.has_database_code(crate::database::limits::UNCONFIRMED_ROLLBACK_CODE)
			&& error.is_transient_database(),
		"unexpected refusal: {error:?}"
	);
	assert!(
		error
			.to_string()
			.contains(&format!("unconfirmed disposal of {expected_operation}")),
		"unexpected refusal: {error}"
	);
}

#[rstest]
#[tokio::test]
async fn failed_scope_disposes_and_cancelled_scope_poisons_until_rollback_completes(
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	use std::sync::atomic::{AtomicBool, Ordering};

	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	db.tenant("boundary").await;
	let direct_pool = db.pool().await;
	let observer = db.pool().await;

	// Error return awaits rollback synchronously and leaves the root usable.
	run_owner(async {
		run_root(async |outside| {
			let result: Result<()> = direct_pool
				.scoped_with(outside, &TEST_FIXTURE, async |tx| {
					write(tx, "discard").await?;
					assert_eq!(open(), 1);
					Err(Error::Conflict("abort".into()))
				})
				.await;
			assert!(matches!(result, Err(Error::Conflict(reason)) if reason == "abort"));
			assert_eq!(open(), 0);
			let label: String = query_scalar(&lock_label())
				.scalar_one(observer.in_scope(&TEST_FIXTURE))
				.await
				.unwrap();
			assert_eq!(label, "Default");
			let dispatched = dispatch_provider(outside, async || 1_u8).await;
			assert_eq!(dispatched, 1);
		})
		.await;
	})
	.await;

	// Delay the physical rollback bytes/EOF across a TLS-opaque TCP proxy.
	let proxy = DelayProxy::start(&db.url).await;
	let proxied_pool = Pool::from(
		crate::database::runtime::connect(&proxy.url, 4)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);

	let pause = tokio::sync::Mutex::new(None);
	run_owner(async {
		run_root(async |outside| {
			let (ready, written) = tokio::sync::oneshot::channel();
			let mut operation =
				Box::pin(
					proxied_pool.scoped_with(outside, &TEST_FIXTURE, async move |tx| {
						write(tx, "discard").await?;
						assert_eq!(open(), 1);
						ready.send(()).unwrap();
						std::future::pending::<()>().await;
						Ok(())
					}),
				);
			tokio::select! {
				result = &mut operation => panic!("unexpected completion {result:?}"),
				result = written => result.unwrap(),
			}

			// Pause forwarding before dropping the future so SQLx's rollback cannot
			// reach PostgreSQL yet.
			*pause.lock().await = Some(proxy.pause().await);
			drop(operation);
			assert_eq!(open(), 0);

			let lock_error = query_scalar::<String>(&lock_label())
				.scalar_one(observer.in_scope(&TEST_FIXTURE))
				.await
				.expect_err("row lock must remain held while rollback is delayed");
			assert!(
				lock_error.has_database_code("55P03"),
				"expected lock_not_available (55P03), got {lock_error:?}"
			);

			let provider_started = Arc::new(AtomicBool::new(false));
			let started = provider_started.clone();
			let attempted_dispatch =
				AssertUnwindSafe(dispatch_provider(outside, async move || {
					started.store(true, Ordering::SeqCst);
				}))
				.catch_unwind()
				.await;
			assert_poisoned(attempted_dispatch, "Pool::scoped_with");
			assert!(
				!provider_started.load(Ordering::SeqCst),
				"provider dispatch must not start after cancellation with unconfirmed disposal"
			);

			assert_poisoned(
				std::panic::catch_unwind(AssertUnwindSafe(|| {
					outside.assert_current_task("after cancel");
				})),
				"Pool::scoped_with",
			);
			assert_refused(
				proxied_pool
					.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
					.await,
				"Pool::scoped_with",
			);
			assert_refused(
				proxied_pool
					.atomic_with(outside, &TEST_FIXTURE, async |_| Ok(()))
					.await,
				"Pool::scoped_with",
			);
			assert_refused(
				proxied_pool
					.atomic_write_with(outside, &TEST_FIXTURE, async |_| Ok(()))
					.await,
				"Pool::scoped_with",
			);
			assert_refused(
				query("SELECT 1")
					.execute(proxied_pool.in_scope_with(outside, &TEST_FIXTURE))
					.await,
				"Pool::scoped_with",
			);

			let still_locked = query_scalar::<String>(&lock_label())
				.scalar_one(observer.in_scope(&TEST_FIXTURE))
				.await
				.expect_err("row lock must still be held before proxy release");
			assert!(
				still_locked.has_database_code("55P03"),
				"expected lock_not_available (55P03), got {still_locked:?}"
			);
		})
		.await;

		// Return from the first root with rollback still paused; another root on
		// the same task must stay fenced until disposal is confirmed.
		assert_eq!(crate::database::disposal::in_flight_count(), 1);
		let after_return_locked = query_scalar::<String>(&lock_label())
			.scalar_one(observer.in_scope(&TEST_FIXTURE))
			.await
			.expect_err("row lock must still be held after first root returns");
		assert!(
			after_return_locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {after_return_locked:?}"
		);
		let second_provider_started = Arc::new(AtomicBool::new(false));
		let started = second_provider_started.clone();
		let second_root = AssertUnwindSafe(run_root(async move |outside| {
			dispatch_provider(outside, async move || {
				started.store(true, Ordering::SeqCst);
			})
			.await;
		}))
		.catch_unwind()
		.await;
		assert_poisoned(second_root, "Pool::scoped_with");
		assert!(
			!second_provider_started.load(Ordering::SeqCst),
			"a second root on the poisoned task must not start provider dispatch"
		);

		drop(pause.into_inner());
		let label = tokio::time::timeout(std::time::Duration::from_secs(5), async {
			loop {
				let locked = query_scalar::<String>(&lock_label())
					.scalar_one(observer.in_scope(&TEST_FIXTURE))
					.await;
				match locked {
					Ok(label) if crate::database::disposal::in_flight_count() == 0 => {
						return label;
					}
					Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
					Err(error) if error.has_database_code("55P03") => {
						tokio::time::sleep(std::time::Duration::from_millis(10)).await;
					}
					Err(error) => panic!("unexpected NOWAIT error after release: {error:?}"),
				}
			}
		})
		.await
		.expect("physical rollback and after_release must clear the lock and fence");
		assert_eq!(label, "Default");
		assert_eq!(crate::database::disposal::in_flight_count(), 0);

		// Once physical disposal completes, a subsequent root on the same owner
		// proceeds even before the owner scope tears down.
		let recovered =
			run_root(async |outside| dispatch_provider(outside, async || 9_u8).await).await;
		assert_eq!(recovered, 9);
	})
	.await;
	proxied_pool.close().await;
}

#[rstest]
#[case::scoped("Pool::scoped_with")]
#[case::in_scope("Pool::in_scope_with")]
#[tokio::test]
async fn client_deadline_keeps_root_poisoned(
	#[case] expected_op: &'static str,
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	use std::sync::atomic::{AtomicBool, Ordering};

	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	db.tenant("boundary").await;
	let pool = db
		.pool()
		.await
		.with_deadline(std::time::Duration::from_millis(50));

	let result = tokio::spawn(run_owner(async move {
		run_root(async |outside| {
			match expected_op {
				"Pool::scoped_with" => {
					let outcome: Result<()> = pool
						.scoped_with(outside, &TEST_FIXTURE, async |tx| {
							let _ = query_scalar::<String>(&lock_label())
								.scalar_one(&mut **tx)
								.await?;
							let timeout = query("SELECT pg_sleep(1)").execute(&mut **tx).await;
							assert!(timeout.is_err(), "expected client deadline timeout");
							// Swallowing the timeout must not disarm poisoning because
							// BoundedTransaction::rollback cannot confirm disposal.
							Err(Error::Conflict("swallowed".into()))
						})
						.await;
					assert!(matches!(outcome, Err(Error::Conflict(_))));
				}
				"Pool::in_scope_with" => {
					let outcome = query("SELECT pg_sleep(1)")
						.execute(pool.in_scope_with(outside, &TEST_FIXTURE))
						.await;
					assert!(outcome.is_err(), "expected client deadline timeout");
				}
				other => panic!("unexpected case {other}"),
			}
			let started = Arc::new(AtomicBool::new(false));
			let flag = started.clone();
			let attempt = AssertUnwindSafe(dispatch_provider(outside, async move || {
				flag.store(true, Ordering::SeqCst);
			}))
			.catch_unwind()
			.await;
			assert_poisoned(attempt, expected_op);
			assert!(!started.load(Ordering::SeqCst));
			// Cleanup that reuses the token, as a failed promote's abandon
			// does, gets an error it can log.
			assert_refused(
				pool.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
					.await,
				expected_op,
			);
		})
		.await;

		let started = Arc::new(AtomicBool::new(false));
		let flag = started.clone();
		let next_root = AssertUnwindSafe(run_root(async move |outside| {
			dispatch_provider(outside, async move || {
				flag.store(true, Ordering::SeqCst);
			})
			.await;
		}))
		.catch_unwind()
		.await;
		assert_poisoned(next_root, expected_op);
		assert!(!started.load(Ordering::SeqCst));

		// After the timed-out session finishes and `after_release` clears the
		// token, the in-flight disposal registry drains cleanly.
		tokio::time::timeout(std::time::Duration::from_secs(5), async {
			while crate::database::disposal::in_flight_count() > 0 {
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("after_release must clear the in-flight disposal fence");
		let recovered =
			run_root(async |outside| dispatch_provider(outside, async || 3_u8).await).await;
		assert_eq!(recovered, 3);
	}))
	.await;
	result.unwrap();
}

#[rstest]
#[case::atomic("Pool::atomic_with")]
#[case::atomic_write("Pool::atomic_write_with")]
#[case::in_scope("Pool::in_scope_with")]
#[tokio::test]
async fn cancelled_atomic_and_in_scope_operations_poison_the_root(
	#[case] expected_op: &'static str,
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	use std::sync::atomic::{AtomicBool, Ordering};

	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	db.tenant("boundary").await;
	let pool = db.pool().await;

	run_owner(async {
		run_root(async |outside| {
			match expected_op {
				"Pool::atomic_with" => {
					let (ready, entered) = tokio::sync::oneshot::channel();
					let mut op =
						Box::pin(pool.atomic_with(outside, &TEST_FIXTURE, async move |_| {
							ready.send(()).unwrap();
							std::future::pending::<()>().await;
							Ok(())
						}));
					tokio::select! {
						result = &mut op => panic!("unexpected completion {result:?}"),
						result = entered => result.unwrap(),
					}
					drop(op);
				}
				"Pool::atomic_write_with" => {
					let (ready, entered) = tokio::sync::oneshot::channel();
					let mut op =
						Box::pin(
							pool.atomic_write_with(outside, &TEST_FIXTURE, async move |_| {
								ready.send(()).unwrap();
								std::future::pending::<()>().await;
								Ok(())
							}),
						);
					tokio::select! {
						result = &mut op => panic!("unexpected completion {result:?}"),
						result = entered => result.unwrap(),
					}
					drop(op);
				}
				"Pool::in_scope_with" => {
					let holder_pool = db.pool().await;
					let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
					let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
					let holder = tokio::spawn(async move {
						let mut tx = holder_pool.begin(&TEST_FIXTURE).await.unwrap();
						query_scalar::<String>(&lock_label())
							.scalar_one(&mut *tx)
							.await
							.unwrap();
						locked_tx.send(()).unwrap();
						let _ = release_rx.await;
						tx.rollback().await.unwrap();
					});
					locked_rx.await.unwrap();
					let blocking = Statement::select()
						.column("label")
						.from("nodes")
						.and_where(Expr::col("tenant").eq("boundary"))
						.lock(LockType::Update)
						.to_string(PostgresQueryBuilder);
					let mut op = Box::pin(
						query_scalar::<String>(&blocking)
							.scalar_one(pool.in_scope_with(outside, &TEST_FIXTURE)),
					);
					assert!(futures_util::poll!(&mut op).is_pending());
					drop(op);
					let _ = release_tx.send(());
					holder.await.unwrap();
				}
				other => panic!("unexpected case {other}"),
			}
			assert_eq!(open(), 0);
			let started = Arc::new(AtomicBool::new(false));
			let flag = started.clone();
			let attempt = AssertUnwindSafe(dispatch_provider(outside, async move || {
				flag.store(true, Ordering::SeqCst);
			}))
			.catch_unwind()
			.await;
			assert_poisoned(attempt, expected_op);
			assert!(!started.load(Ordering::SeqCst));
		})
		.await;
		tokio::time::timeout(std::time::Duration::from_secs(5), async {
			while crate::database::disposal::in_flight_count() > 0 {
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("after_release must clear cancelled disposal fence");
	})
	.await;
	assert_eq!(crate::database::disposal::in_flight_count(), 0);
}

#[rstest]
#[tokio::test]
async fn failing_in_scope_with_rolls_back_and_keeps_root_usable(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	let pool = db.pool().await;
	run_owner(run_root(async |outside| {
		let error = query("SELEC 1")
			.execute(pool.in_scope_with(outside, &TEST_FIXTURE))
			.await
			.expect_err("syntax error must fail");
		assert!(error.has_database_code("42601"), "{error:?}");
		assert_eq!(open(), 0);
		let dispatched = dispatch_provider(outside, async || 7_u8).await;
		assert_eq!(dispatched, 7);
	}))
	.await;
}

#[rstest]
#[tokio::test]
async fn each_owner_counts_exactly_one_and_a_second_checkout_counts_two(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	for commit in [true, false] {
		let scoped = pool
			.scoped(&TEST_FIXTURE, async |_| {
				assert_eq!(open(), 1);
				if commit {
					Ok(())
				} else {
					Err(Error::Conflict("rollback".into()))
				}
			})
			.await;
		assert_eq!(scoped.is_ok(), commit);
		assert_eq!(open(), 0);

		let atomic = pool
			.atomic(&TEST_FIXTURE, async |_| {
				assert_eq!(open(), 1);
				if commit {
					Ok(())
				} else {
					Err(Error::Conflict("rollback".into()))
				}
			})
			.await;
		assert_eq!(atomic.is_ok(), commit);
		assert_eq!(open(), 0);

		let atomic_write = pool
			.atomic_write(&TEST_FIXTURE, async |_| {
				assert_eq!(open(), 1);
				if commit {
					Ok(())
				} else {
					Err(Error::Conflict("rollback".into()))
				}
			})
			.await;
		assert_eq!(atomic_write.is_ok(), commit);
		assert_eq!(open(), 0);

		let tx = pool.begin(&TEST_FIXTURE).await.unwrap();
		assert_eq!(open(), 1);
		let erased = tx.into_executor().await.unwrap();
		assert_eq!(open(), 1);
		if commit {
			erased.commit().await.unwrap();
		} else {
			erased.rollback().await.unwrap();
		}
		assert_eq!(open(), 0);
	}

	let first = pool.connection().begin().await.unwrap();
	assert_eq!(open(), 1);
	let second = pool.connection().begin().await.unwrap();
	assert_eq!(open(), 2);
	first.rollback().await.unwrap();
	assert_eq!(open(), 1);
	second.rollback().await.unwrap();
	assert_eq!(open(), 0);
}

#[rstest]
#[tokio::test]
async fn orm_and_direct_owners_share_the_same_guard(#[future] database: DatabaseFixture) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	let pool = db.pool().await;
	run_owner(async {
		run_root(async |outside| {
			pool.atomic_with(outside, &TEST_FIXTURE, async |_| {
				assert_eq!(open(), 1);
				Ok(())
			})
			.await
			.unwrap();
			assert_eq!(open(), 0);
			pool.atomic_write_with(outside, &TEST_FIXTURE, async |_| {
				assert_eq!(open(), 1);
				Ok(())
			})
			.await
			.unwrap();
			assert_eq!(open(), 0);
			let owner = pool.connection().begin().await.unwrap();
			assert_eq!(open(), 1);
			let dispatch = dispatch_provider(outside, async || ());
			assert!(AssertUnwindSafe(dispatch).catch_unwind().await.is_err());
			owner.rollback().await.unwrap();
			assert_eq!(open(), 0);
		})
		.await;
		let owner = pool.begin_serializable(&TEST_FIXTURE).await.unwrap();
		assert_eq!(open(), 1);
		assert!(
			AssertUnwindSafe(run_root(async |_| ()))
				.catch_unwind()
				.await
				.is_err()
		);
		owner.rollback().await.unwrap();
		assert_eq!(open(), 0);
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn a_live_root_rejects_duplicates_and_cross_task_checkout(
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	let db = database.await;
	let _serial = crate::database::disposal::test_lock().await;
	let pool = db.pool().await;
	let (started, committed) = tokio::sync::oneshot::channel();
	let (resume, suspended) = tokio::sync::oneshot::channel();
	let mut root = Box::pin(run_owner(run_root(async move |outside| {
		let duplicate = run_root(async |_| ());
		assert!(AssertUnwindSafe(duplicate).catch_unwind().await.is_err());
		pool.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
			.await
			.unwrap();
		started.send(()).unwrap();
		suspended.await.unwrap();
		pool.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
			.await
			.unwrap();
	})));
	// Poll through the first commit here, then move the suspended future.
	tokio::select! {
		() = &mut root => panic!("root returned before resumption"),
		result = committed => result.unwrap(),
	}
	resume.send(()).unwrap();
	let panic = tokio::spawn(root).await.unwrap_err().into_panic();
	assert!(
		panic
			.downcast::<String>()
			.unwrap()
			.contains("OutsideTx crossed tasks")
	);
	assert_eq!(open(), 0);
}

#[tokio::test]
async fn owner_teardown_reclaims_orphaned_disposal_fence() {
	let _serial = crate::database::disposal::test_lock().await;
	let baseline = crate::database::disposal::in_flight_count();
	run_owner(run_root(async |outside| {
		let fence = outside.disposal_fence("orphaned op");
		let slot = Arc::new(std::sync::Mutex::new(Some(fence)));
		crate::database::disposal::scope(slot, async {
			let pending =
				crate::database::disposal::take_slot(crate::database::disposal::BackendKey {
					system_id: 1,
					backend_pid: 42,
				})
				.expect("slot must hold the fence");
			drop(pending);
			assert_eq!(crate::database::disposal::in_flight_count(), baseline + 1);
		})
		.await;
	}))
	.await;
	assert_eq!(crate::database::disposal::in_flight_count(), baseline);
}
