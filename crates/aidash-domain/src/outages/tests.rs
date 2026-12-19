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
