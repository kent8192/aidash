//! What the charts of the `Monitoring` screen show, worked out from rows that were read before.
use aidash_domain::{
	RunCondition, TaskId,
	budgets::{Charge, Reservation},
	ids::RunId,
	run_activity::TOLD_AGAIN,
};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use std::collections::BTreeMap;
use uuid::Uuid;

/// A Run that a peak or an alert leads to.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct RunLink {
	pub task_id: TaskId,
	pub task_title: String,
	pub run_id: RunId,
	pub agent_id: String,
}

type Runs = BTreeMap<RunId, RunLink>;

/// `run` was in this condition from then on. It is `None` once the Run has ended.
#[derive(Clone, Debug)]
pub(super) struct Condition {
	pub run: RunId,
	pub since: DateTime<Utc>,
	pub is: Option<RunCondition>,
}

/// One call of a tool.
#[derive(Clone, Debug)]
pub(super) struct Call {
	pub run: RunId,
	pub tool: String,
	pub is_external: bool,
	pub has_failed: bool,
	pub opened_at: DateTime<Utc>,
	/// `None` while it goes on.
	pub closed_at: Option<DateTime<Utc>>,
}

/// One turn of an External Agent.
#[derive(Clone, Debug)]
pub(super) struct Turn {
	pub run: RunId,
	pub operation: Option<Uuid>,
	pub since: DateTime<Utc>,
}

/// How long one reply of a model took, and when it came.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Sample {
	pub run: RunId,
	pub at: DateTime<Utc>,
	pub took: Duration,
}

