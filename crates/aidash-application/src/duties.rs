//! Duty transactions. Receipt precedes delivery. A poll or filter is an
//! idempotent Script call made between transactions, without a model.
use crate::{
	Error, Result,
	coordination::{TaskState, WorkspaceState},
	script_tools::ScriptCall,
};
use aidash_domain::{
	AdvanceConsent, Duty, ExactCall, RunAuthority, RunPhase, TaskId,
	consent::{AdvanceGrant, CallEffect},
	duties::{
		Definition, Delivery, DeliveryChecks, DutyEvent, DutyStatus, EventInput, EventOutcome,
		ExplicitWait, Intake, Trigger,
		schedule::{DEFAULT_MAX_LATENESS_SECONDS, Timing},
		scripts::{Filter, FilterResult, PollOutput},
	},
	identity::Principal,
	ids::{ConsentId, DutyId, IdentityId},
	task::AgentRef,
	workspace::Access,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Default)]
pub struct Duties {
	pub duties: BTreeMap<DutyId, Duty>,
	pub events: Vec<DutyEvent>,
	pub advance_consents: Vec<AdvanceConsent>,
	/// The cursor from each Watcher's last successfully consumed Script receipt.
	pub cursors: BTreeMap<DutyId, Value>,
	pub webhook_versions: BTreeMap<DutyId, String>,
}

impl Duties {
	fn duty_mut(&mut self, id: DutyId) -> Result<&mut Duty> {
		self.duties
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Duty".into()))
	}

	fn busy(&self, id: DutyId, tasks: &BTreeMap<TaskId, TaskState>) -> bool {
		tasks.values().any(|t| {
			t.task.status.is_open()
				&& t.task.duty_event_id.is_some_and(|key| {
					self.events.iter().any(|e| {
						e.id == key && e.duty_id == id && e.workspace_id == t.task.workspace_id
					})
				})
		})
	}

	/// A busy Duty cannot start the next Task yet. A matching explicit wait can
	/// still consume an event. Count actionable Duties, not queued messages.
	pub fn due(&self, tasks: &BTreeMap<TaskId, TaskState>, now: DateTime<Utc>) -> u64 {
		self.deadlines(tasks).filter(|due| *due <= now).count() as u64
	}

	pub(crate) fn deadlines<'a>(
		&'a self,
		tasks: &'a BTreeMap<TaskId, TaskState>,
	) -> impl Iterator<Item = DateTime<Utc>> + 'a {
		self.duties.values().filter_map(move |duty| {
			let earlier = |event| duty.next_due_at.into_iter().chain(event).min();
			if duty.status != DutyStatus::Enabled || duty.requester_identity_id.is_none() {
				return None;
			}
			let mut pending: Vec<_> = self
				.events
				.iter()
				.filter(|e| {
					e.duty_id == duty.id
						&& e.workspace_id == duty.workspace_id
						&& e.outcome == EventOutcome::Pending
				})
				.collect();
			pending.sort_by_key(|e| (e.received_at, e.id));
			for event in &pending {
				let key = wait_key(duty.id, &event.external_event_key);
				if tasks.values().any(|state| {
					state.task.status.is_open()
						&& state.runs.values().any(|r| {
							r.phase == RunPhase::WaitingForOperation
								&& state.wait_keys.get(&r.id) == Some(&key)
						})
				}) {
					return earlier(Some(event.next_attempt_at));
				}
			}
			if self.busy(duty.id, tasks) {
				return duty.next_due_at;
			}
			let mut keys = BTreeSet::new();
			let mut first = None;
			for event in pending.into_iter().rev() {
				if !duty.definition.coalesce_by_key
					|| event.coalesce_key.as_ref().is_none_or(|k| keys.insert(k))
				{
					first = Some(event.next_attempt_at);
				}
			}
			earlier(first)
		})
	}
}

fn wait_key(id: DutyId, key: &str) -> String {
	format!("duty:{id}:{key}")
}

