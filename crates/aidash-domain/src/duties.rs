//! A Duty delivers events to ordinary Tasks (ADR 0290). Only its Requester
//! may enable it. Event input is data and cannot change the reviewed Goal.
use crate::consent::{
	CallEffect, ConsentRefusal, Decision, ExactCall, WorkspaceConnection, decide,
};
use crate::external_operations::{InitiatingEvent, OperationKey};
use crate::ids::{ConnectionId, DutyId, IdentityId, RunId, WorkspaceId};
use crate::task::{GoalText, RunAuthority, Task, TaskLimits, TaskRun};
use crate::text::{refusals, text_enum};
use crate::workspace::Access;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

pub mod cron;
pub mod delivery;
pub mod events;
pub mod schedule;
pub mod scripts;
pub mod templates;

pub use delivery::{Delivery, DeliveryChecks, ExplicitWait};
pub use events::{DutyEvent, EventInput, EventOutcome, Intake};
pub use schedule::Schedule;
use scripts::Watcher;

pub const TITLE_MAX: usize = 200;

text_enum! {
	pub enum DutyStatus {
		Draft => "draft",
		Enabled => "enabled",
		Stopped => "stopped",
	}

	pub enum TriggerKind {
		Schedule => "schedule",
		Webhook => "webhook",
		WorkspaceEvent => "workspace_event",
		Poll => "poll",
	}
}

refusals! {
	pub enum DutyRefusal {
		Disabled => ("duty_disabled", MaySucceed, "The Duty is not enabled."),
		NoRequester => ("duty_no_requester", MaySucceed, "The Duty needs a Requester to take it over."),
		ReviewChanged => ("duty_review_changed", FailsAgain, "The Duty has changed since it was reviewed."),
		StaleDelivery => ("duty_stale_delivery", FailsAgain, "This delivery no longer matches the pending event.")
	}
}

/// A clock, a signed webhook, an event inside this Workspace or a model-free poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
	tag = "trigger_kind",
	content = "trigger_config",
	rename_all = "snake_case",
	deny_unknown_fields
)]
pub enum Trigger {
	Schedule(Schedule),
	Webhook {},
	WorkspaceEvent { topic: String },
	Poll(Watcher),
}

impl Trigger {
	pub fn kind(&self) -> TriggerKind {
		match self {
			Self::Schedule(_) => TriggerKind::Schedule,
			Self::Webhook {} => TriggerKind::Webhook,
			Self::WorkspaceEvent { .. } => TriggerKind::WorkspaceEvent,
			Self::Poll(_) => TriggerKind::Poll,
		}
	}

	fn validate(&self, now: DateTime<Utc>) -> Result<()> {
		match self {
			Self::Schedule(schedule) => schedule.validate(now),
			Self::Poll(watcher) => watcher.validate(),
			Self::WorkspaceEvent { topic }
				if topic.trim().is_empty()
					|| topic.len() > 256
					|| topic.chars().any(char::is_control) =>
			{
				Err(Error::Invalid(
					"a Workspace event needs a topic of 1 to 256 bytes".into(),
				))
			}
			Self::Webhook {} | Self::WorkspaceEvent { .. } => Ok(()),
		}
	}
}

/// A zero count reserves an Agent for explicit requests for help.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
	pub agent: crate::task::AgentRef,
	pub count: u16,
	#[serde(default)]
	pub auto_update: bool,
}

pub fn starting_count(roster: &[Assignment]) -> Result<u16> {
	let mut seen = std::collections::BTreeSet::new();
	let mut total = 0u16;
	for entry in roster {
		if entry.agent.agent_id.trim().is_empty()
			|| entry.agent.agent_version.trim().is_empty()
			|| !seen.insert(&entry.agent.agent_id)
		{
			return Err(Error::Invalid(
				"Select each Agent once with a version".into(),
			));
		}
		total = total
			.checked_add(entry.count)
			.ok_or_else(|| Error::Invalid("Too many Participants".into()))?;
	}
	if total == 0 {
		return Err(Error::Invalid("Select at least one initial Agent".into()));
	}
	Ok(total)
}

/// What the Requester reviews. Script ids pin versions in the same Workspace.
/// A webhook's signing secret stays in the credential store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Definition {
	pub title: String,
	pub goal: GoalText,
	#[serde(default)]
	pub input: BTreeMap<String, Value>,
	pub trigger: Trigger,
	pub connection_id: Option<ConnectionId>,
	pub poll_script_tool_id: Option<Uuid>,
	pub filter_script_tool_id: Option<Uuid>,
	#[serde(default)]
	pub coalesce_by_key: bool,
	pub roster: Vec<Assignment>,
	pub initial_participants: u16,
}

