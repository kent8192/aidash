//! Clock ticks, and what a Duty makes of a script that answers, fails or
//! outlives the Duty that asked it.
use super::*;
use crate::{
	OutsideTx,
	ports::WorkspaceRepository,
	script_tools::{
		ScriptAdmission, ScriptFailure, ScriptOutcome, ScriptReceipt, ScriptRepository, ScriptRun,
		ScriptRunner, ScriptStatus, ScriptVersion,
	},
	test_support::MemoryRepository,
};
use aidash_domain::{TenantAccess, TenantId, duties::Schedule, registry::bindings::QualifiedRef};
use std::num::NonZeroU32;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn every(seconds: i64) -> Definition {
	Definition {
		trigger: Trigger::Schedule(Schedule::Interval {
			every_seconds: seconds,
		}),
		..definition()
	}
}
fn enabled(state: &mut WorkspaceState, definition: Definition) -> DutyId {
	let owner = state.tenant.owner_identity_id;
	let id = state
		.draft_duty(Principal::Person(owner), definition.clone(), NOW)
		.unwrap();
	state.enable_duty(owner, id, &definition, NOW).unwrap();
	id
}

/// Ticks missed while Aidash was down run once, and one that is too late is
/// only recorded. The schedule goes on in every case.
#[rstest::rstest]
#[case::not_yet(60, 59, None)]
#[case::on_time(60, 60, Some((60, 0, EventOutcome::Pending)))]
#[case::after_missed_ticks(60, 200, Some((180, 2, EventOutcome::Pending)))]
#[case::at_the_tolerance(7_200, 10_800, Some((7_200, 0, EventOutcome::Pending)))]
#[case::too_late(7_200, 10_801, Some((7_200, 0, EventOutcome::Skipped)))]
fn a_schedule_records_one_event_for_its_latest_tick(
	#[case] gap: i64,
	#[case] at: i64,
	#[case] expected: Option<(i64, usize, EventOutcome)>,
) {
	let (mut state, _) = participants(1, NOW);
	let id = enabled(&mut state, every(gap));
	let now = NOW + Duration::seconds(at);
	let ticked = state.tick_duty(id, now).unwrap();
	let Some((scheduled, skipped, outcome)) = expected else {
		assert_eq!(ticked, None);
		assert!(state.duties.events.is_empty());
		assert_eq!(
			state.duties.duties[&id].next_due_at,
			Some(NOW + Duration::seconds(gap))
		);
		return;
	};
	let [event] = &state.duties.events[..] else {
		panic!("one event expected")
	};
	assert_eq!(ticked, Some(Intake::Recorded(event.id)));
	let scheduled = NOW + Duration::seconds(scheduled);
	assert_eq!(
		event.payload,
		json!({"scheduled_at":scheduled,"skipped":skipped})
	);
	assert_eq!(event.outcome, outcome);
	assert_eq!(
		event.reason.as_deref(),
		(outcome == EventOutcome::Skipped).then_some("late schedule")
	);
	assert_eq!(
		state.duties.duties[&id].next_due_at,
		Some(scheduled + Duration::seconds(gap))
	);
	// The same wakeup again finds nothing due.
	assert_eq!(state.tick_duty(id, now).unwrap(), None);
	assert_eq!(state.duties.events.len(), 1);
}

#[test]
fn only_a_schedule_ticks() {
	let (mut state, _) = participants(1, NOW);
	let webhook = enabled(&mut state, definition());
	assert!(matches!(
		state.tick_duty(webhook, NOW),
		Err(Error::Invalid(_))
	));
	let schedule = enabled(&mut state, every(60));
	state.duties.duty_mut(schedule).unwrap().next_due_at = None;
	let later = NOW + Duration::hours(1);
	assert_eq!(state.tick_duty(schedule, later).unwrap(), None);
	assert!(state.duties.events.is_empty());
}

/// A busy Duty is not worth a Worker, unless an event has come for which a Run
/// of its Task waits.
#[test]
fn an_awaited_event_makes_a_busy_duty_due() {
	let (mut state, _) = participants(1, NOW);
	let id = enabled(&mut state, definition());
	let agents = state.tasks.values().next().unwrap().agents.clone();
	state.record_event(id, event("first"), None, NOW).unwrap();
	let Delivery::Started(started) = state.deliver_duty(id, &agents, None, NOW).unwrap() else {
		panic!("Task expected")
	};
	let task = started.task.id;
	let run = *state.tasks[&task].runs.keys().next().unwrap();
	let auth = state
		.acquire(task, run, "worker", Duration::hours(1), NOW)
		.unwrap();
	state.wait_for_event(auth, id, "response", NOW).unwrap();
	state.record_event(id, event("other"), None, NOW).unwrap();
	assert_eq!(state.duties.due(&state.tasks, NOW), 0);
	state
		.record_event(id, event("response"), None, NOW)
		.unwrap();
	assert_eq!(state.duties.due(&state.tasks, NOW), 1);
	state.duties.events.last_mut().unwrap().retry(NOW).unwrap();
	assert_eq!(state.duties.due(&state.tasks, NOW), 0);
	let later = NOW + Duration::minutes(1);
	assert_eq!(state.duties.due(&state.tasks, later), 1);
}

