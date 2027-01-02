//! Decide under the Duty lock. Save a Task or a resumed Run together with
//! the change to its event. Run any filter outside that transaction.
use super::{
	Duty, DutyEvent, DutyRefusal, EventOutcome,
	scripts::{Filter, FilterResult},
};
use crate::Result;
use crate::ids::{DutyEventId, DutyId, ExecutionGeneration, RunId, TaskId};
use crate::task::{Goal, NewTask, RunKind, RunPhase, Task, TaskRun};
use crate::workspace::Access;
use chrono::{DateTime, Utc};
use serde_json::json;
use std::collections::BTreeMap;

/// A live subscription read by the host, never selected by event content.
pub struct ExplicitWait<'a> {
	pub duty_id: DutyId,
	pub external_event_key: &'a str,
	pub generation: ExecutionGeneration,
	pub run: &'a mut TaskRun,
}

impl ExplicitWait<'_> {
	fn matches(&self, event: &DutyEvent) -> bool {
		self.duty_id == event.duty_id
			&& self.external_event_key == event.external_event_key
			&& self.run.workspace_id == event.workspace_id
			&& self.run.role_kind == RunKind::Participant
			&& self.run.execution_generation == self.generation
			&& self.run.phase == RunPhase::WaitingForOperation
	}
}

pub struct DeliveryChecks<'a> {
	pub requester: Access,
	/// An earlier Task is still active or waiting.
	pub busy: bool,
	/// Current explicit waits, including those of the earlier Task.
	pub waits: Vec<ExplicitWait<'a>>,
	/// The verified result of a previous Delivery::Filter.
	pub filter: Option<FilterResult>,
}

#[derive(Debug)]
pub enum Delivery {
	Idle,
	Busy,
	RetryAt(DateTime<Utc>),
	Filter(Filter),
	Filtered(DutyEventId),
	Delivered {
		run_id: RunId,
		event_id: DutyEventId,
		input: String,
	},
	Started(Box<Started>),
}

#[derive(Debug)]
pub struct Started {
	pub task: Task,
	pub goal: Goal,
	/// Supply separately from the Goal as data.
	pub input: String,
}

impl Duty {
	/// Consider all pending events in receipt order. A matching wait must
	/// still be able to resume a busy Task even when older inputs are queued.
	pub fn deliver(
		&self,
		history: &mut [DutyEvent],
		mut checks: DeliveryChecks<'_>,
		new_task_id: TaskId,
		now: DateTime<Utc>,
	) -> Result<Delivery> {
		self.require_enabled(checks.requester)?;
		let mut pending: Vec<_> = history
			.iter_mut()
			.filter(|e| e.belongs_to(self) && e.outcome == EventOutcome::Pending)
			.collect();
		pending.sort_by_key(|e| (e.received_at, e.id));

		for event in &mut pending {
			if let Some(wait) = checks.waits.iter_mut().find(|w| w.matches(event)) {
				if event.next_attempt_at > now {
					return Ok(Delivery::RetryAt(event.next_attempt_at));
				}
				wait.run.resume(now)?;
				event.delivered_run_id = Some(wait.run.id);
				event.finish(EventOutcome::Delivered, now);
				return Ok(Delivery::Delivered {
					run_id: wait.run.id,
					event_id: event.id,
					input: self.event_data(event),
				});
			}
		}

		if self.definition.coalesce_by_key {
			let mut newest = BTreeMap::new();
			for event in pending.iter_mut().rev() {
				if let Some(key) = &event.coalesce_key {
					let latest = *newest.entry(key.clone()).or_insert(event.id);
					if latest != event.id {
						event.superseded_by_id = Some(latest);
						event.finish(EventOutcome::Superseded, now);
					}
				}
			}
		}
		let Some(event) = pending
			.into_iter()
			.find(|event| event.outcome == EventOutcome::Pending)
		else {
			return Ok(Delivery::Idle);
		};
		if checks.busy {
			return Ok(Delivery::Busy);
		}
		if event.next_attempt_at > now {
			return Ok(Delivery::RetryAt(event.next_attempt_at));
		}
		match (self.definition.filter_script_tool_id, checks.filter) {
			(Some(script), None) => return Ok(Delivery::Filter(Filter::new(script, event, self))),
			(Some(script), Some(decision)) if decision.matches(script, event, self) => {
				if !decision.accepted {
					event.finish(EventOutcome::Filtered, now);
					return Ok(Delivery::Filtered(event.id));
				}
			}
			(_, Some(_)) => return Err(DutyRefusal::StaleDelivery.into()),
			(None, None) => {}
		}

		let (task, goal) = Task::start(
			NewTask {
				id: new_task_id,
				workspace_id: self.workspace_id,
				requester: checks.requester.identity_id(),
				title: self.definition.title.clone(),
				goal: self.definition.goal.clone(),
				limits: self.definition.limits(),
				duty_event_id: Some(event.id),
			},
			now,
		)?;
		event.finish(EventOutcome::Started, now);
		Ok(Delivery::Started(Box::new(Started {
			task,
			goal,
			input: self.event_data(event),
		})))
	}

	fn event_data(&self, event: &DutyEvent) -> String {
		let data = json!({
			"trigger": self.definition.trigger.kind(),
			"input": self.definition.input,
			"external_event_key": event.external_event_key,
			"payload": event.payload
		})
		.to_string()
		.replace('<', "\\u003c")
		.replace('>', "\\u003e");
		format!("<event trust=\"data\">\n{data}\n</event>")
	}
}
