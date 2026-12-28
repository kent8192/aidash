use super::*;
use rstest::rstest;

fn key() -> ReadVisitKey {
	(
		"aidash://node".into(),
		Uuid::from_u128(1),
		"authority".into(),
	)
}

#[rstest]
fn repeated_visit_is_a_cycle_only_while_its_owned_guard_is_live() {
	let visits = ReadVisits::default();
	let guard = visits.enter(key()).unwrap();
	assert!(visits.enter(key()).is_none());
	drop(guard);
	let next = visits.enter(key()).unwrap();
	assert!(visits.enter(key()).is_none());
	drop(next);
}

#[rstest]
fn dropping_a_guard_from_before_refresh_cannot_remove_a_new_visit_of_the_same_key() {
	let visits = ReadVisits::default();
	let old = visits.enter(key()).unwrap();
	visits.clear();
	let current = visits.enter(key()).unwrap();
	drop(old);
	assert!(visits.enter(key()).is_none());
	drop(current);
	assert!(visits.enter(key()).is_some());
}

fn failing_read(visits: &ReadVisits) -> std::io::Result<()> {
	let _guard = visits.enter(key()).unwrap();
	Err(std::io::Error::other("read failed"))
}

struct AbortTask(tokio::task::JoinHandle<()>);
impl Drop for AbortTask {
	fn drop(&mut self) {
		self.0.abort();
	}
}

fn run(id: u128) -> ReadVisitKey {
	(
		"aidash://node".into(),
		Uuid::from_u128(id),
		"authority".into(),
	)
}

#[rstest]
fn an_outermost_true_settles_every_true_reached_inside_it() {
	let mut verdicts = ReadVerdicts::default();
	// B was checked inside A, while A was still in progress.
	verdicts.record(run(2), true, false);
	assert_eq!(verdicts.get(&run(2)), Some(true));
	verdicts.record(run(1), true, true);
	assert_eq!(verdicts.get(&run(1)), Some(true));
	assert_eq!(verdicts.get(&run(2)), Some(true));
}

#[rstest]
fn a_true_resting_on_a_failed_ancestor_is_dropped_not_reused() {
	let mut verdicts = ReadVerdicts::default();
	// A reads B's output and B reads A's: B's check met A in progress and
	// assumed it, then A failed on a denied source of its own.
	verdicts.record(run(2), true, false);
	verdicts.record(run(1), false, true);
	assert_eq!(verdicts.get(&run(1)), Some(false));
	// B is walked again by the next check instead of answering a stale true.
	assert_eq!(verdicts.get(&run(2)), None);
}