#[derive(Debug, Clone)]
enum Answer {
	Returns(Value),
	Fails,
	NeverStarts,
}

/// One registered script that gives `answer`. Its Duty may be stopped by the
/// time it does.
struct Script<'a> {
	repository: &'a MemoryRepository,
	id: DutyId,
	answer: Answer,
	stopped_meanwhile: bool,
}

#[async_trait::async_trait]
impl ScriptRepository for Script<'_> {
	async fn save(&self, _: TenantAccess, _: &ScriptVersion) -> Result<()> {
		unreachable!("a Duty saves no script")
	}
	async fn list(&self, _: TenantAccess) -> Result<Vec<ScriptVersion>> {
		unreachable!("a Duty lists no scripts")
	}
	async fn version(&self, call: &ScriptCall) -> Result<(TenantId, ScriptVersion)> {
		let tenant = self.repository.snapshot().tenant.id;
		let config = serde_json::from_value(json!({
			"language":"python","source":"print(True)","replay":"read_only",
			"input_schema":{"type":"object"},"output_schema":{},
			"examples":[{"name":"one","input":{},"expected_output":true}]
		}))?;
		let version = ScriptVersion {
			tenant_id: tenant,
			id: call.script_tool_id,
			reference: QualifiedRef {
				id: "example".into(),
				version: "1.0.0".into(),
			},
			description: "Decides".into(),
			config,
			artifacts: Vec::new(),
		};
		Ok((tenant, version))
	}
	async fn reserve(&self, _: &ScriptCall, _: &str) -> Result<ScriptAdmission> {
		Ok(ScriptAdmission::Execute {
			operation_id: Uuid::from_u128(5),
			resumed: false,
			seconds: NonZeroU32::MIN,
		})
	}
	async fn settle(
		&self,
		_: &ScriptCall,
		_: Uuid,
		outcome: ScriptOutcome,
	) -> Result<ScriptOutcome> {
		Ok(outcome)
	}
}

#[async_trait::async_trait]
impl ScriptRunner for Script<'_> {
	async fn example(
		&self,
		_: &mut OutsideTx,
		_: Uuid,
		_: &ScriptVersion,
		_: &Value,
	) -> Result<ScriptReceipt> {
		unreachable!("a Duty runs no examples")
	}
	async fn start_or_poll(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> std::result::Result<ScriptReceipt, ScriptFailure> {
		if self.stopped_meanwhile {
			let id = self.id;
			self.repository
				.transact(outside, request.call.workspace_id, move |state, now| {
					state.stop_duty(state.tenant.owner_identity_id, id, now)
				})
				.await
				.unwrap();
		}
		let output = match &self.answer {
			Answer::Returns(value) => Some(value.clone()),
			Answer::Fails => None,
			Answer::NeverStarts => {
				return Err(ScriptFailure::Remote {
					status: 409,
					message: "no capacity".into(),
				});
			}
		};
		let ok = output.is_some();
		Ok(ScriptReceipt {
			operation_id: request.operation_id,
			status: if ok {
				ScriptStatus::Completed
			} else {
				ScriptStatus::Failed
			},
			ok,
			output,
			error: (!ok).then(|| "stopped".into()),
			image_digest: Some(format!("sha256:{}", "a".repeat(64))),
			termination_confirmed: true,
		})
	}
	async fn stop(&self, _: &mut OutsideTx, _: &ScriptRun<'_>) -> Result<ScriptReceipt> {
		unreachable!("each answer here is final")
	}
}

/// A repository with one Duty whose filter decides about a pending event.
fn filtered() -> (MemoryRepository, DutyId) {
	let (mut state, _) = participants(1, NOW);
	let id = enabled(
		&mut state,
		Definition {
			filter_script_tool_id: Some(Uuid::from_u128(4)),
			..definition()
		},
	);
	state.record_event(id, event("first"), None, NOW).unwrap();
	(MemoryRepository::new(state), id)
}
async fn deliver(script: &Script<'_>) -> Result<Delivery> {
	let state = script.repository.snapshot();
	let agents = state.tasks.values().next().unwrap().agents.clone();
	let worker = DutyWorker {
		repository: script.repository,
		scripts: script,
		runner: script,
	};
	OutsideTx::test_root(async |outside| {
		worker
			.deliver(outside, state.workspace.id, script.id, &agents)
			.await
	})
	.await
}

