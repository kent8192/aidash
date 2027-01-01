use super::*;
use rstest::rstest;

fn at(text: &str) -> DateTime<Utc> {
	DateTime::parse_from_rfc3339(text)
		.unwrap()
		.with_timezone(&Utc)
}

fn cron(expression: &str, zone: &str) -> Schedule {
	Schedule::Cron {
		expression: expression.into(),
		time_zone: zone.into(),
	}
}

#[rstest]
// 09:00 on weekdays in Tokyo is 00:00 UTC; Friday 2026-11-13 is next after Thursday.
#[case(
	"0 9 * * 1-5",
	"Asia/Tokyo",
	"2026-11-12T01:00:00Z",
	"2026-11-13T00:00:00Z"
)]
// Day 0 and day 7 are both Sunday, as in ordinary cron.
#[case("30 6 * * 0", "UTC", "2026-11-13T00:00:00Z", "2026-11-15T06:30:00Z")]
#[case("30 6 * * 7", "UTC", "2026-11-13T00:00:00Z", "2026-11-15T06:30:00Z")]
#[case("30 6 * * sun", "UTC", "2026-11-13T00:00:00Z", "2026-11-15T06:30:00Z")]
// With both day fields restricted, either one matching is enough: the 1st, or a Monday.
#[case("0 0 1 * mon", "UTC", "2026-11-13T00:00:00Z", "2026-11-16T00:00:00Z")]
#[case("*/20 * * * *", "UTC", "2026-11-13T10:41:12Z", "2026-11-13T11:00:00Z")]
#[case("5/15 * * * *", "UTC", "2026-11-13T10:21:00Z", "2026-11-13T10:35:00Z")]
#[case("0 12 1 jan *", "UTC", "2026-11-13T00:00:00Z", "2027-01-01T12:00:00Z")]
fn cron_fires_as_ordinary_cron(
	#[case] expression: &str,
	#[case] zone: &str,
	#[case] after: &str,
	#[case] expected: &str,
) {
	// Act
	let next = cron(expression, zone)
		.next_after(at(after), at(after))
		.unwrap();
	// Assert
	assert_eq!(next, Some(at(expected)));
}

#[rstest]
fn a_time_skipped_by_spring_forward_runs_once_right_after_the_gap() {
	// Arrange: New York skips 02:00-03:00 on 2026-03-08.
	let daily = cron("30 2 * * *", "America/New_York");
	let quarterly = cron("*/15 2 * * *", "America/New_York");
	// Act
	let on_the_day = daily
		.next_after(at("2026-03-08T00:00:00Z"), at("2026-03-08T05:00:00Z"))
		.unwrap()
		.unwrap();
	let next_day = daily
		.next_after(at("2026-03-08T00:00:00Z"), on_the_day)
		.unwrap()
		.unwrap();
	let first = quarterly
		.next_after(at("2026-03-08T00:00:00Z"), at("2026-03-08T05:00:00Z"))
		.unwrap()
		.unwrap();
	let after_first = quarterly
		.next_after(at("2026-03-08T00:00:00Z"), first)
		.unwrap()
		.unwrap();
	// Assert: 02:30 never exists that day, so it runs at 03:00 EDT (07:00Z);
	// four times inside the gap run once.
	assert_eq!(on_the_day, at("2026-03-08T07:00:00Z"));
	assert_eq!(next_day, at("2026-03-09T06:30:00Z"));
	assert_eq!(first, at("2026-03-08T07:00:00Z"));
	assert_eq!(after_first, at("2026-03-09T06:00:00Z"));
}

#[rstest]
fn a_time_repeated_by_fall_back_runs_once() {
	// Arrange: New York repeats 01:00-02:00 on 2026-11-01.
	let repeated = cron("30 1 * * *", "America/New_York");
	// Act
	let first = repeated
		.next_after(at("2026-11-01T00:00:00Z"), at("2026-11-01T04:00:00Z"))
		.unwrap()
		.unwrap();
	let second = repeated
		.next_after(at("2026-11-01T00:00:00Z"), first)
		.unwrap()
		.unwrap();
	// Assert: 01:30 EDT only; the next run is the following day.
	assert_eq!(first, at("2026-11-01T05:30:00Z"));
	assert_eq!(second, at("2026-11-02T06:30:00Z"));
}

