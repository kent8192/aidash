use super::*;

fn provider(id: u128, seconds: i64) -> Probe<'static> {
	Probe {
		kind: "Provider",
		run: Uuid::from_u128(id),
		now: DateTime::UNIX_EPOCH + Duration::seconds(seconds),
	}
}

#[test]
fn a_crashed_representative_can_neither_close_nor_extend_its_successor() {
	let mut s = State::default();
	let first = provider(1, 0);
	let timeout = Duration::seconds(15);
	let initial = first.admit(&mut s, timeout, Uuid::nil()).unwrap();
	first
		.failed(
			&mut s,
			initial,
			"unavailable",
			Duration::minutes(2),
			None,
			Uuid::nil(),
		)
		.unwrap();
	let wait = provider(2, 1)
		.admit(&mut s, timeout, Uuid::nil())
		.unwrap_err();
	assert_eq!(wait.next_try, provider(2, 31).now);
	let old = provider(1, 120)
		.admit(&mut s, timeout, Uuid::from_u128(3))
		.unwrap();
	assert_eq!(
		provider(2, 1020)
			.admit(&mut s, timeout, Uuid::nil())
			.unwrap_err()
			.next_try,
		provider(2, 1022).now
	);
	let next = provider(2, 1022);
	let ticket = next.admit(&mut s, timeout, Uuid::from_u128(4)).unwrap();
	let before = s.clone();
	first.answered(&mut s, old);
	first.renew(&mut s, old);
	assert!(
		first
			.failed(&mut s, old, "late", Duration::hours(1), None, Uuid::nil())
			.is_none()
	);
	assert_eq!(before, s);
	let retry = next
		.failed(
			&mut s,
			ticket,
			"unavailable",
			Duration::seconds(9),
			None,
			Uuid::nil(),
		)
		.unwrap();
	assert_eq!(retry.next_try, provider(2, 1031).now);
}

#[test]
fn a_fixed_cohort_advances_after_idle_expiry_and_expired_calls_cannot_reopen_it() {
	let mut s = State::default();
	let timeout = Duration::seconds(10);
	for id in 1..=8 {
		provider(id, 0).refused(&mut s, "offline");
	}
	let lead = provider(1, 30);
	let ticket = lead.admit(&mut s, timeout, Uuid::from_u128(9)).unwrap();
	lead.answered(&mut s, ticket);
	let mut tickets = Vec::new();
	for id in 2..=5 {
		let p = provider(id, 30);
		tickets.push((
			p.run,
			p.admit(&mut s, timeout, Uuid::from_u128(id)).unwrap(),
		));
	}
	let (lost_id, lost) = tickets.pop().unwrap();
	for (id, ticket) in tickets {
		provider(id.as_u128(), 31).answered(&mut s, ticket);
	}
	for t in [31, 45, 89] {
		let p = provider(7, t);
		assert_eq!(
			p.admit(&mut s, timeout, Uuid::nil()).unwrap_err().next_try,
			p.now + Duration::seconds(10)
		);
	}
	assert!(
		provider(7, 90)
			.admit(&mut s, timeout, Uuid::from_u128(10))
			.unwrap()
			.lease
			.is_some()
	);
	assert!(
		provider(lost_id.as_u128(), 91)
			.failed(&mut s, lost, "late", Duration::zero(), None, Uuid::nil())
			.is_none()
	);
}

// Vary the order of arrivals, duplicate answers, dropped leases and restarts.
// Only the current five can have a probe in flight, including after reload.
proptest::proptest! {
 #[test]
 fn cohort_never_overbooks(events in proptest::collection::vec((1u8..15,0u8..5),1..80)) {
	 exercise_cohort(events)?;
 }
}