pub struct WatcherPoll {
	pub call: ScriptCall,
	id: DutyId,
	enabled_at: Option<DateTime<Utc>>,
	due: DateTime<Utc>,
	next: Option<DateTime<Utc>>,
	read: ExactCall,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PollSettlement {
	Settled { recorded: usize },
	Malformed,
	Stale,
}

impl WorkspaceState {
	fn duty_requester(&self, id: DutyId) -> Result<Access> {
		let duty = self
			.duties
			.duties
			.get(&id)
			.ok_or_else(|| Error::NotFound("Duty".into()))?;
		let member = duty
			.requester_identity_id
			.ok_or_else(|| Error::Conflict("the Duty needs a Requester".into()))?;
		let by = self.access(member)?;
		duty.require_enabled(by)?;
		Ok(by)
	}

	pub fn draft_duty(
		&mut self,
		by: Principal,
		definition: Definition,
		now: DateTime<Utc>,
	) -> Result<DutyId> {
		let id = Uuid::new_v4().into();
		let duty = match by {
			Principal::Person(identity) => {
				Duty::draft(id, self.access(identity)?, definition, now)?
			}
			Principal::Run(auth) => {
				let run = self.participant(auth, now)?;
				let task = &self.tasks[&auth.task_id].task;
				Duty::draft_by_run(
					id,
					self.access(task.requester_identity_id)?,
					task,
					run,
					&auth,
					definition,
					now,
				)?
			}
		};
		self.duties.duties.insert(id, duty);
		Ok(id)
	}

	/// A Run edits a draft of its own Requester. The domain checks both and the new definition.
	pub fn revise_duty(
		&mut self,
		auth: RunAuthority,
		id: DutyId,
		definition: Definition,
		now: DateTime<Utc>,
	) -> Result<&Duty> {
		let run = self.participant(auth, now)?;
		let task = &self.tasks[&auth.task_id].task;
		let requester = self.access(task.requester_identity_id)?;
		let mut duty = self
			.duties
			.duties
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("Duty".into()))?;
		duty.revise_draft(requester, task, run, &auth, definition, now)?;
		let place = self.duties.duty_mut(id)?;
		*place = duty;
		Ok(place)
	}

	pub fn enable_duty(
		&mut self,
		person: IdentityId,
		id: DutyId,
		review: &Definition,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		if let Some(connection) = review.connection_id {
			self.connection(connection)?;
		}
		self.duties.duty_mut(id)?.enable(by, review, now)?;
		Ok(())
	}

	pub fn stop_duty(&mut self, person: IdentityId, id: DutyId, now: DateTime<Utc>) -> Result<()> {
		let by = self.access(person)?;
		self.duties.duty_mut(id)?.stop(by, now)?;
		Ok(())
	}

	pub fn take_over_duty(
		&mut self,
		person: IdentityId,
		id: DutyId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		self.duties.duty_mut(id)?.take_over(by, now)?;
		Ok(())
	}

	pub fn grant_advance_consent(
		&mut self,
		administrator: IdentityId,
		id: DutyId,
		grant: AdvanceGrant,
		now: DateTime<Utc>,
	) -> Result<ConsentId> {
		let by = self.access(administrator)?;
		by.require_administrator(self.workspace.id)?;
		let duty = self
			.duties
			.duties
			.get(&id)
			.ok_or_else(|| Error::NotFound("Duty".into()))?;
		if duty.workspace_id != self.workspace.id {
			return Err(Error::Invalid(
				"grant does not match the Duty Workspace".into(),
			));
		}
		let key = Uuid::new_v4().into();
		let consent = AdvanceConsent::grant(
			key,
			id,
			by,
			self.connection(grant.connection_id)?,
			grant,
			now,
		)?;
		self.duties.advance_consents.push(consent);
		Ok(key)
	}

	pub fn revoke_advance_consent(
		&mut self,
		administrator: IdentityId,
		id: ConsentId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(administrator)?;
		self.duties
			.advance_consents
			.iter_mut()
			.find(|c| c.id == id)
			.ok_or_else(|| Error::NotFound("advance consent".into()))?
			.revoke(by, now)?;
		Ok(())
	}

