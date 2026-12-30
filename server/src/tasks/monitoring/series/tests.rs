use super::*;
use aidash_domain::budgets::{BudgetMonth, Payment, Purpose, ReservationState};
use rstest::rstest;

/// 2026-12-30 12:00 UTC.
fn at(minutes: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(1_798_632_000, 0).unwrap() + Duration::minutes(minutes)
}

fn run(id: u128) -> RunId {
	Uuid::from_u128(id).into()
}

fn runs() -> Runs {
	(1..=4)
		.map(|id| {
			let link = RunLink {
				task_id: Uuid::from_u128(9).into(),
				task_title: "Read".into(),
				run_id: run(id),
				agent_id: "peer".into(),
			};
			(run(id), link)
		})
		.collect()
}

fn led_to(link: &Option<RunLink>) -> Option<RunId> {
	link.as_ref().map(|link| link.run_id)
}

#[rstest]
#[case::shortest(1, 1, 15)]
#[case::hour(60, 2, 30)]
#[case::usual(360, 10, 36)]
#[case::day(1440, 30, 48)]
#[case::longest(1_000_000, 240, 42)]
fn a_window_has_a_few_parts_that_begin_at_round_times(
	#[case] asked: i64,
	#[case] width: i64,
	#[case] buckets: usize,
) {
	let now = at(0) + Duration::milliseconds(61_500);
	let window = Window::of(asked, now);
	assert_eq!((window.bucket_minutes(), window.buckets), (width, buckets));
	let last = window.bucket(buckets - 1);
	assert!(last.bucket_start <= now && now < last.bucket_end);
	assert_eq!(last.bucket_start.timestamp() % (width * 60), 0);
	assert_eq!(last.bucket_start.timestamp_subsec_nanos(), 0);
	assert_eq!(window.index(now), Some(buckets - 1));
	assert_eq!(window.index(window.start), Some(0));
	assert_eq!(window.index(window.start - Duration::seconds(1)), None);
	assert_eq!(window.index(last.bucket_end), None);
}

/// The window here has parts of ten minutes, and the last one began at 12:00.
#[test]
fn a_run_counts_once_in_each_part_by_what_it_was_for_longest() {
	let is = |id, minute, is| Condition {
		run: run(id),
		since: at(minute),
		is,
	};
	let conditions = [
		// It began long before the window did and never changed.
		is(1, -1000, Some(RunCondition::Waiting)),
		is(2, -15, Some(RunCondition::Ready)),
		is(2, -13, Some(RunCondition::Running)),
		is(2, -8, Some(RunCondition::Stalled)),
		is(2, -7, Some(RunCondition::Running)),
		is(2, 3, None),
		is(3, 2, Some(RunCondition::Ready)),
	];
	let now = at(5);
	let states = Window::of(360, now).states(&conditions, &runs(), now);
	let seen = |index: usize| {
		let part = &states[index];
		(
			(part.ready, part.running, part.waiting, part.stalled),
			led_to(&part.focus_run),
		)
	};
	assert_eq!(states.len(), 36);
	assert_eq!(seen(0), ((0, 0, 1, 0), Some(run(1))));
	assert_eq!(seen(33), ((0, 1, 1, 0), Some(run(1))), "11:40 to 11:50");
	assert_eq!(
		seen(34),
		((0, 0, 1, 1), Some(run(2))),
		"stalled for one minute"
	);
	assert_eq!(seen(35), ((1, 1, 1, 0), Some(run(1))));
}

#[test]
fn a_slow_reply_shows_in_the_percentile_and_leads_to_its_run() {
	let reply = |id, seconds| Sample {
		run: run(id),
		at: at(1),
		took: Duration::seconds(seconds),
	};
	let mut replies: Vec<_> = (1..=19).map(|seconds| reply(1, seconds)).collect();
	replies.push(reply(2, 300));
	let latencies = Window::of(360, at(5)).latencies(&replies, &runs());
	let last = latencies.last().unwrap();
	assert_eq!(last.sample_count, 20);
	assert_eq!((last.p50_ms, last.p95_ms), (Some(10_000), Some(19_000)));
	assert_eq!(led_to(&last.slowest_run), Some(run(2)));
	let none = &latencies[0];
	assert_eq!(
		(none.sample_count, none.p50_ms, none.p95_ms),
		(0, None, None)
	);
	assert!(none.slowest_run.is_none());

	let one = Window::of(360, at(5)).latencies(&replies[..1], &runs());
	assert_eq!(one[35].p95_ms, Some(1_000));
}