#[rstest]
#[case("* * * *")]
#[case("0 0 * * * *")]
#[case("60 * * * *")]
#[case("0 24 * * *")]
#[case("0 0 0 * *")]
#[case("0 0 * 13 *")]
#[case("0 0 * * 8")]
#[case("5-1 * * * *")]
#[case("*/0 * * * *")]
#[case("0 0 30 feb *")]
fn bad_cron_expressions_are_refused(#[case] expression: &str) {
	// Act
	let result = cron(expression, "UTC").validate(at("2026-11-13T00:00:00Z"));
	// Assert
	assert!(matches!(result, Err(Error::Invalid(_))), "{expression}");
}

/// There is no minimum gap between fire times (#1012).
#[rstest]
#[case(cron("* * * * *", "UTC"))]
#[case(cron("0,1 9 * * *", "UTC"))]
#[case(Schedule::Interval { every_seconds: 1 })]
fn any_frequency_is_accepted(#[case] trigger: Schedule) {
	// Act
	let result = trigger.validate(at("2026-11-13T00:00:00Z"));
	// Assert
	assert!(result.is_ok(), "{result:?}");
}

#[rstest]
fn an_unknown_time_zone_is_refused() {
	// Act
	let result = cron("0 9 * * *", "Mars/Olympus").validate(at("2026-11-13T00:00:00Z"));
	// Assert
	assert!(matches!(result, Err(Error::Invalid(message)) if message.contains("time zone")));
}

#[rstest]
fn an_interval_counts_from_its_anchor() {
	// Arrange
	let trigger = Schedule::Interval {
		every_seconds: 3600,
	};
	let anchor = at("2026-11-13T00:10:00Z");
	// Act + Assert
	assert_eq!(
		trigger
			.next_after(anchor, at("2026-11-13T00:00:00Z"))
			.unwrap(),
		Some(anchor)
	);
	assert_eq!(
		trigger.next_after(anchor, anchor).unwrap(),
		Some(at("2026-11-13T01:10:00Z"))
	);
	assert_eq!(
		trigger
			.next_after(anchor, at("2026-11-13T05:59:59Z"))
			.unwrap(),
		Some(at("2026-11-13T06:10:00Z"))
	);
}

#[rstest]
fn ticks_missed_while_down_run_once_late_at_the_latest_missed_time() {
	// Arrange: hourly, down from 01:00 to 03:20; the stored next tick is 01:00.
	let timing = Timing {
		trigger: Some(cron("0 * * * *", "UTC")),
		anchor: at("2026-11-13T00:00:00Z"),
		max_lateness_seconds: 3600,
	};
	// Act
	let claim = timing
		.claim(at("2026-11-13T01:00:00Z"), at("2026-11-13T03:20:00Z"))
		.unwrap()
		.unwrap();
	// Assert
	assert_eq!(
		claim,
		Claim {
			skipped: 2,
			scheduled_at: at("2026-11-13T03:00:00Z"),
			late: false,
			next: Some(at("2026-11-13T04:00:00Z")),
		}
	);
}

#[rstest]
#[case::interval(Schedule::Interval { every_seconds: 60 })]
#[case::cron(cron("* * * * *", "UTC"))]
fn catch_up_uses_the_latest_tick_after_more_than_one_hundred_thousand_misses(
	#[case] trigger: Schedule,
) {
	let due = at("2025-01-01T00:00:00Z");
	let timing = Timing {
		trigger: Some(trigger),
		anchor: due,
		max_lateness_seconds: 5,
	};
	let claim = timing
		.claim(due, at("2025-05-01T00:00:10Z"))
		.unwrap()
		.unwrap();
	assert_eq!(claim.scheduled_at, at("2025-05-01T00:00:00Z"));
	assert_eq!(claim.next, Some(at("2025-05-01T00:01:00Z")));
	assert!(claim.late);
	assert_eq!(
		claim.skipped_mark().as_deref(),
		Some("catch_up: >= 100000 skipped ticks")
	);
}

