//! A paid call of a model, by Aidash's own loop or by an External Agent through the gateway.
//!
//! It is written down before it leaves and settled under the same attempt, whoever holds the Run by
//! then. Both ends are recorded.
use aidash_application::{
	Error, Result,
	coordination::{InferenceRoute, WorkspaceState},
};
use aidash_domain::{
	budgets::{NewReservation, ReservationState, Reserved},
	ids::AttemptId,
	judgment::JudgmentRefusal,
	provider::usage::UsageOutcome,
	refusal::WorkRefusal,
	run_activity::{ActivityUsage, NewActivity, RunActivityKind},
	tool::ReceiptRefusal,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

fn payload(attempt: AttemptId) -> Map<String, Value> {
	Map::from_iter([("attempt_id".to_owned(), json!(attempt))])
}

/// Only `Ok` lets the call leave.
pub(crate) fn begin(
	state: &mut WorkspaceState,
	new: NewReservation,
	route: InferenceRoute,
	now: DateTime<Utc>,
) -> Result<()> {
	let (attempt, auth) = (new.attempt_id, new.authority);
	let label = route.model.clone();
	if !matches!(
		state.reserve_inference(new, route, now)?,
		Reserved::Fresh(_)
	) {
		return Err(Error::Conflict("inference was already begun".into()));
	}
	state.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: RunActivityKind::DispatchStarted,
			label,
			status: None,
			started_at: now,
			finished_at: None,
			usage: ActivityUsage::default(),
			payload: payload(attempt),
		},
	)
}

/// A repeated settlement changes nothing.
pub(crate) fn settle(
	state: &mut WorkspaceState,
	attempt: AttemptId,
	outcome: UsageOutcome,
	now: DateTime<Utc>,
) -> Result<()> {
	let missing = || Error::NotFound("Inference attempt".into());
	let before = state
		.reservations
		.get(&attempt)
		.ok_or_else(missing)?
		.clone();
	let mut label = state
		.inference_usage
		.get(&attempt)
		.ok_or_else(missing)?
		.route
		.model
		.clone();
	let mut usage = ActivityUsage::default();
	let status = outcome.as_str();
	match outcome {
		UsageOutcome::Rejected { .. } => {
			state.release_unsent(attempt, now)?;
		}
		UsageOutcome::Unknown => state.mark_unknown(attempt)?,
		UsageOutcome::Completed(report) => {
			usage.input_tokens = report.input_tokens;
			usage.output_tokens = report.output_tokens;
			if let Some(model) = report
				.provider_identity
				.as_ref()
				.and_then(|identity| identity.reported_model.clone())
			{
				label = model;
			}
			state.record_usage(attempt, report, now)?;
			usage.cost_nanocredits = state.reservations[&attempt].actual_nanocredits;
		}
	}
	if before.state != ReservationState::Dispatched {
		return Ok(());
	}
	state.record_activity(
		before.task_id,
		before.run_id,
		NewActivity {
			kind: RunActivityKind::DispatchFinished,
			label,
			status: Some(status.into()),
			started_at: before.created_at,
			finished_at: Some(now),
			usage,
			payload: payload(attempt),
		},
	)
}

/// Whether a judge has used up the calls that one judgment may make.
pub(crate) fn is_out_of_calls(error: &Error) -> bool {
	matches!(
		error,
		Error::ToolRefused(reason) if matches!(
			reason.as_ref(),
			ReceiptRefusal::Work(WorkRefusal::Judgment(JudgmentRefusal::AllowanceUsed { .. }))
		)
	)
}