	/// Record input from the authenticated trigger. Payload fields never
	/// select the Duty, Requester, Connection, coalescing policy or Goal.
	pub(crate) fn record_event(
		&mut self,
		id: DutyId,
		input: EventInput,
		coalesce_key: Option<String>,
		now: DateTime<Utc>,
	) -> Result<Intake> {
		self.duty_requester(id)?;
		let duty = &self.duties.duties[&id];
		Ok(duty.record(
			&mut self.duties.events,
			Uuid::now_v7().into(),
			input,
			coalesce_key,
			now,
		)?)
	}

	/// Trusted Workspace events are routed by the host's topic. Neither
	/// the input nor the script chooses the Task or the recipient.
	pub fn workspace_event(
		&mut self,
		topic: &str,
		input: EventInput,
		coalesce_key: Option<String>,
		now: DateTime<Utc>,
	) -> Result<Vec<Intake>> {
		let matching: Vec<_> = self
			.duties
			.duties
			.values()
			.filter(|d| {
				d.workspace_id == self.workspace.id
					&& d.status == DutyStatus::Enabled
					&& matches!(&d.definition.trigger,Trigger::WorkspaceEvent{topic:name} if name==topic)
			})
			.map(|d| d.id)
			.collect();
		matching
			.into_iter()
			.map(|id| self.record_event(id, input.clone(), coalesce_key.clone(), now))
			.collect()
	}

	pub fn tick_duty(&mut self, id: DutyId, now: DateTime<Utc>) -> Result<Option<Intake>> {
		self.duty_requester(id)?;
		let duty = &self.duties.duties[&id];
		let Trigger::Schedule(schedule) = &duty.definition.trigger else {
			return Err(Error::Invalid("Duty has no schedule".into()));
		};
		let Some(due) = duty.next_due_at else {
			return Ok(None);
		};
		let timing = Timing {
			trigger: Some(schedule.clone()),
			anchor: duty.enabled_at.unwrap_or(duty.created_at),
			max_lateness_seconds: DEFAULT_MAX_LATENESS_SECONDS,
		};
		let Some(tick) = timing.claim(due, now)? else {
			return Ok(None);
		};
		let event = EventInput {
			external_event_key: format!("schedule:{}", tick.scheduled_at.to_rfc3339()),
			payload: json!({"scheduled_at":tick.scheduled_at,"skipped":tick.skipped}),
		};
		let intake = self.record_event(id, event, None, now)?;
		if let Intake::Recorded(key) = intake
			&& tick.late
		{
			self.duties
				.events
				.iter_mut()
				.find(|event| event.id == key)
				.expect("recorded")
				.end(EventOutcome::Skipped, "late schedule".into(), now)?;
		}
		let duty = self.duties.duty_mut(id)?;
		duty.next_due_at = tick.next;
		duty.updated_at = now;
		Ok(Some(intake))
	}

	/// The host supplies a checked effect, never a Script's declaration.
	pub fn prepare_poll(
		&self,
		id: DutyId,
		read: ExactCall,
		effect: CallEffect,
		now: DateTime<Utc>,
	) -> Result<WatcherPoll> {
		let requester = self.duty_requester(id)?;
		let duty = &self.duties.duties[&id];
		let cursor = self.duties.cursors.get(&id).cloned().unwrap_or_default();
		let poll = duty.poll(
			requester,
			self.connection(read.connection_id)?,
			&read,
			effect,
			cursor,
			now,
		)?;
		let due = duty.next_due_at.expect("poll is due");
		let call = ScriptCall::duty(
			self.workspace.id,
			id,
			poll.script_tool_id,
			format!("poll:{id}:{}", due.to_rfc3339()),
			poll.input,
		);
		Ok(WatcherPoll {
			call,
			id,
			enabled_at: duty.enabled_at,
			due,
			next: poll.next_due_at,
			read,
		})
	}