#[test]
fn usage_adds_up_and_leads_to_whoever_used_most() {
	let call = |id, minute, payment, state, spent: Option<i64>| Reservation {
		attempt_id: Uuid::from_u128(minute as u128 + id * 1000).into(),
		tenant_id: Uuid::from_u128(5).into(),
		workspace_id: Uuid::from_u128(6).into(),
		task_id: Uuid::from_u128(9).into(),
		run_id: run(id),
		execution_generation: 1.try_into().unwrap(),
		purpose: Purpose::Participant,
		month: BudgetMonth::of(at(0)),
		request_digest: String::new(),
		payment,
		state,
		actual_nanocredits: spent,
		created_at: at(minute),
		settled_at: (state == ReservationState::Completed).then(|| at(minute)),
	};
	let settled = [
		(
			call(
				1,
				1,
				Payment::Metered,
				ReservationState::Completed,
				Some(70),
			),
			100,
			10,
		),
		(
			call(
				2,
				2,
				Payment::Metered,
				ReservationState::Completed,
				Some(20),
			),
			90,
			5,
		),
		(
			call(
				2,
				3,
				Payment::Metered,
				ReservationState::Completed,
				Some(10),
			),
			90,
			5,
		),
		(
			call(1, 4, Payment::Metered, ReservationState::Unknown, None),
			0,
			0,
		),
		(
			call(2, 4, Payment::Included, ReservationState::Completed, None),
			0,
			0,
		),
		(
			call(
				3,
				100,
				Payment::Metered,
				ReservationState::Completed,
				Some(5),
			),
			1,
			1,
		),
	];
	let usage = Window::of(360, at(5)).usage(&settled, &runs());
	let last = usage.last().unwrap();
	assert_eq!((last.input_tokens, last.output_tokens), (280, 20));
	assert_eq!(last.spent_nanocredits, 100);
	assert_eq!(last.unknown_cost_calls, 1);
	assert_eq!(last.included_calls, 1);
	assert_eq!(led_to(&last.top_run), Some(run(2)));
	assert_eq!(usage[0].input_tokens, 0);
	assert_eq!(usage[0].unknown_cost_calls, 0);
	assert!(usage[0].top_run.is_none());
}

#[test]
fn derived_stalls_show_in_state_buckets_without_a_worker_row() {
	let mut conditions = vec![Condition {
		run: run(1),
		since: at(-20),
		is: Some(RunCondition::Running),
	}];
	add_derived_stalls(&mut conditions, &[(run(1), at(-5))]);
	let states = Window::of(360, at(5)).states(&conditions, &runs(), at(5));
	// 11:40..11:50 was Running for 10m; 11:50..12:00 became Stalled at 11:55; 12:00..12:05 Stalled.
	assert_eq!((states[33].running, states[33].stalled), (1, 0));
	assert_eq!((states[34].running, states[34].stalled), (0, 1));
	assert_eq!((states[35].running, states[35].stalled), (0, 1));
}

fn call(id: u128, tool: &str, opened: i64, closed: Option<i64>) -> Call {
	Call {
		run: run(id),
		tool: tool.into(),
		is_external: true,
		has_failed: false,
		opened_at: at(opened),
		closed_at: closed.map(at),
	}
}

/// Nobody but the harness sees the replies of a model that is paid with a plan.
#[test]
fn between_two_tools_a_harness_waits_for_its_model() {
	let internal = Call {
		is_external: false,
		..call(3, "shell", 9, Some(10))
	};
	let calls = [
		call(1, "Bash", 2, Some(3)),
		// Two at the same time.
		call(1, "Read", 7, Some(20)),
		call(1, "Read", 8, Some(9)),
		call(1, "Edit", 11, Some(12)),
		// The next one begins once both are done.
		call(1, "Bash", 22, None),
		call(1, "Bash", 30, Some(31)),
		// Another turn. What the last one left open is over.
		call(1, "Bash", 45, Some(46)),
		call(1, "Bash", 49, Some(50)),
		internal.clone(),
		Call {
			opened_at: at(15),
			..internal
		},
	];
	let turn = |minute| Turn {
		run: run(1),
		operation: None,
		since: at(minute),
	};
	let replies = replies_between_calls(&calls, &[turn(0), turn(40)]);
	let took: Vec<_> = replies
		.iter()
		.map(|reply| (reply.at, reply.took.num_minutes()))
		.collect();
	assert_eq!(took, [(at(7), 4), (at(22), 2), (at(49), 3)]);
	assert!(replies.iter().all(|reply| reply.run == run(1)));
}

#[test]
fn the_tool_that_fails_most_often_comes_first() {
	let failed = |id, tool: &str, closed| Call {
		has_failed: true,
		..call(id, tool, 0, Some(closed))
	};
	let calls = [
		call(1, "Read", 0, Some(1)),
		failed(1, "Bash", 5),
		failed(2, "Bash", 7),
		call(1, "Bash", 0, Some(1)),
		call(1, "Bash", 0, Some(1)),
		// It goes on.
		call(1, "Bash", 0, None),
		// Aidash counts it as `work_claim`.
		failed(3, "mcp__aidash_coordination__work_claim", 8),
		failed(3, "work_claim", 8),
	];
	let failures = tool_failures(&calls, &runs());
	let seen: Vec<_> = failures
		.iter()
		.map(|tool| {
			(
				tool.tool_name.as_str(),
				(tool.failed_calls, tool.total_calls),
				tool.failure_rate,
				led_to(&tool.latest_failed_run),
			)
		})
		.collect();
	assert_eq!(
		seen,
		[
			("work_claim", (1, 1), 1.0, Some(run(3))),
			("Bash", (2, 4), 0.5, Some(run(2))),
			("Read", (0, 1), 0.0, None),
		]
	);
}
