//! How the Runs of the whole deployment are doing, as metrics (ADR 0293). The `Monitoring` screen
//! shows the same for one Workspace. Every label has a few fixed values. None names a Run or a
//! Task.
use aidash_application::{
	Result,
	coordination::{CountedCall, RunCensus, WorkspaceState},
};
use aidash_domain::{
	HarnessKind, RunActivityKind, RunAlertKind, RunCondition, RunId,
	budgets::{Purpose, ReservationState},
	ids::NoticeId,
	notice::NoticeException,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub(super) const NOTICE_SECONDS: &str = "aidash_notice_delivery_duration_seconds";
pub(super) const NOTICE_BOUNDS: &[f64] = &[
	0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

pub(crate) fn deferred(context: &Value) -> u64 {
	context["acp"]["open"]["deferred_urgent_count"]
		.as_u64()
		.unwrap_or_default()
}

pub(crate) fn presentation_latency(payload: &Map<String, Value>) -> Option<i64> {
	let presented = payload.get("presented_at").is_some_and(Value::is_string)
		|| payload
			.get("delivery_state")
			.is_some_and(|s| s == "presented");
	payload
		.get("latency_ms")?
		.as_i64()
		.filter(|ms| presented && *ms >= 0)
}

pub(super) const REPLY_SECONDS: &str = "aidash_model_reply_duration_seconds";
/// A reply takes from a second to many minutes. An alert begins at five of them.
pub(super) const REPLY_BOUNDS: &[f64] = &[
	0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
];

/// What one transaction brought to an end. Nothing of it counts unless that is committed.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Counted {
	calls: Vec<CountedCall>,
	/// The harness, how it ended and how long it took.
	replies: Vec<(HarnessKind, ReservationState, Duration)>,
	/// Input and output tokens.
	tokens: BTreeMap<Purpose, (u64, u64)>,
	cost: BTreeMap<Purpose, u64>,
	deliveries: BTreeMap<(RunId, NoticeId), i64>,
	interruptions: u64,
	downgrades: u64,
	deferrals: u64,
}

impl Counted {
	pub(crate) fn between(
		before: &WorkspaceState,
		state: &WorkspaceState,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let mut counted = Self::default();
		for task in state.tasks.values() {
			let prior = before.tasks.get(&task.task.id);
			// The cancellation and the later presentation both mention the interruption.
			// Only the first commit changes the durable Inbox.
			for (run, inbox) in &task.inboxes {
				let was = prior.and_then(|t| t.inboxes.get(run));
				counted.interruptions += inbox
					.interruptions
					.len()
					.saturating_sub(was.map_or(0, |i| i.interruptions.len()))
					as u64;
				for (seq, outcome) in &inbox.exceptions {
					if matches!(outcome, NoticeException::Downgraded { .. })
						&& !matches!(
							was.and_then(|i| i.exceptions.get(seq)),
							Some(NoticeException::Downgraded { .. })
						) {
						counted.downgrades += 1;
					}
				}
			}
			for (run, context) in &task.contexts {
				let old = prior.and_then(|t| t.contexts.get(run)).map_or(0, deferred);
				counted.deferrals += deferred(context).saturating_sub(old);
			}
			for step in &task.activities {
				if step.activity_kind == RunActivityKind::NoticeDelivered
					&& let Some(ms) = presentation_latency(&step.payload)
					&& let Some(id) = step
						.payload
						.get("notice_id")
						.and_then(Value::as_str)
						.and_then(|s| s.parse().ok())
				{
					counted.deliveries.entry((step.run_id, id)).or_insert(ms);
				}
			}
			counted.calls.extend(&task.counted_calls);
			counted.replies.extend(
				task.counted_replies
					.iter()
					.map(|reply| (reply.harness, ReservationState::Completed, reply.took)),
			);
		}
		for (id, call) in &state.reservations {
			let former = before.reservations.get(id);
			let was_open = former.is_none_or(|call| call.state == ReservationState::Dispatched);
			let is_open = call.state == ReservationState::Dispatched;
			if was_open && !is_open && !before.is_whole_turn(call)? {
				let run = state.task(call.task_id)?.run(call.run_id)?;
				let harness = state
					.harness_kind(run)
					.unwrap_or(HarnessKind::InternalModel);
				let took = call.settled_at.unwrap_or(now) - call.created_at;
				counted.replies.push((harness, call.state, took));
			}
			let spent = |call: &aidash_domain::budgets::Reservation| {
				u64::try_from(call.actual_nanocredits.unwrap_or_default()).unwrap_or_default()
			};
			let more = spent(call).saturating_sub(former.map(spent).unwrap_or_default());
			if more > 0 {
				*counted.cost.entry(call.purpose).or_default() += more;
			}
			let used = |state: &WorkspaceState| {
				let usage = state.inference_usage.get(id);
				let input = usage.and_then(|usage| usage.input_tokens);
				let output = usage.and_then(|usage| usage.output_tokens);
				(input.unwrap_or_default(), output.unwrap_or_default())
			};
			let (known, all) = (used(before), used(state));
			let more = (all.0.saturating_sub(known.0), all.1.saturating_sub(known.1));
			if more != (0, 0) {
				let tokens = counted.tokens.entry(call.purpose).or_default();
				tokens.0 += more.0;
				tokens.1 += more.1;
			}
		}
		Ok(counted)
	}

	pub(crate) fn record(self) {
		for ms in self.deliveries.into_values() {
			metrics::histogram!(NOTICE_SECONDS).record(ms as f64 / 1000.0);
		}
		for (name, count) in [
			("aidash_notice_interruptions_total", self.interruptions),
			("aidash_notice_downgrades_total", self.downgrades),
			("aidash_notice_deferrals_total", self.deferrals),
		] {
			if count > 0 {
				metrics::counter!(name).increment(count);
			}
		}
		for call in self.calls {
			let outcome = if call.failed { "failed" } else { "succeeded" };
			metrics::counter!(
				"aidash_tool_calls_total",
				"harness_kind" => call.harness.as_str(),
				"tool_kind" => call.kind.as_str(),
				"outcome" => outcome,
			)
			.increment(1);
		}
		for (harness, outcome, took) in self.replies {
			metrics::histogram!(
				REPLY_SECONDS,
				"harness_kind" => harness.as_str(),
				"outcome" => outcome.as_str(),
			)
			.record(took.to_std().unwrap_or_default());
		}
		for (purpose, (input, output)) in self.tokens {
			for (direction, tokens) in [("input", input), ("output", output)] {
				metrics::counter!(
					"aidash_inference_tokens_total",
					"direction" => direction,
					"purpose" => purpose.as_str(),
				)
				.increment(tokens);
			}
		}
		for (purpose, cost) in self.cost {
			metrics::counter!(
				"aidash_inference_cost_nanocredits_total",
				"purpose" => purpose.as_str(),
			)
			.increment(cost);
		}
	}
}

/// Older surveys combine every wait into one phase. They cannot report a Peer Wait count.
pub(crate) trait Census {
	fn counts(&self) -> (&RunCensus, Option<u64>);
}

impl Census for RunCensus {
	fn counts(&self) -> (&RunCensus, Option<u64>) {
		(self, None)
	}
}

impl Census for (RunCensus, u64) {
	fn counts(&self) -> (&RunCensus, Option<u64>) {
		(&self.0, Some(self.1))
	}
}

/// Every Worker counts the Runs of the whole deployment, so take the largest of their values and
/// not the sum. What nobody does any more has to fall back to zero, so each series is always set.
pub(crate) fn record_census(census: &impl Census) {
	let (census, peers) = census.counts();
	if let Some(peers) = peers {
		metrics::gauge!("aidash_peer_waiting_runs").set(peers as f64);
	}
	for condition in RunCondition::ALL {
		for harness in HarnessKind::ALL {
			let count = census.runs.get(&(*condition, *harness)).copied();
			metrics::gauge!(
				"aidash_runs_active",
				"phase" => condition.as_str(),
				"harness_kind" => harness.as_str(),
			)
			.set(count.unwrap_or_default() as f64);
		}
	}
	for kind in RunAlertKind::ALL {
		let count = census.alerts.get(kind).copied();
		metrics::gauge!("aidash_run_alerts_active", "kind" => kind.as_str())
			.set(count.unwrap_or_default() as f64);
	}
}

#[cfg(test)]
mod tests;