fn exercise_cohort(events: Vec<(u8, u8)>) -> proptest::test_runner::TestCaseResult {
	let mut state = State::default();
	for id in 1..15 {
		provider(id, 0).refused(&mut state, "offline");
	}
	let lead = provider(1, 30);
	let ticket = lead
		.admit(&mut state, Duration::seconds(10), Uuid::from_u128(1))
		.unwrap();
	lead.answered(&mut state, ticket);
	let mut live = BTreeMap::new();
	for (i, (id, event)) in events.into_iter().enumerate() {
		let p = provider(id.into(), 31 + i as i64);
		live.retain(|_, (_, until)| *until > p.now);
		match event {
			0 | 1 => {
				if let Ok(t) = p.admit(
					&mut state,
					Duration::seconds(10),
					Uuid::from_u128(2 + i as u128),
				) && t.lease.is_some()
				{
					proptest::prop_assert!(
						live.insert(id, (t, p.now + Duration::seconds(15)))
							.is_none()
					);
				}
			}
			2 | 3 => {
				if let Some((t, _)) = live.remove(&id) {
					if event == 2 {
						p.answered(&mut state, t);
						p.answered(&mut state, t);
					} else {
						p.yield_retry(&mut state, t);
					}
				}
			}
			_ => state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap(),
		}
		proptest::prop_assert!(live.len() <= 5);
	}
	Ok(())
}

const TIMEOUT: Duration = Duration::seconds(15);

