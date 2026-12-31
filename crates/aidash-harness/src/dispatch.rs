//! A paid call of a model, by Aidash's own loop or by an External Agent through the gateway.
//!
//! It is written down before it leaves and settled under the same attempt, whoever holds the Run by
//! then. Both ends are recorded.
use aidash_application::{
	Error, Result,
	coordination::{InferenceRoute, WorkspaceState},
};
use aidash_domain::{
	budgets::{NewReservation, Reserved},
	external_agent::Harness,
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

/// A repeated settlement changes nothing. Whatever gives up a call records its end, so
/// [`WorkspaceState::mark_unknown`] does.
pub(crate) fn settle(
	state: &mut WorkspaceState,
	attempt: AttemptId,
	outcome: UsageOutcome,
	now: DateTime<Utc>,
) -> Result<()> {
	if outcome == UsageOutcome::Unknown {
		return state.mark_unknown(attempt, now);
	}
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
	let mut payload = payload(attempt);
	let mut usage = ActivityUsage::default();
	let status = outcome.as_str();
	// A bill, or the proof that nothing left, can come after the call was given up. It counts all
	// the same.
	let is_news = match outcome {
		UsageOutcome::Rejected { .. } => state.release_unsent(attempt, now)?,
		UsageOutcome::Unknown => false,
		UsageOutcome::Completed(report) => {
			usage.input_tokens = report.input_tokens;
			usage.output_tokens = report.output_tokens;
			if let Some(model) = report
				.provider_identity
				.as_ref()
				.and_then(|identity| identity.reported_model.clone())
			{
				payload.insert("reported_model".into(), json!(model));
				// Rows are summed by label, so both ends of a call keep the name of the Registry.
				// An External Agent that has not named its model yet is listed under its harness,
				// and then the provider knows more.
				if label.parse::<Harness>().is_ok() {
					label = model;
				}
			}
			let is_news = state.record_usage(attempt, report, now)?;
			usage.cost_nanocredits = state.reservations[&attempt].actual_nanocredits;
			is_news
		}
	};
	if !is_news {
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
			payload,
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

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::test_support::participants;
	use aidash_domain::{
		budgets::{Payment, Purpose},
		provider::usage::{ProviderCost, ProviderIdentity, ReportedUsage},
	};

	/// Regression: one model was counted as "GPT-6.1 Terra" when a call began and as
	/// "gpt-6.1-terra" when it ended.
	#[test]
	fn both_ends_of_a_call_have_the_label_of_the_registry() {
		let now = Utc::now();
		let (mut state, runs) = participants(1, now);
		let auth = runs[0];
		let attempt = AttemptId::from(uuid::Uuid::new_v4());
		let reservation = NewReservation {
			attempt_id: attempt,
			tenant_id: state.tenant.id,
			authority: auth,
			purpose: Purpose::Participant,
			request_digest: "b".repeat(64),
			payment: Payment::Included,
		};
		let route = InferenceRoute {
			model: "GPT-6.1 Terra".into(),
			connection_id: None,
		};
		begin(&mut state, reservation, route, now).unwrap();
		let report = ReportedUsage {
			input_tokens: Some(900),
			provider_identity: Some(ProviderIdentity {
				reported_model: Some("gpt-6.1-terra".into()),
				..Default::default()
			}),
			..Default::default()
		};
		settle(&mut state, attempt, UsageOutcome::Completed(report), now).unwrap();

		let rows = &state.tasks[&auth.task_id].activities;
		let labels: Vec<_> = rows
			.iter()
			.map(|row| (row.activity_kind, row.label.as_str()))
			.collect();
		assert_eq!(
			labels,
			[
				(RunActivityKind::DispatchStarted, "GPT-6.1 Terra"),
				(RunActivityKind::DispatchFinished, "GPT-6.1 Terra"),
			]
		);
		assert_eq!(rows[1].payload["attempt_id"], json!(attempt));
		assert_eq!(rows[1].payload["reported_model"], "gpt-6.1-terra");
		assert_eq!(rows[1].input_tokens, Some(900));
	}

	/// Each settlement that changes what is known of a call is shown, and none is shown twice.
	#[test]
	fn a_call_shows_every_end_that_corrects_the_last_one() {
		let now = Utc::now();
		let (mut state, runs) = participants(1, now);
		let auth = runs[0];
		let attempt = AttemptId::from(uuid::Uuid::new_v4());
		let reservation = NewReservation {
			attempt_id: attempt,
			tenant_id: state.tenant.id,
			authority: auth,
			purpose: Purpose::Participant,
			request_digest: "b".repeat(64),
			payment: Payment::Included,
		};
		let route = InferenceRoute {
			model: "reader".into(),
			connection_id: None,
		};
		begin(&mut state, reservation, route, now).unwrap();
		for outcome in [
			UsageOutcome::Unknown,
			UsageOutcome::not_dispatched(),
			UsageOutcome::Completed(ReportedUsage::default()),
			UsageOutcome::not_dispatched(),
		] {
			for _ in 0..2 {
				settle(&mut state, attempt, outcome.clone(), now).unwrap();
			}
		}
		let ends: Vec<_> = state.tasks[&auth.task_id]
			.activities
			.iter()
			.filter(|row| row.activity_kind == RunActivityKind::DispatchFinished)
			.map(|row| row.status.as_deref())
			.collect();
		assert_eq!(ends, [Some("unknown"), Some("rejected"), Some("completed")]);
	}

	/// Regression: a bill that came after the lease had run out was paid, but Graph View never
	/// showed it. It never showed the end of a call either that upkeep or a takeover gave up.
	#[test]
	fn a_call_that_is_given_up_ends_once_and_a_late_bill_is_recorded_once() {
		type GiveUp = fn(&mut WorkspaceState, AttemptId, DateTime<Utc>);
		let ways: [GiveUp; 2] = [
			|state, attempt, now| settle(state, attempt, UsageOutcome::Unknown, now).unwrap(),
			|state, attempt, now| {
				assert_eq!(state.reconcile_stale_dispatches(now).unwrap(), [attempt]);
			},
		];
		for give_up in ways {
			let begun = Utc::now();
			let (mut state, runs) = participants(1, begun);
			let auth = runs[0];
			let attempt = AttemptId::from(uuid::Uuid::new_v4());
			let reservation = NewReservation {
				attempt_id: attempt,
				tenant_id: state.tenant.id,
				authority: auth,
				purpose: Purpose::Participant,
				request_digest: "b".repeat(64),
				payment: Payment::Included,
			};
			let route = InferenceRoute {
				model: "reader".into(),
				connection_id: None,
			};
			begin(&mut state, reservation, route, begun).unwrap();
			let now = begun + chrono::Duration::days(1);
			give_up(&mut state, attempt, now);
			let later = now + chrono::Duration::minutes(1);
			settle(&mut state, attempt, UsageOutcome::Unknown, later).unwrap();
			assert!(state.reconcile_stale_dispatches(later).unwrap().is_empty());
			let report = ReportedUsage {
				input_tokens: Some(900),
				output_tokens: Some(5),
				cost: Some(ProviderCost {
					nanocredits: 40,
					upstream_nanocredits: None,
				}),
				..Default::default()
			};
			for _ in 0..2 {
				let outcome = UsageOutcome::Completed(report.clone());
				settle(&mut state, attempt, outcome, later).unwrap();
			}

			let finished: Vec<_> = state.tasks[&auth.task_id]
				.activities
				.iter()
				.filter(|row| row.activity_kind == RunActivityKind::DispatchFinished)
				.collect();
			let statuses: Vec<_> = finished.iter().map(|row| row.status.as_deref()).collect();
			assert_eq!(statuses, [Some("unknown"), Some("completed")]);
			for row in &finished {
				assert_eq!(
					(row.label.as_str(), &row.payload["attempt_id"]),
					("reader", &json!(attempt))
				);
				assert_eq!(row.started_at, begun);
			}
			let [end, bill] = finished[..] else {
				unreachable!()
			};
			assert_eq!(end.finished_at, Some(now));
			assert_eq!((end.input_tokens, end.cost_nanocredits), (None, None));
			assert_eq!(
				(bill.input_tokens, bill.output_tokens, bill.cost_nanocredits),
				(
					Some(900),
					Some(5),
					state.reservations[&attempt].actual_nanocredits
				)
			);
		}
	}
}