	/// A malformed Script receipt consumes this tick but advances no cursor.
	/// Commit this return value even for Malformed. A repeated receipt is stale.
	pub fn settle_poll(
		&mut self,
		poll: &WatcherPoll,
		output: Value,
		now: DateTime<Utc>,
	) -> Result<PollSettlement> {
		self.duty_requester(poll.id)?;
		let duty = &self.duties.duties[&poll.id];
		if duty.next_due_at != Some(poll.due) || duty.enabled_at != poll.enabled_at {
			return Ok(PollSettlement::Stale);
		}
		self.connection(poll.read.connection_id)?
			.scope()
			.covers(&poll.read)
			.map_err(aidash_domain::Error::from)?;
		let outcome = match PollOutput::parse(output) {
			Err(_) => PollSettlement::Malformed,
			Ok(batch) => {
				let mut recorded = 0;
				for event in batch.events {
					if matches!(
						self.record_event(poll.id, event, None, now)?,
						Intake::Recorded(_)
					) {
						recorded += 1;
					}
				}
				self.duties.cursors.insert(poll.id, batch.cursor);
				PollSettlement::Settled { recorded }
			}
		};
		let row = self.duties.duty_mut(poll.id)?;
		row.next_due_at = poll.next;
		row.updated_at = now;
		Ok(outcome)
	}

	pub fn wait_for_event(
		&mut self,
		auth: RunAuthority,
		duty: DutyId,
		event_key: &str,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.duty_requester(duty)?;
		self.participant(auth, now)?;
		EventInput {
			external_event_key: event_key.to_owned(),
			payload: Value::Null,
		}
		.validate()?;
		self.wait_operation(auth, wait_key(duty, event_key), now)
	}

	pub fn filter_call(&self, id: DutyId, filter: &Filter) -> Result<ScriptCall> {
		self.duty_requester(id)?;
		let duty = &self.duties.duties[&id];
		let event = self
			.duties
			.events
			.iter()
			.find(|e| {
				e.duty_id == id
					&& e.outcome == EventOutcome::Pending
					&& e.external_event_key == filter.input.external_event_key
					&& e.payload == filter.input.payload
					&& Some(filter.script_tool_id) == duty.definition.filter_script_tool_id
			})
			.ok_or_else(|| Error::Conflict("stale filter".into()))?;
		let key = format!(
			"filter:{}:{}:{}",
			event.id,
			event.attempts,
			duty.enabled_at.expect("enabled").to_rfc3339()
		);
		Ok(ScriptCall::duty(
			self.workspace.id,
			id,
			filter.script_tool_id,
			key,
			serde_json::to_value(&filter.input)?,
		))
	}

	fn reviewed_agents(&self, definition: &Definition) -> Result<Vec<AgentRef>> {
		let current = self.registry.current_agents();
		let mut first = Vec::new();
		let mut helpers = Vec::new();
		for entry in &definition.roster {
			let mut pin = &entry.agent;
			if entry.auto_update
				&& let Some(next) = current
					.iter()
					.find(|a| a.definition.agent.agent_id == pin.agent_id)
				&& next.definition.agent != *pin
			{
				let old = self.registry.agents.get(pin).ok_or_else(|| {
					Error::Conflict("Review the unavailable Agent version".into())
				})?;
				if old.definition.engine != next.definition.engine
					|| old.definition.uses != next.definition.uses
					|| !old
						.removed_default_tools
						.is_subset(&next.removed_default_tools)
				{
					return Err(Error::Conflict(
						"Review changed Agent access or spending before starting".into(),
					));
				}
				pin = &next.definition.agent;
			}
			if entry.count == 0 {
				if self.offered_agent(pin).is_ok() {
					helpers.push(pin.clone());
				}
			} else {
				self.offered_agent(pin)
					.map_err(|_| Error::Conflict("An initial Duty Agent is unavailable".into()))?;
				first.extend(std::iter::repeat_n(pin.clone(), usize::from(entry.count)));
			}
		}
		first.extend(helpers);
		Ok(first)
	}