impl Definition {
	pub fn limits(&self) -> TaskLimits {
		let defaults = TaskLimits::default();
		TaskLimits {
			initial_participants: self.initial_participants,
			max_concurrency: defaults.max_concurrency.max(self.initial_participants),
			..defaults
		}
	}

	pub fn validate(&self, now: DateTime<Utc>) -> Result<()> {
		validate_title(&self.title)?;
		if starting_count(&self.roster)? != self.initial_participants {
			return Err(Error::Invalid(
				"Participant count must match the Duty roster".into(),
			));
		}
		self.limits().validate()?;
		self.trigger.validate(now)?;
		let polls = self.trigger.kind() == TriggerKind::Poll;
		if polls != self.poll_script_tool_id.is_some() || (polls && self.connection_id.is_none()) {
			return Err(Error::Invalid("a poll requires a Connection and a pinned poll Script tool, and only a poll runs that tool".into()));
		}
		Ok(())
	}
}

fn validate_title(title: &str) -> Result<()> {
	if title.trim().is_empty()
		|| title.chars().count() > TITLE_MAX
		|| title.chars().any(char::is_control)
	{
		return Err(Error::Invalid(format!(
			"a Duty title has 1 to {TITLE_MAX} printable characters"
		)));
	}
	Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Duty {
	pub id: DutyId,
	pub workspace_id: WorkspaceId,
	pub requester_identity_id: Option<IdentityId>,
	pub definition: Definition,
	pub status: DutyStatus,
	pub stop_reason: Option<String>,
	pub next_due_at: Option<DateTime<Utc>>,
	pub drafted_by_run_id: Option<RunId>,
	pub enabled_at: Option<DateTime<Utc>>,
	pub stopped_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Duty {
	pub fn draft(
		id: DutyId,
		requester: Access,
		definition: Definition,
		now: DateTime<Utc>,
	) -> Result<Self> {
		definition.validate(now)?;
		Ok(Self {
			id,
			workspace_id: requester.workspace_id(),
			requester_identity_id: Some(requester.identity_id()),
			definition,
			status: DutyStatus::Draft,
			stop_reason: None,
			next_due_at: None,
			drafted_by_run_id: None,
			enabled_at: None,
			stopped_at: None,
			created_at: now,
			updated_at: now,
		})
	}

	fn require_participant(
		requester: Access,
		task: &Task,
		run: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		requester.within(task.workspace_id)?;
		if requester.identity_id() != task.requester_identity_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::RequesterOnly));
		}
		task.require_active()?;
		run.admits_work_on(task.workspace_id, task.id, authority, now)?;
		Ok(())
	}

	/// A participant can propose the work only for its Task's current Requester.
	pub fn draft_by_run(
		id: DutyId,
		requester: Access,
		task: &Task,
		run: &TaskRun,
		authority: &RunAuthority,
		definition: Definition,
		now: DateTime<Utc>,
	) -> Result<Self> {
		Self::require_participant(requester, task, run, authority, now)?;
		let mut duty = Self::draft(id, requester, definition, now)?;
		duty.drafted_by_run_id = Some(run.id);
		Ok(duty)
	}

	/// Agent edits are confined to drafts. A live trigger never changes
	/// underneath the person who reviewed it.
	pub fn revise_draft(
		&mut self,
		requester: Access,
		task: &Task,
		run: &TaskRun,
		authority: &RunAuthority,
		definition: Definition,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.require_requester(requester)?;
		if self.status != DutyStatus::Draft {
			return Err(Error::Conflict(
				"only a draft Duty can be edited by an Agent".into(),
			));
		}
		Self::require_participant(requester, task, run, authority, now)?;
		definition.validate(now)?;
		self.definition = definition;
		self.drafted_by_run_id = Some(run.id);
		self.updated_at = now;
		Ok(())
	}

	fn require_requester(&self, by: Access) -> Result<()> {
		by.within(self.workspace_id)?;
		if self.requester_identity_id.ok_or(DutyRefusal::NoRequester)? != by.identity_id() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::RequesterOnly));
		}
		Ok(())
	}

	/// Re-read the Requester's current access at the transaction that starts work.
	pub fn require_enabled(&self, requester: Access) -> Result<()> {
		self.require_requester(requester)?;
		if self.status != DutyStatus::Enabled {
			return Err(DutyRefusal::Disabled.into());
		}
		Ok(())
	}

	/// Compare the entire review before enabling, including the Connections.
	pub fn enable(&mut self, by: Access, reviewed: &Definition, now: DateTime<Utc>) -> Result<()> {
		self.require_requester(by)?;
		if &self.definition != reviewed {
			return Err(DutyRefusal::ReviewChanged.into());
		}
		if self.status == DutyStatus::Enabled {
			return Ok(());
		}
		reviewed.validate(now)?;
		self.next_due_at = match &reviewed.trigger {
			Trigger::Schedule(schedule) => schedule.next_after(now, now)?,
			Trigger::Poll(_) => Some(now),
			Trigger::Webhook {} | Trigger::WorkspaceEvent { .. } => None,
		};
		self.status = DutyStatus::Enabled;
		self.enabled_at = Some(now);
		self.stopped_at = None;
		self.stop_reason = None;
		self.updated_at = now;
		Ok(())
	}

	pub fn stop(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		if let Some(requester) = self.requester_identity_id {
			by.require_requester_or_administrator(requester)?;
			self.halt("stopped", now);
		} else {
			by.require_administrator(self.workspace_id)?;
		}
		Ok(())
	}

	fn halt(&mut self, reason: &str, now: DateTime<Utc>) {
		self.status = DutyStatus::Stopped;
		self.stopped_at = Some(now);
		self.stop_reason = Some(reason.into());
		self.next_due_at = None;
		self.updated_at = now;
	}

	/// `person` has lost `workspace`: they left it or the Tenant, or it was restricted to others.
	/// Called in the transaction that took their access. Returns whether the Duty was theirs.
	pub fn requester_removed(
		&mut self,
		workspace: WorkspaceId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> bool {
		if self.workspace_id != workspace || self.requester_identity_id != Some(person) {
			return false;
		}
		self.requester_identity_id = None;
		self.halt("requester_left", now);
		true
	}

	/// The new Requester must still review and enable the stopped Duty.
	pub fn take_over(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		if self.requester_identity_id.is_some() || self.status != DutyStatus::Stopped {
			return Err(Error::Conflict(
				"only a stopped Duty without a Requester can be taken over".into(),
			));
		}
		self.requester_identity_id = Some(by.identity_id());
		self.halt("awaiting_review", now);
		Ok(())
	}

	/// The Watcher may poll only the reviewed Connection under its current scope.
	pub fn poll(
		&self,
		requester: Access,
		connection: WorkspaceConnection<'_>,
		call: &ExactCall,
		effect: CallEffect,
		cursor: Value,
		now: DateTime<Utc>,
	) -> Result<scripts::Poll> {
		self.require_enabled(requester)?;
		let (Trigger::Poll(watcher), Some(script_tool_id)) = (
			&self.definition.trigger,
			self.definition.poll_script_tool_id,
		) else {
			return Err(Error::Invalid("the Duty has no poll".into()));
		};
		if self.next_due_at.is_none_or(|due| due > now) {
			return Err(Error::Conflict("the next poll is not due".into()));
		}
		if self.workspace_id != connection.workspace_id()
			|| Some(connection.scope().connection_id) != self.definition.connection_id
		{
			return Err(ConsentRefusal::OutsideScope.into());
		}
		if decide(connection, call, effect)? != Decision::Allow {
			return Err(ConsentRefusal::Undecided.into());
		}
		Ok(scripts::Poll {
			script_tool_id,
			input: serde_json::json!({"cursor": cursor}),
			next_due_at: watcher.next_after(now)?,
		})
	}

	/// Read again at dispatch. The Task must have started from this Duty's own event.
	pub fn execution<'a>(
		&'a self,
		event: &'a DutyEvent,
		task: &'a Task,
		requester: Access,
	) -> DutyExecution<'a> {
		DutyExecution {
			duty: self,
			event,
			task,
			requester,
		}
	}
}

#[derive(Debug, Clone, Copy)]
pub struct DutyExecution<'a> {
	duty: &'a Duty,
	event: &'a DutyEvent,
	task: &'a Task,
	requester: Access,
}

impl DutyExecution<'_> {
	pub(crate) fn duty_id(self) -> DutyId {
		self.duty.id
	}

	pub(crate) fn check(self, key: &OperationKey) -> std::result::Result<(), ConsentRefusal> {
		if self.duty.require_enabled(self.requester).is_err()
			|| self.requester.identity_id() != self.task.requester_identity_id
			|| self.task.require_active().is_err()
		{
			return Err(ConsentRefusal::AdvanceEnded);
		}
		if self.duty.workspace_id != key.workspace_id
			|| self.event.workspace_id != key.workspace_id
			|| self.task.workspace_id != key.workspace_id
			|| self.task.id != key.task_id
			|| self.event.duty_id != self.duty.id
			|| self.event.outcome != EventOutcome::Started
			|| self.task.duty_event_id != Some(self.event.id)
			|| key.initiating_event_key != InitiatingEvent::of_task(self.task).key()
		{
			return Err(ConsentRefusal::OtherCall);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