fn probe(kind: &'static str, id: u128, seconds: i64) -> Probe<'static> {
	Probe {
		kind,
		..provider(id, seconds)
	}
}

/// Open an outage as `probe`, with the nonce that adds no jitter offset.
fn open(state: &mut State, probe: &Probe<'_>, reason: &str) -> DependencyWait {
	let ticket = probe.admit(state, TIMEOUT, Uuid::nil()).unwrap();
	probe
		.failed(state, ticket, reason, Duration::zero(), None, Uuid::nil())
		.unwrap()
}

#[test]
fn a_runner_outage_asks_an_operator_only_after_it_has_lasted() {
	for (reason, minutes) in [("version_skew", 30), ("timeout", 10), ("refused", 0)] {
		let mut state = State::default();
		assert_eq!(open(&mut state, &probe("Runner", 1, 0), reason).asked, None);
		let mut retry = |seconds: i64| {
			let due = probe("Runner", 1, seconds);
			let ticket = due
				.admit(&mut state, TIMEOUT, Uuid::from_u128(seconds as u128))
				.unwrap();
			due.failed(
				&mut state,
				ticket,
				reason,
				Duration::zero(),
				None,
				Uuid::nil(),
			)
			.unwrap()
			.asked
		};
		if minutes == 0 {
			assert_eq!(retry(7200), None);
		} else {
			assert_eq!(retry(minutes * 60 - 1), None, "{reason}");
			assert_eq!(
				retry(minutes * 60 + 60).as_deref(),
				Some("operator"),
				"{reason}"
			);
		}
	}
}

#[test]
fn retries_grow_apart_up_to_the_limit_of_their_dependency() {
	for (kind, reason, first, limit) in [
		("Runner", "refused", 1_600, 24_000),
		("Provider", "unavailable", 1_600, 240_000),
		// A used-up plan is not worth asking every few seconds.
		("Provider", "plan_allowance", 2_880_000, 2_880_000),
	] {
		let mut state = State::default();
		let mut at = 0;
		let mut waits = Vec::new();
		for attempt in 0..7 {
			let now = probe(kind, 1, at);
			let ticket = now
				.admit(&mut state, TIMEOUT, Uuid::from_u128(attempt))
				.unwrap();
			let wait = now
				.failed(
					&mut state,
					ticket,
					reason,
					Duration::zero(),
					None,
					Uuid::nil(),
				)
				.unwrap();
			waits.push((wait.next_try - now.now).num_milliseconds());
			at += 7200;
		}
		assert_eq!((waits[0], waits[6]), (first, limit), "{kind} {reason}");
		assert!(waits[..5].is_sorted(), "{waits:?}");
	}
}

#[test]
fn a_probe_that_ends_without_a_call_gives_its_lease_back() {
	let mut state = State::default();
	open(&mut state, &provider(1, 0), "unavailable");
	let now = provider(1, 60);
	let ticket = now.admit(&mut state, TIMEOUT, Uuid::from_u128(5)).unwrap();
	now.renew(&mut state, ticket);
	assert_eq!(
		state.open.as_ref().unwrap().lease,
		Some((Uuid::from_u128(5), now.now + Duration::minutes(15)))
	);
	now.yield_retry(&mut state, ticket);
	let open = state.open.as_ref().unwrap();
	assert_eq!(
		(open.lease, open.due),
		(None, now.now + Duration::seconds(2))
	);
	// The lease it gave back proves nothing any more.
	let before = state.clone();
	now.renew(&mut state, ticket);
	now.answered(&mut state, ticket);
	now.yield_retry(&mut state, ticket);
	let unleased = Ticket {
		lease: None,
		..ticket
	};
	now.renew(&mut state, unleased);
	now.answered(&mut state, unleased);
	now.yield_retry(&mut state, unleased);
	assert_eq!(state, before);
}

#[test]
fn a_run_that_leaves_hands_the_probe_to_another_and_the_last_one_ends_the_outage() {
	let mut state = State::default();
	open(&mut state, &provider(1, 0), "unavailable");
	provider(2, 0)
		.admit(&mut state, TIMEOUT, Uuid::nil())
		.unwrap_err();
	let now = provider(1, 60);
	now.admit(&mut state, TIMEOUT, Uuid::from_u128(5)).unwrap();
	state.detach(now.run, now.now);
	let open = state.open.as_ref().unwrap();
	assert_eq!(
		(open.representative, open.lease),
		(Uuid::from_u128(2), None)
	);
	let generation = state.generation;
	state.detach(Uuid::from_u128(2), now.now);
	assert_eq!((&state.open, state.generation), (&None, generation + 1));
	state.detach(Uuid::from_u128(2), now.now);
	assert_eq!(state.generation, generation + 1);
}

#[test]
fn waiting_runs_resume_after_recovery_and_leaving_ends_the_release() {
	let mut state = State::default();
	open(&mut state, &provider(1, 0), "unavailable");
	for run in [2, 3] {
		provider(run, 0)
			.admit(&mut state, TIMEOUT, Uuid::nil())
			.unwrap_err();
	}
	let recovered = provider(1, 60);
	let ticket = recovered
		.admit(&mut state, TIMEOUT, Uuid::from_u128(5))
		.unwrap();
	recovered.answered(&mut state, ticket);
	assert!(state.open.is_none());
	let release = state.release.as_ref().unwrap();
	assert_eq!(release.members, [2, 3].map(Uuid::from_u128).into());

	let second = provider(2, 61);
	let held = second
		.admit(&mut state, TIMEOUT, Uuid::from_u128(6))
		.unwrap();
	assert!(held.lease.is_some());
	second.yield_retry(&mut state, held);
	state.detach(Uuid::from_u128(3), second.now);
	assert_eq!(state.release, None);
}

#[test]
fn a_call_refused_before_it_is_sent_joins_or_opens_the_outage() {
	let mut state = State::default();
	let first = provider(1, 0).refused(&mut state, "no_route");
	assert_eq!(first.reason, "no_route");
	assert_eq!(first.next_try, provider(1, 30).now);
	let second = provider(2, 5).refused(&mut state, "other");
	assert_eq!(second.reason, "no_route");
	assert_eq!(second.started_at, provider(2, 5).now);
	assert_eq!(second.next_try, provider(1, 30).now);
	assert!(second.to_string().contains("waiting for recovery"));
}

#[test]
fn a_release_stored_as_a_time_window_still_reads() {
	let stored = serde_json::json!({"generation": 4, "open": null,
		"release": ["1970-01-01T00:00:00Z", 2, [Uuid::from_u128(1), Uuid::from_u128(2)]]});
	let state: State = serde_json::from_value(stored).unwrap();
	let release = state.release.clone().unwrap();
	assert_eq!(release.members.len(), 2);
	assert_eq!(release.cohort.len(), 2);
	let again: State = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
	assert_eq!(again, state);
}