	/// With no decision, a configured filter returns Delivery::Filter. Invoke
	/// its pinned Script outside the transaction then submit Filter::result.
	/// The domain checks the event, attempts and reviewed version again.
	///
	/// Resolve the reviewed roster at delivery, including on retries.
	pub fn deliver_duty(
		&mut self,
		id: DutyId,
		_agents: &[AgentRef],
		filter: Option<FilterResult>,
		now: DateTime<Utc>,
	) -> Result<Delivery> {
		let requester = self.duty_requester(id)?;
		let duty = &self.duties.duties[&id];
		if let Some(connection) = duty.definition.connection_id {
			self.connection(connection)?;
		}
		let busy = self.duties.busy(id, &self.tasks);
		let prefix = format!("duty:{id}:");
		// Try delivery on copies until both the event and its destination can commit.
		let mut waiting = Vec::new();
		for state in self.tasks.values().filter(|s| s.task.status.is_open()) {
			for (run_id, key) in &state.wait_keys {
				if let Some(key) = key.strip_prefix(&prefix)
					&& let Some(run) = state.runs.get(run_id)
				{
					waiting.push((key, run.clone()));
				}
			}
		}
		let waits = waiting
			.iter_mut()
			.map(|(key, run)| ExplicitWait {
				duty_id: id,
				external_event_key: key,
				generation: run.execution_generation,
				run,
			})
			.collect();
		// Settled events can hold large payloads and never change on delivery.
		let (indices, mut pending): (Vec<_>, Vec<_>) = self
			.duties
			.events
			.iter()
			.enumerate()
			.filter(|(_, e)| {
				e.duty_id == id
					&& e.workspace_id == self.workspace.id
					&& e.outcome == EventOutcome::Pending
			})
			.map(|(index, event)| (index, event.clone()))
			.unzip();
		let delivery = duty.deliver(
			&mut pending,
			DeliveryChecks {
				requester,
				busy,
				waits,
				filter,
			},
			Uuid::new_v4().into(),
			now,
		)?;
		match &delivery {
			Delivery::Started(started) => {
				match self.reviewed_agents(&duty.definition).and_then(|agents| {
					self.insert_task(started.task.clone(), started.goal.clone(), &agents, now)
				}) {
					Ok(task_id) => {
						let task = self.task(task_id)?;
						let key = self.cause(task).map(|c| c.case_key.clone()).or_else(|| {
							pending
								.iter()
								.find(|e| Some(e.id) == task.task.duty_event_id)
								.and_then(|e| e.coalesce_key.clone())
						});
						if let Some(key) = key {
							self.task_mut(task_id)?.discovery.cases.insert(key);
						}
						self.tasks
							.get_mut(&task_id)
							.expect("just started")
							.duty_input = Some(Value::String(started.input.clone()));
					}
					// Nothing was kept of the attempt. The Duty shows why until one succeeds.
					Err(refusal) => {
						let event = self
							.duties
							.events
							.iter_mut()
							.find(|e| Some(e.id) == started.task.duty_event_id);
						let Some(event) = event else {
							return Err(refusal);
						};
						event.retry(now)?;
						event.reason = Some(refusal.words());
						return Ok(Delivery::RetryAt(event.next_attempt_at));
					}
				}
			}
			Delivery::Delivered { run_id, input, .. } => {
				let task = self
					.tasks
					.values_mut()
					.find(|s| s.runs.contains_key(run_id))
					.ok_or_else(|| Error::NotFound("waiting Run".into()))?;
				task.resolve_wait(*run_id, Value::String(input.clone()), now)?;
			}
			_ => {}
		}
		for (index, event) in indices.into_iter().zip(pending) {
			self.duties.events[index] = event;
		}
		Ok(delivery)
	}
}

mod webhooks;
pub use webhooks::{DutyWebhook, ManagedWebhookSecrets, Webhooks};
mod worker;
pub use worker::DutyWorker;

#[cfg(test)]
mod tests;