/// Only a clear yes starts work. A filter that breaks ends its event with the
/// reason, and the next event has its turn.
#[rstest::rstest]
#[case::accepts(Answer::Returns(json!(true)), EventOutcome::Started)]
#[case::refuses(Answer::Returns(json!(false)), EventOutcome::Filtered)]
#[case::says_something_else(Answer::Returns(json!("yes")), EventOutcome::Failed)]
#[case::fails(Answer::Fails, EventOutcome::Failed)]
#[case::never_starts(Answer::NeverStarts, EventOutcome::Failed)]
#[tokio::test]
async fn a_filter_decides_about_its_event(#[case] answer: Answer, #[case] expected: EventOutcome) {
	let (repository, id) = filtered();
	let script = Script {
		repository: &repository,
		id,
		answer,
		stopped_meanwhile: false,
	};
	let delivery = deliver(&script).await.unwrap();
	let state = repository.snapshot();
	assert_eq!(state.duties.events[0].outcome, expected);
	let started = expected == EventOutcome::Started;
	assert_eq!(matches!(delivery, Delivery::Started(_)), started);
	assert_eq!(state.tasks.len(), 1 + usize::from(started));
	assert_eq!(
		state.duties.events[0].reason.as_deref(),
		(expected == EventOutcome::Failed).then_some("Duty filter did not return a boolean")
	);
	if started {
		return;
	}
	OutsideTx::test_root(async |outside| {
		repository
			.transact(outside, state.workspace.id, move |state, now| {
				state.record_event(id, event("second"), None, now)
			})
			.await
	})
	.await
	.unwrap();
	let accepting = Script {
		answer: Answer::Returns(json!(true)),
		..script
	};
	let Delivery::Started(next) = deliver(&accepting).await.unwrap() else {
		panic!("the second event starts a Task")
	};
	assert!(next.input.contains("second"));
}

/// Whatever the filter says, a Duty that a person stopped meanwhile does
/// nothing, and its event keeps waiting for a review.
#[rstest::rstest]
#[case(Answer::Returns(json!(true)))]
#[case(Answer::Fails)]
#[tokio::test]
async fn a_duty_stopped_while_its_filter_runs_starts_nothing(#[case] answer: Answer) {
	let (repository, id) = filtered();
	let script = Script {
		repository: &repository,
		id,
		answer,
		stopped_meanwhile: true,
	};
	assert!(deliver(&script).await.is_err());
	let state = repository.snapshot();
	assert_eq!(state.duties.events[0].outcome, EventOutcome::Pending);
	assert_eq!(state.tasks.len(), 1);
}

/// A poll that failed records nothing and keeps its cursor. The next one is
/// due as usual.
#[rstest::rstest]
#[case::answers(Answer::Returns(json!({"events":[event("first")],"cursor":2})), Some(1))]
#[case::fails(Answer::Fails, None)]
#[case::never_starts(Answer::NeverStarts, None)]
#[tokio::test]
async fn a_failed_poll_advances_only_its_clock(
	#[case] answer: Answer,
	#[case] recorded: Option<usize>,
) {
	let (mut state, _) = participants(1, NOW);
	let read = connection(&mut state);
	let id = enabled(
		&mut state,
		Definition {
			trigger: Trigger::Poll(Watcher {
				every_seconds: 60,
				cron: None,
			}),
			connection_id: Some(read.connection_id),
			poll_script_tool_id: Some(Uuid::from_u128(4)),
			..definition()
		},
	);
	let workspace = state.workspace.id;
	let repository = MemoryRepository::new(state);
	let script = Script {
		repository: &repository,
		id,
		answer,
		stopped_meanwhile: false,
	};
	let worker = DutyWorker {
		repository: &repository,
		scripts: &script,
		runner: &script,
	};
	let settled = OutsideTx::test_root(async |outside| {
		worker
			.poll(outside, workspace, id, read, CallEffect::KnownRead)
			.await
	})
	.await
	.unwrap();
	let state = repository.snapshot();
	assert_eq!(state.duties.events.len(), recorded.unwrap_or(0));
	assert_eq!(
		state.duties.cursors.get(&id),
		recorded.map(|_| json!(2)).as_ref()
	);
	assert_eq!(
		settled,
		recorded.map_or(PollSettlement::Malformed, |recorded| {
			PollSettlement::Settled { recorded }
		})
	);
	assert_eq!(
		state.duties.duties[&id].next_due_at,
		Some(NOW + Duration::seconds(60))
	);
}
