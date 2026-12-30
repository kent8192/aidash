//! What waits for a person, in every Tenant and Workspace that is open to them.
//!
//! Nothing here is stored. An item is gone as soon as somebody has settled what it names.
use crate::{
	Error, OutsideTx, Result,
	coordination::{TaskState, WorkspaceState},
	external_operations::Approval,
	ports::{TenantRepository, WorkspaceRepository},
	registry::ConnectionState,
	tenants::{TenantDirectory, TenantState},
};
use aidash_domain::{
	BoardEntryKind, CandidateStatus, Duty, ExactCall, RunAlertKind, RunId, RunPhase, Task, TaskId,
	TaskStatus, TenantId, WaitReason, WorkspaceId,
	budgets::Purpose,
	duties::{DutyStatus, EventOutcome},
	ids::IdentityId,
	judgment::{AttemptState, Verdict},
	message::Author,
	workspace::Access,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use uuid::Uuid;

/// The most items of one answer. `total` still counts all of them.
const SHOWN: usize = 200;

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum InboxItemKind {
	/// A call to an outside service needs a decision.
	Consent,
	/// The Goal judge or an Agent asked something.
	JudgeQuestion,
	/// A Task has used up its judgments or reviews.
	LimitReached,
	/// A Budget has no room for the next call of a Task.
	BudgetExhausted,
	/// A Duty has to be reviewed, taken over or repaired.
	DutyAttention,
	/// A Connection needs its key or its sign-in again.
	ConnectionReconnect,
	/// A Run of an open Task is not going well.
	RunAlert,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InboxItem {
	/// The thing that waits, such as the consent, the Duty or the Connection.
	pub id: Uuid,
	pub kind: InboxItemKind,
	pub tenant_id: TenantId,
	/// Absent for what belongs to the Tenant.
	pub workspace_id: Option<WorkspaceId>,
	pub workspace_label: Option<String>,
	pub task_id: Option<TaskId>,
	pub task_title: Option<String>,
	/// The Run that a [`RunAlert`](InboxItemKind::RunAlert) is about, and what is wrong with it.
	pub run_id: Option<RunId>,
	pub alert_kind: Option<RunAlertKind>,
	pub summary: String,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Inbox {
	/// The newest first.
	pub items: Vec<InboxItem>,
	pub total: usize,
}

/// Why something waits, and since when.
type Waiting = (Uuid, String, DateTime<Utc>);

pub async fn inbox(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	repository: &(impl TenantRepository + WorkspaceRepository),
	person: IdentityId,
) -> Result<Inbox> {
	let mut items = Vec::new();
	for (tenant, _) in directory.identity_tenants(outside, person).await? {
		let found = repository
			.transact_tenant(outside, tenant.id, |state, _| state.attention(person))
			.await;
		items.extend(still_open(found)?);
		let workspaces = still_open(
			directory
				.tenant_workspaces(outside, tenant.id, person)
				.await,
		)?;
		for (workspace, is_member) in workspaces {
			if is_member {
				let found = repository
					.transact(outside, workspace.id, |state, now| {
						state.attention(person, now)
					})
					.await;
				items.extend(still_open(found)?);
			}
		}
	}
	items.sort_by_key(|item: &InboxItem| (Reverse(item.created_at), item.id));
	let total = items.len();
	items.truncate(SHOWN);
	Ok(Inbox { items, total })
}

/// Somebody can lose a Workspace while the others are being read.
fn still_open<T>(found: Result<Vec<T>>) -> Result<Vec<T>> {
	match found {
		Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => Ok(Vec::new()),
		found => found,
	}
}

impl TenantState {
	/// What of the Tenant itself waits for `person`.
	pub fn attention(&self, person: IdentityId) -> Result<Vec<InboxItem>> {
		if !self.access(person)?.role().administrates() {
			return Ok(Vec::new());
		}
		Ok(self
			.registry
			.connections
			.values()
			.filter(|connection| connection.state == ConnectionState::NeedsReconnection)
			.map(|connection| InboxItem {
				id: connection.id().get(),
				kind: InboxItemKind::ConnectionReconnect,
				tenant_id: self.tenant.id,
				workspace_id: None,
				workspace_label: None,
				task_id: None,
				task_title: None,
				run_id: None,
				alert_kind: None,
				summary: connection.name.clone(),
				created_at: connection.updated_at,
			})
			.collect())
	}
}

fn words(call: &ExactCall) -> String {
	format!("{} {} ({})", call.operation, call.target, call.destination)
}

impl WorkspaceState {
	/// What waits in this Workspace for `person`, who has to be in it. A Member sees what their own
	/// Tasks and Duties need, an administrator also what those of others do.
	pub fn attention(&self, person: IdentityId, now: DateTime<Utc>) -> Result<Vec<InboxItem>> {
		let by = self.access(person)?;
		let mut items = Vec::new();
		for approval in self.approvals(person)? {
			let (task, waiting) = match approval {
				Approval::Consent { consent, .. } => (
					consent.task_id,
					(consent.id.get(), words(&consent.call), consent.created_at),
				),
				Approval::PickPayload(op) | Approval::Reconcile(op) => (
					op.key.task_id,
					(op.id.get(), words(&op.call()), op.updated_at),
				),
			};
			let task = &self.task(task)?.task;
			items.push(self.item(InboxItemKind::Consent, Some(task), waiting));
		}
		for state in self.tasks.values() {
			let task = &state.task;
			if !task.status.is_open()
				|| by
					.require_requester_or_administrator(task.requester_identity_id)
					.is_err()
			{
				continue;
			}
			let asked = state.judge_questions();
			let is_limited = task.status == TaskStatus::WaitingForHuman && asked.is_empty();
			let mut add = |kind, waiting| items.push(self.item(kind, Some(task), waiting));
			for waiting in asked.into_iter().chain(state.run_questions()) {
				add(InboxItemKind::JudgeQuestion, waiting);
			}
			if is_limited {
				add(InboxItemKind::LimitReached, state.pause_notice());
			}
			if let Some(waiting) = self.lack_of_money(state, now) {
				add(InboxItemKind::BudgetExhausted, waiting);
			}
		}
		for alert in self.run_alerts(person, now)? {
			if alert.may_act && !alert.acknowledged {
				let task = &self.task(alert.task_id)?.task;
				let waiting = (alert.id, alert.summary, alert.detected_at);
				items.push(InboxItem {
					run_id: Some(alert.run_id),
					alert_kind: Some(alert.kind),
					..self.item(InboxItemKind::RunAlert, Some(task), waiting)
				});
			}
		}
		items.extend(
			self.duties
				.duties
				.values()
				.filter_map(|duty| self.duty_trouble(duty, by))
				.map(|waiting| self.item(InboxItemKind::DutyAttention, None, waiting)),
		);
		Ok(items)
	}

	fn item(
		&self,
		kind: InboxItemKind,
		task: Option<&Task>,
		(id, summary, created_at): Waiting,
	) -> InboxItem {
		InboxItem {
			id,
			kind,
			tenant_id: self.tenant.id,
			workspace_id: Some(self.workspace.id),
			workspace_label: Some(self.workspace.label.clone()),
			task_id: task.map(|task| task.id),
			task_title: task.map(|task| task.title.clone()),
			run_id: None,
			alert_kind: None,
			summary,
			created_at,
		}
	}

	/// The refusal that keeps a Run of the Task, or its next review, from starting.
	fn lack_of_money(&self, state: &TaskState, now: DateTime<Utc>) -> Option<Waiting> {
		let task = &state.task;
		if task.status != TaskStatus::Active {
			return None;
		}
		let mut left: Vec<_> = state
			.runs
			.values()
			.filter(|run| !run.phase.has_ended())
			.collect();
		left.sort_by_key(|run| (run.last_progress_at, run.id));
		let (since, refusal) = if left.is_empty() {
			let refusal = self
				.budgets(task, now)
				.admit(Purpose::Participant, 1)
				.err()?;
			(task.updated_at, refusal.to_string())
		} else {
			left.into_iter()
				.filter(|run| {
					run.phase == RunPhase::Ready || state.budget_waits.contains_key(&run.id)
				})
				.find_map(|run| {
					let refusal = self.check_budget(run, now).err()?;
					Some((run.last_progress_at, refusal.words()))
				})?
		};
		Some((task.id.get(), refusal, since))
	}

	/// Why a Duty does not work, if `by` is somebody who can do something about it.
	fn duty_trouble(&self, duty: &Duty, by: Access) -> Option<Waiting> {
		let is_requester = duty.requester_identity_id == Some(by.identity_id());
		let (why, since) = match duty.status {
			DutyStatus::Stopped if duty.requester_identity_id.is_none() => {
				("Its Requester has left.".into(), duty.updated_at)
			}
			DutyStatus::Stopped
				if is_requester && duty.stop_reason.as_deref() == Some("awaiting_review") =>
			{
				("Review it to enable it.".into(), duty.updated_at)
			}
			DutyStatus::Draft if is_requester => {
				("Review it to enable it.".into(), duty.updated_at)
			}
			DutyStatus::Enabled if is_requester || by.role().administrates() => {
				let last = self
					.duties
					.events
					.iter()
					.filter(|event| event.duty_id == duty.id)
					.max_by_key(|event| (event.received_at, event.id))?;
				if !matches!(last.outcome, EventOutcome::Pending | EventOutcome::Failed) {
					return None;
				}
				(last.reason.clone()?, last.received_at)
			}
			_ => return None,
		};
		let summary = format!("{}: {why}", duty.definition.title);
		Some((duty.id.get(), summary, since))
	}
}

impl TaskState {
	/// What the Goal judge could not decide about the submissions for the current Goal.
	fn judge_questions(&self) -> Vec<Waiting> {
		self.candidates
			.iter()
			.filter(|candidate| {
				candidate.status == CandidateStatus::NeedsHumanDecision
					&& candidate.goal_revision == self.task.current_goal_revision
			})
			.filter_map(|candidate| {
				self.judgments.iter().rev().find_map(|attempt| {
					let Some(Verdict::NeedsHuman { question, .. }) = &attempt.verdict else {
						return None;
					};
					(attempt.candidate_id == candidate.id && attempt.state == AttemptState::Adopted)
						.then(|| {
							let since = attempt.settled_at.unwrap_or(attempt.started_at);
							(candidate.id.get(), question.clone(), since)
						})
				})
			})
			.collect()
	}

	/// What Agents asked before they left their Slots.
	fn run_questions(&self) -> Vec<Waiting> {
		self.runs
			.values()
			.filter(|run| run.wait_reason == Some(WaitReason::HumanQuestion))
			.filter_map(|run| {
				let asked = self.messages.iter().rev().find(|message| {
					message.author == Author::Run(run.id)
						&& message.board_kind == Some(BoardEntryKind::Question)
				})?;
				Some((asked.id.get(), asked.body.clone(), asked.created_at))
			})
			.collect()
	}

	/// What Aidash wrote when it paused the Task.
	fn pause_notice(&self) -> Waiting {
		let notice = self.messages.iter().rev().find(|message| {
			message.author == Author::System && message.board_kind == Some(BoardEntryKind::Question)
		});
		let (summary, since) = notice.map_or_else(
			|| ("How should the work go on?".into(), self.task.updated_at),
			|notice| (notice.body.clone(), notice.created_at),
		);
		(self.task.id.get(), summary, since)
	}
}

#[cfg(test)]
mod tests;