#[test]
fn catch_up_counts_coalesced_daylight_saving_ticks_once() {
	let due = at("2026-03-08T07:00:00Z");
	let timing = Timing {
		trigger: Some(cron("0,30 2,3 * * *", "America/New_York")),
		anchor: due,
		max_lateness_seconds: 600,
	};
	let claim = timing
		.claim(due, at("2026-03-08T07:31:00Z"))
		.unwrap()
		.unwrap();
	assert_eq!(claim.scheduled_at, at("2026-03-08T07:30:00Z"));
	assert_eq!(claim.skipped, 1);
	assert!(!claim.late);
}

#[rstest]
fn a_tick_later_than_the_maximum_lateness_is_skipped() {
	// Arrange
	let timing = Timing {
		trigger: Some(cron("0 9 * * *", "UTC")),
		anchor: at("2026-11-13T00:00:00Z"),
		max_lateness_seconds: 600,
	};
	// Act
	let claim = timing
		.claim(at("2026-11-13T09:00:00Z"), at("2026-11-13T09:30:00Z"))
		.unwrap()
		.unwrap();
	// Assert
	assert!(claim.late);
	assert_eq!(claim.scheduled_at, at("2026-11-13T09:00:00Z"));
	assert_eq!(claim.next, Some(at("2026-11-14T09:00:00Z")));
}

#[rstest]
fn nothing_is_claimed_before_the_tick() {
	// Arrange
	let timing = Timing {
		trigger: Some(Schedule::Interval { every_seconds: 900 }),
		anchor: at("2026-11-13T00:00:00Z"),
		max_lateness_seconds: 600,
	};
	// Act + Assert
	assert_eq!(
		timing
			.claim(at("2026-11-13T00:15:00Z"), at("2026-11-13T00:14:59Z"))
			.unwrap(),
		None
	);
}

#[test]
fn an_off_grid_interval_waits_for_the_next_tick_and_counts_only_grid_ticks() {
	let timing = Timing {
		trigger: Some(Schedule::Interval { every_seconds: 60 }),
		anchor: at("2026-11-13T00:00:00Z"),
		max_lateness_seconds: 10,
	};
	let due = timing.anchor + Duration::microseconds(1);
	let first = timing.anchor + Duration::minutes(1);
	assert_eq!(timing.scheduled_due(due).unwrap(), first);
	assert_eq!(
		timing
			.claim(due, first - Duration::microseconds(1))
			.unwrap(),
		None
	);

	let claim = timing
		.claim(due, first + Duration::minutes(2))
		.unwrap()
		.unwrap();
	assert_eq!(claim.scheduled_at, first + Duration::minutes(2));
	assert_eq!(claim.skipped, 2);
	assert_eq!(claim.next, Some(first + Duration::minutes(3)));
}

#[rstest]
fn jitter_is_hidden_bounded_and_stable() {
	// Arrange
	let ids: Vec<Uuid> = (0..200).map(|_| Uuid::new_v4()).collect();
	// Act + Assert
	for id in ids {
		let jitter = jitter_seconds(id);
		assert!((0..=MAX_JITTER_SECONDS).contains(&jitter));
		assert_eq!(jitter, jitter_seconds(id));
	}
}

/// A stored interval that nobody may set any more never divides by zero or runs backwards.
#[rstest]
#[case::none(0)]
#[case::backwards(-60)]
#[case::more_than_a_year(MAX_INTERVAL_SECONDS + 1)]
fn an_interval_is_between_one_second_and_one_year(#[case] every_seconds: i64) {
	let now = at("2026-11-13T10:00:00Z");
	let trigger = Schedule::Interval { every_seconds };
	let timing = Timing {
		trigger: Some(trigger.clone()),
		anchor: now,
		max_lateness_seconds: DEFAULT_MAX_LATENESS_SECONDS,
	};
	assert!(matches!(trigger.validate(now), Err(Error::Invalid(_))));
	let next = trigger.next_after(now, now);
	assert!(matches!(next, Err(Error::Invalid(_))));
	let claimed = timing.claim(now, now + Duration::hours(1));
	assert!(matches!(claimed, Err(Error::Invalid(_))));
}

/// Its trigger was taken away after the scheduler had read the Duty.
#[rstest]
fn a_duty_without_a_schedule_has_no_tick() {
	let now = at("2026-11-13T10:00:00Z");
	let timing = Timing {
		trigger: None,
		anchor: now,
		max_lateness_seconds: DEFAULT_MAX_LATENESS_SECONDS,
	};
	assert_eq!(timing.claim(now, now).unwrap(), None);
}
