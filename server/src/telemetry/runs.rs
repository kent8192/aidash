//! How the Runs of the whole deployment are doing, as metrics (ADR 0293). The `Monitoring` screen
//! shows the same for one Workspace. Every label has a few fixed values. None names a Run or a
//! Task.
use aidash_application::{
	Result,
	coordination::{CountedCall, RunCensus, WorkspaceState},
};
use aidash_domain::{
	HarnessKind, RunAlertKind, RunCondition,
	budgets::{Purpose, ReservationState},
};
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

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
}

impl Counted {
	pub(crate) fn between(
		before: &WorkspaceState,
		state: &WorkspaceState,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let mut counted = Self::default();
		for task in state.tasks.values() {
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

/// Every Worker counts the Runs of the whole deployment, so take the largest of their values and
/// not the sum. What nobody does any more has to fall back to zero, so each series is always set.
pub(crate) fn record_census(census: &RunCensus) {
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
