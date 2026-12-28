//! The schedule decides when to check and what each outcome does to a target.
use super::*;
use crate::Error;
use async_trait::async_trait;
use rstest::rstest;
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Default)]
struct Repository {
	targets: Vec<Target>,
	outcomes: Mutex<BTreeMap<Target, Outcome>>,
	checks: Mutex<Vec<Target>>,
	refused: Mutex<Vec<Target>>,
	stop_attempts: Mutex<Vec<Target>>,
	unconfirmed: Mutex<Vec<Uuid>>,
	/// Since when each preview has been withheld, as the adapter persists it.
	withheld: Mutex<BTreeMap<Uuid, chrono::DateTime<chrono::Utc>>>,
	stop_fails: bool,
	check_fails: bool,
}

impl Repository {
	fn with(target: Target, outcome: Outcome) -> Self {
		Self {
			targets: vec![target],
			outcomes: Mutex::new([(target, outcome)].into()),
			..Default::default()
		}
	}
	fn checks(&self) -> usize {
		self.checks.lock().unwrap().len()
	}
}

#[async_trait]
impl ReadRecheckRepository for Repository {
	async fn targets(&self, _outside: &mut crate::OutsideTx) -> Result<Vec<Target>> {
		Ok(self.targets.clone())
	}
	async fn check(&self, _outside: &mut crate::OutsideTx, target: Target) -> Result<Outcome> {
		self.checks.lock().unwrap().push(target);
		if self.check_fails {
			return Err(Error::Internal("database unavailable".into()));
		}
		Ok(self
			.outcomes
			.lock()
			.unwrap()
			.get(&target)
			.copied()
			.unwrap_or(Outcome::Allowed))
	}
	async fn stop_refused(&self, _outside: &mut crate::OutsideTx, target: Target) -> Result<()> {
		self.stop_attempts.lock().unwrap().push(target);
		if self.stop_fails {
			return Err(Error::upstream(
				crate::upstream::Service::Runner,
				"call Runner",
				"runner unavailable",
			));
		}
		self.refused.lock().unwrap().push(target);
		Ok(())
	}
	async fn withhold(
		&self,
		_outside: &mut crate::OutsideTx,
		preview: Uuid,
	) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
		Ok(Some(
			*self
				.withheld
				.lock()
				.unwrap()
				.entry(preview)
				.or_insert_with(chrono::Utc::now),
		))
	}
	async fn serve_again(&self, _outside: &mut crate::OutsideTx, preview: Uuid) -> Result<()> {
		self.withheld.lock().unwrap().remove(&preview);
		Ok(())
	}
	async fn stop_unconfirmed(&self, _outside: &mut crate::OutsideTx, preview: Uuid) -> Result<()> {
		self.unconfirmed.lock().unwrap().push(preview);
		Ok(())
	}
}

fn operation() -> Target {
	Target::Operation(Uuid::from_u128(1))
}
fn preview() -> Target {
	Target::LivePreview(Uuid::from_u128(2))
}

#[tokio::test]
async fn a_target_is_checked_at_once_and_then_every_period() {
	// Arrange
	let repository = Repository::with(operation(), Outcome::Allowed);
	let mut schedule = Schedule::default();
	let start = Instant::now();

	// Act and Assert: first sight checks, including after a restart.
	crate::OutsideTx::test_root(async |outside| {
		pass(outside, &repository, &mut schedule, start).await
	})
	.await
	.unwrap();
	assert_eq!(repository.checks(), 1);
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut schedule,
			start + Duration::from_secs(29),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repository.checks(), 1, "not due before the period ends");
	crate::OutsideTx::test_root(async |outside| {
		pass(outside, &repository, &mut schedule, start + PERIOD).await
	})
	.await
	.unwrap();
	assert_eq!(repository.checks(), 2);
}

#[tokio::test]
async fn a_live_preview_withheld_for_the_outage_bound_stops_as_unconfirmed() {
	// Arrange: withheld since just past the bound (ADR 0129).
	let target = preview();
	let Target::LivePreview(id) = target else {
		unreachable!()
	};
	let repository = Repository::with(target, Outcome::Unconfirmed);
	repository.withheld.lock().unwrap().insert(
		id,
		chrono::Utc::now() - aidash_domain::run_state::OUTAGE_BOUND - chrono::Duration::seconds(1),
	);

	// Act
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut Schedule::default(),
			Instant::now(),
		)
		.await
	})
	.await
	.unwrap();

	// Assert
	assert_eq!(*repository.unconfirmed.lock().unwrap(), vec![id]);
	assert!(repository.refused.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_confirmed_check_lets_a_withheld_preview_serve_again() {
	// Arrange
	let target = preview();
	let Target::LivePreview(id) = target else {
		unreachable!()
	};
	let repository = Repository::with(target, Outcome::Unconfirmed);
	let mut schedule = Schedule::default();
	let start = Instant::now();
	crate::OutsideTx::test_root(async |outside| {
		pass(outside, &repository, &mut schedule, start).await
	})
	.await
	.unwrap();
	assert!(repository.withheld.lock().unwrap().contains_key(&id));

	// Act
	repository
		.outcomes
		.lock()
		.unwrap()
		.insert(target, Outcome::Allowed);
	crate::OutsideTx::test_root(async |outside| {
		pass(outside, &repository, &mut schedule, start + PERIOD).await
	})
	.await
	.unwrap();

	// Assert
	assert!(repository.withheld.lock().unwrap().is_empty());
	assert!(repository.unconfirmed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_check_decides_nothing_and_does_not_block_the_next_target() {
	// Arrange
	let repository = Repository {
		targets: vec![operation(), preview()],
		check_fails: true,
		..Default::default()
	};

	// Act
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut Schedule::default(),
			Instant::now(),
		)
		.await
	})
	.await
	.unwrap();

	// Assert
	assert_eq!(repository.checks(), 2);
	assert!(repository.refused.lock().unwrap().is_empty());
}

#[tokio::test]
async fn durable_run_stop_is_retried_after_restart_with_backoff() {
	let target = Target::RevokedRun(Uuid::from_u128(42));
	let mut repository = Repository {
		stop_fails: true,
		..Repository::with(target, Outcome::Refused)
	};
	let start = Instant::now();
	let mut schedule = Schedule::default();
	crate::OutsideTx::test_root(async |outside| {
		pass(outside, &repository, &mut schedule, start).await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut schedule,
			start + Duration::from_secs(4),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repository.stop_attempts.lock().unwrap().len(), 1);
	// A fresh schedule models a restarted process; the repository still lists
	// the durable Run, so it is attempted again immediately.
	let mut restarted = Schedule::default();
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut restarted,
			start + Duration::from_secs(4),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repository.stop_attempts.lock().unwrap().len(), 2);
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut restarted,
			start + Duration::from_secs(8),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repository.stop_attempts.lock().unwrap().len(), 2);
	repository.stop_fails = false;
	crate::OutsideTx::test_root(async |outside| {
		pass(
			outside,
			&repository,
			&mut restarted,
			start + Duration::from_secs(9),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(*repository.refused.lock().unwrap(), vec![target]);
}