/// The time that a chart covers, cut into equal parts at round times of the clock.
#[derive(Clone, Copy, Debug)]
pub(super) struct Window {
	pub start: DateTime<Utc>,
	width: Duration,
	buckets: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Bucket {
	bucket_start: DateTime<Utc>,
	bucket_end: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub(super) struct StateBucket {
	#[serde(flatten)]
	bucket: Bucket,
	ready: usize,
	running: usize,
	waiting: usize,
	stalled: usize,
	focus_run: Option<RunLink>,
}

#[derive(Debug, Serialize)]
pub(super) struct LatencyBucket {
	#[serde(flatten)]
	bucket: Bucket,
	sample_count: usize,
	p50_ms: Option<i64>,
	p95_ms: Option<i64>,
	slowest_run: Option<RunLink>,
}

#[derive(Debug, Serialize)]
pub(super) struct UsageBucket {
	#[serde(flatten)]
	bucket: Bucket,
	input_tokens: u64,
	output_tokens: u64,
	spent_nanocredits: i64,
	unknown_cost_calls: u64,
	included_calls: u64,
	top_run: Option<RunLink>,
}

#[derive(Debug, Serialize)]
pub(super) struct ToolFailure {
	tool_name: String,
	total_calls: usize,
	failed_calls: usize,
	failure_rate: f64,
	latest_failed_run: Option<RunLink>,
}

impl Window {
	const LONGEST_MINUTES: i64 = 10_080;
	const SHORTEST_MINUTES: i64 = 15;
	/// Widths in minutes that end at round times. The first one that fits is taken.
	const WIDTHS: [i64; 10] = [1, 2, 5, 10, 15, 30, 60, 120, 180, 240];
	const MOST_BUCKETS: i64 = 48;

	pub(super) fn clamp(minutes: i64) -> i64 {
		minutes.clamp(Self::SHORTEST_MINUTES, Self::LONGEST_MINUTES)
	}

	/// The last part is the one that `now` is in.
	pub(super) fn of(minutes: i64, now: DateTime<Utc>) -> Self {
		let minutes = Self::clamp(minutes);
		let count = |width: i64| (minutes + width - 1) / width;
		let width = Self::WIDTHS
			.into_iter()
			.find(|width| count(*width) <= Self::MOST_BUCKETS)
			.unwrap_or(minutes);
		let seconds = width * 60;
		let into = Duration::seconds(now.timestamp().rem_euclid(seconds))
			+ Duration::nanoseconds(now.timestamp_subsec_nanos().into());
		let width_in_time = Duration::seconds(seconds);
		let buckets = usize::try_from(count(width)).unwrap_or_default();
		Self {
			start: now
				- into - width_in_time * i32::try_from(buckets.saturating_sub(1)).unwrap_or(0),
			width: width_in_time,
			buckets,
		}
	}

	pub(super) fn bucket_minutes(&self) -> i64 {
		self.width.num_minutes()
	}

	fn index(&self, at: DateTime<Utc>) -> Option<usize> {
		let since = at - self.start;
		if since < Duration::zero() {
			return None;
		}
		let index = usize::try_from(since.num_seconds() / self.width.num_seconds()).ok()?;
		(index < self.buckets).then_some(index)
	}

	fn bucket(&self, index: usize) -> Bucket {
		let bucket_start = self.start + self.width * i32::try_from(index).unwrap_or(i32::MAX);
		Bucket {
			bucket_start,
			bucket_end: bucket_start + self.width,
		}
	}

	/// `items` by the part of the window that they belong to.
	fn spread<T>(
		&self,
		items: impl Iterator<Item = T>,
		at: impl Fn(&T) -> Option<DateTime<Utc>>,
	) -> Vec<Vec<T>> {
		let mut parts: Vec<_> = (0..self.buckets).map(|_| Vec::new()).collect();
		for item in items {
			if let Some(index) = at(&item).and_then(|at| self.index(at)) {
				parts[index].push(item);
			}
		}
		parts
	}

	/// How many Runs were in each condition. A Run counts once in each part of the window: as
	/// stalled if it was that at any time, else by what it was for longest. `conditions` are in the
	/// order of their time for each Run.
	pub(super) fn states(
		&self,
		conditions: &[Condition],
		runs: &Runs,
		now: DateTime<Utc>,
	) -> Vec<StateBucket> {
		let mut by_run: BTreeMap<RunId, Vec<&Condition>> = BTreeMap::new();
		for condition in conditions {
			by_run.entry(condition.run).or_default().push(condition);
		}
		let mut buckets: Vec<_> = (0..self.buckets)
			.map(|index| StateBucket {
				bucket: self.bucket(index),
				ready: 0,
				running: 0,
				waiting: 0,
				stalled: 0,
				focus_run: None,
			})
			.collect();
		let mut focus: Vec<Option<(u8, Duration)>> = vec![None; self.buckets];
		for (run, past) in &by_run {
			let mut shares = vec![BTreeMap::<RunCondition, Duration>::new(); self.buckets];
			for (index, condition) in past.iter().enumerate() {
				let Some(is) = condition.is else { continue };
				let until = past.get(index + 1).map_or(now, |next| next.since).min(now);
				let mut at = condition.since.max(self.start);
				while let Some(part) = self.index(at).filter(|_| at < until) {
					let end = self.bucket(part).bucket_end.min(until);
					*shares[part].entry(is).or_insert_with(Duration::zero) += end - at;
					at = end;
				}
			}
			for (part, share) in shares.iter().enumerate() {
				let longest = share.iter().max_by_key(|(_, lasted)| **lasted);
				let stalled = share.get_key_value(&RunCondition::Stalled);
				let Some((is, lasted)) = stalled.or(longest) else {
					continue;
				};
				let bucket = &mut buckets[part];
				let (count, weight) = match is {
					RunCondition::Ready => (&mut bucket.ready, 0),
					RunCondition::Running => (&mut bucket.running, 1),
					RunCondition::Waiting => (&mut bucket.waiting, 2),
					RunCondition::Stalled => (&mut bucket.stalled, 3),
				};
				*count += 1;
				let rank = Some((weight, *lasted));
				if rank > focus[part]
					&& let Some(link) = runs.get(run)
				{
					focus[part] = rank;
					bucket.focus_run = Some(link.clone());
				}
			}
		}
		buckets
	}

	/// How long the models took to reply.
	pub(super) fn latencies(&self, replies: &[Sample], runs: &Runs) -> Vec<LatencyBucket> {
		self.spread(replies.iter(), |reply| Some(reply.at))
			.into_iter()
			.enumerate()
			.map(|(index, mut replies)| {
				replies.sort_by_key(|reply| reply.took);
				let percentile = |percent: usize| {
					// The smallest one that so many percent do not exceed.
					let rank = (replies.len() * percent).div_ceil(100).max(1);
					Some(replies.get(rank - 1)?.took.num_milliseconds().max(0))
				};
				LatencyBucket {
					bucket: self.bucket(index),
					sample_count: replies.len(),
					p50_ms: percentile(50),
					p95_ms: percentile(95),
					slowest_run: replies
						.last()
						.and_then(|reply| runs.get(&reply.run))
						.cloned(),
				}
			})
			.collect()
	}

	/// What the model calls took. Each comes with its input and output tokens.
	pub(super) fn usage(
		&self,
		settled: &[(Reservation, u64, u64)],
		runs: &Runs,
	) -> Vec<UsageBucket> {
		self.spread(settled.iter(), |(call, ..)| {
			Some(call.settled_at.unwrap_or(call.created_at))
		})
		.into_iter()
		.enumerate()
		.map(|(index, calls)| {
			let mut bucket = UsageBucket {
				bucket: self.bucket(index),
				input_tokens: 0,
				output_tokens: 0,
				spent_nanocredits: 0,
				unknown_cost_calls: 0,
				included_calls: 0,
				top_run: None,
			};
			let mut by_run: BTreeMap<RunId, (u64, i64, u64)> = BTreeMap::new();
			for (call, input, output) in calls {
				let (spent, uncounted) = match call.charge() {
					Charge::Known { nanocredits } => (nanocredits, 0),
					Charge::Unknown => {
						bucket.unknown_cost_calls = bucket.unknown_cost_calls.saturating_add(1);
						(0, 1)
					}
					Charge::Included => {
						bucket.included_calls = bucket.included_calls.saturating_add(1);
						(0, 1)
					}
					Charge::Pending => (0, 0),
				};
				bucket.input_tokens = bucket.input_tokens.saturating_add(*input);
				bucket.output_tokens = bucket.output_tokens.saturating_add(*output);
				bucket.spent_nanocredits = bucket.spent_nanocredits.saturating_add(spent);
				let run = by_run.entry(call.run_id).or_default();
				run.0 = run.0.saturating_add(*input).saturating_add(*output);
				run.1 = run.1.saturating_add(spent);
				run.2 = run.2.saturating_add(uncounted);
			}
			bucket.top_run = by_run
				.iter()
				.filter(|(_, used)| **used > (0, 0, 0))
				.max_by_key(|(_, used)| **used)
				.and_then(|(run, _)| runs.get(run))
				.cloned();
			bucket
		})
		.collect()
	}
}

/// Fill in stalls that follow from `last_progress_at` alone when no Worker has written a row yet.
pub(super) fn add_derived_stalls(
	conditions: &mut Vec<Condition>,
	stalled: &[(RunId, DateTime<Utc>)],
) {
	for &(run, stall_at) in stalled {
		match conditions.iter_mut().rev().find(|c| c.run == run) {
			Some(last) if last.is == Some(RunCondition::Running) => {
				if stall_at <= last.since {
					last.is = Some(RunCondition::Stalled);
				} else {
					conditions.push(Condition {
						run,
						since: stall_at,
						is: Some(RunCondition::Stalled),
					});
				}
			}
			None => conditions.push(Condition {
				run,
				since: stall_at,
				is: Some(RunCondition::Stalled),
			}),
			_ => {}
		}
	}
}

/// The replies that no reservation measures: how long a harness that is signed in with a plan did
/// nothing between two of its tools but wait for its model. The first wait of a turn holds the
/// start of the harness as well, so it does not count.
pub(super) fn replies_between_calls(calls: &[Call], turns: &[Turn]) -> Vec<Sample> {
	let mut calls: Vec<_> = calls.iter().filter(|call| call.is_external).collect();
	calls.sort_by_key(|call| (call.run, call.opened_at));
	let mut replies = Vec::new();
	for calls in calls.chunk_by(|a, b| a.run == b.run) {
		let mut idle_since: Option<DateTime<Utc>> = None;
		let mut before: Option<&Call> = None;
		let mut is_busy = false;
		for &call in calls {
			let is_new_turn = before.is_some_and(|before| {
				turns.iter().any(|turn| {
					turn.run == call.run
						&& turn.since > before.opened_at
						&& turn.since <= call.opened_at
				})
			});
			if is_new_turn {
				(idle_since, is_busy) = (None, false);
			}
			if let Some(since) = idle_since.filter(|since| !is_busy && call.opened_at > *since) {
				replies.push(Sample {
					run: call.run,
					at: call.opened_at,
					took: call.opened_at - since,
				});
			}
			idle_since = idle_since.max(call.closed_at);
			is_busy |= call.closed_at.is_none();
			before = Some(call);
		}
	}
	replies
}

/// How often each tool failed, the least reliable first.
pub(super) fn tool_failures(calls: &[Call], runs: &Runs) -> Vec<ToolFailure> {
	let mut tools: BTreeMap<&str, Vec<&Call>> = BTreeMap::new();
	for call in calls {
		// Aidash has recorded those of its own server itself.
		if call.closed_at.is_some() && !call.tool.starts_with(TOLD_AGAIN) {
			tools.entry(&call.tool).or_default().push(call);
		}
	}
	let mut failures: Vec<_> = tools
		.into_iter()
		.map(|(tool, calls)| {
			let failed: Vec<_> = calls.iter().filter(|call| call.has_failed).collect();
			ToolFailure {
				tool_name: tool.to_owned(),
				total_calls: calls.len(),
				failed_calls: failed.len(),
				failure_rate: failed.len() as f64 / calls.len() as f64,
				latest_failed_run: failed
					.iter()
					.max_by_key(|call| call.closed_at)
					.and_then(|call| runs.get(&call.run))
					.cloned(),
			}
		})
		.collect();
	failures.sort_by(|a, b| {
		b.failure_rate
			.total_cmp(&a.failure_rate)
			.then(b.failed_calls.cmp(&a.failed_calls))
			.then(b.total_calls.cmp(&a.total_calls))
	});
	failures
}

#[cfg(test)]
mod tests;
