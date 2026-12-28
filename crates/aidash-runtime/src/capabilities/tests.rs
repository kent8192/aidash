use super::*;
use aidash_application::{
	Error,
	ports::capabilities::{
		read_recheck::{Outcome, Target},
		reconciliation::{OperationReconciliationRepository, OperationReconciliationScope},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::operations::{processing::Receipt, reconciliation::Snapshot};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::Value;
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use uuid::Uuid;
#[derive(Default)]
struct Repository {
	ticks: AtomicUsize,
	entered: Notify,
	release: Notify,
	block: bool,
	fail: bool,
}
#[async_trait]
impl OperationReconciliationRepository for Repository {
	fn health_profile(
		&self,
	) -> Result<aidash_domain::capabilities::operations::runner::HealthProfile> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn snapshot(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Snapshot> {
		Err(Error::Unavailable("fixture has no operations".into()))
	}
	fn with_scope<'o>(
		&'o self,
		_: &'o mut aidash_application::OutsideTx,
		_: &'o Snapshot,
		_: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn OperationReconciliationScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		})
	}
	async fn withdraw(&self, _: &mut aidash_application::OutsideTx, _: &Snapshot) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}
#[async_trait]
impl OperationProcessingRepository for Repository {
	async fn active_operations(
		&self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<Uuid>> {
		self.ticks.fetch_add(1, Ordering::SeqCst);
		self.entered.notify_one();
		if self.block {
			self.release.notified().await;
		}
		if self.fail {
			return Err(Error::Unavailable("Database error: Pool timed out".into()));
		}
		Ok(vec![])
	}
	async fn receipts(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Vec<Receipt>> {
		Ok(vec![])
	}
	async fn mark_acknowledged(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn storage_blocked(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: Value,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn runner_request(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: Option<Value>,
	) -> Result<Value> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}
#[async_trait]
impl RunnerTransport for Repository {
	async fn request(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: Option<&Value>,
	) -> Result<Value> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}
#[rstest]
#[tokio::test]
async fn an_already_stopped_loop_does_not_admit_a_new_batch() {
	let repository = Repository::default();
	let (_stop, receiver) = watch::channel(true);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| execution_loop(outside, &repository, &repository, receiver).await,
	))
	.await
	.unwrap();
	assert_eq!(repository.ticks.load(Ordering::SeqCst), 0);
}
#[rstest]
#[tokio::test]
async fn stop_waits_for_the_in_flight_batch_before_exiting() {
	let repository = Arc::new(Repository {
		block: true,
		..Default::default()
	});
	let (stop, receiver) = watch::channel(false);
	let running = repository.clone();
	let task = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| execution_loop(outside, &*running, &*running, receiver).await,
		),
	));
	repository.entered.notified().await;
	stop.send_replace(true);
	tokio::task::yield_now().await;
	assert!(!task.is_finished());
	repository.release.notify_one();
	task.await.unwrap().unwrap();
	assert_eq!(repository.ticks.load(Ordering::SeqCst), 1);
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn successful_batches_retain_the_three_hundred_millisecond_cadence() {
	let repository = Arc::new(Repository::default());
	let (stop, receiver) = watch::channel(false);
	let running = repository.clone();
	let task = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| execution_loop(outside, &*running, &*running, receiver).await,
		),
	));
	repository.entered.notified().await;
	tokio::task::yield_now().await;
	tokio::time::advance(Duration::from_millis(299)).await;
	tokio::task::yield_now().await;
	assert_eq!(repository.ticks.load(Ordering::SeqCst), 1);
	tokio::time::advance(Duration::from_millis(1)).await;
	repository.entered.notified().await;
	assert_eq!(repository.ticks.load(Ordering::SeqCst), 2);
	stop.send_replace(true);
	task.await.unwrap().unwrap();
}
/// #728: this returned the error, which stopped the whole process.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_sweep_that_fails_with_a_pool_timeout_does_not_end_the_loop() {
	// Arrange
	let repository = Arc::new(Repository {
		fail: true,
		..Default::default()
	});
	let (stop, receiver) = watch::channel(false);
	let running = repository.clone();
	let task = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| execution_loop(outside, &*running, &*running, receiver).await,
		),
	));
	// Act: each failed pass is followed by another.
	for _ in 0..4 {
		repository.entered.notified().await;
	}
	// Assert: it stops when asked, with no error.
	assert!(!task.is_finished());
	stop.send_replace(true);
	task.await.unwrap().unwrap();
	assert!(repository.ticks.load(Ordering::SeqCst) >= 4);
}
/// A slow check must not delay another Tenant's commands.
struct StuckRechecks;
#[async_trait]
impl ReadRecheckRepository for StuckRechecks {
	async fn targets(&self, _outside: &mut aidash_application::OutsideTx) -> Result<Vec<Target>> {
		std::future::pending().await
	}
	async fn check(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Target,
	) -> Result<Outcome> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn stop_refused(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Target,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn withhold(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn serve_again(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn stop_unconfirmed(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

#[tokio::test(start_paused = true)]
async fn a_stuck_read_recheck_does_not_delay_the_operation_sweep() {
	// Arrange
	let repository = Repository::default();
	let (stop, receiver) = watch::channel(false);

	// Act: production runs the two loops as services, each on a task of its own.
	let rechecks = tokio::spawn({
		let receiver = receiver.clone();
		async move {
			aidash_application::OutsideTx::test_root(async |outside| {
				read_recheck_loop(outside, &StuckRechecks, receiver).await
			})
			.await
		}
	});
	let sweep = async {
		tokio::try_join!(
			Box::pin(aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						execution_loop(outside, &repository, &repository, receiver.clone()).await
					}
				),
			)),
			async {
				tokio::select! {
					result = rechecks => result.unwrap(),
					() = async {
						while repository.ticks.load(Ordering::SeqCst) < 3 {
							tokio::time::sleep(Duration::from_millis(100)).await;
						}
						stop.send(true).unwrap();
					} => Ok(()),
				}
			},
		)
	};
	tokio::time::timeout(Duration::from_secs(60), sweep)
		.await
		.expect("the sweep keeps its own pace")
		.unwrap();

	// Assert
	assert!(repository.ticks.load(Ordering::SeqCst) >= 3);
}

#[async_trait]
impl ReadRecheckRepository for Repository {
	async fn targets(&self, _outside: &mut aidash_application::OutsideTx) -> Result<Vec<Target>> {
		Ok(vec![])
	}
	async fn check(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Target,
	) -> Result<Outcome> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn stop_refused(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Target,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn withhold(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn serve_again(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn stop_unconfirmed(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}
