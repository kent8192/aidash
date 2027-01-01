//! A Task reserves an action in one transaction, dispatches it once outside any
//! transaction, and reconciles that same record even after its Run ends (ADR 0286).
use crate::coordination::{TaskState, WorkspaceState};
use crate::{Error, Result};
use aidash_domain::{
	AdvanceConsent, Consent, ExactCall, ExternalOperation, RunAuthority, TaskId, WaitReason,
	consent::{CallEffect, ConsentRefusal, ConsentStatus},
	external_operations::{
		Answer, Answered, ClaimHold, Cover, CoveredBy, DispatchChecks, DispatchPermit,
		InitiatingEvent, Joined, NewOperation, OperationKey, OperationState, Payload,
		ReceiptSource, Settlement, VerifiedReceipt,
	},
	ids::{AttemptId, ConnectionId, ConsentId, IdentityId, MessageId, OperationId},
	refusal::WorkRefusal,
	task::Leave,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

mod transport;
pub use transport::*;

/// Host input for a single action. The host derives the effect from the bound
/// contract and the live schema, including any new private disclosure.
#[derive(Debug, Clone)]
pub struct Action {
	/// A specific person's request, or the current Goal or Duty event if absent.
	pub request: Option<MessageId>,
	pub connection_id: ConnectionId,
	pub operation: String,
	pub target: String,
	pub payload: Payload,
	pub effect: CallEffect,
	pub claim: Option<ClaimHold>,
	pub attempt_id: Option<AttemptId>,
}

impl Action {
	fn key(&self, state: &TaskState) -> Result<OperationKey> {
		let event = if let Some(id) = self.request {
			let message = state
				.messages
				.iter()
				.find(|m| m.id == id)
				.ok_or_else(|| Error::NotFound("initiating request".into()))?;
			InitiatingEvent::of_request(&state.task, message)?
		} else {
			InitiatingEvent::of_task(&state.task)
		};
		let call = ExactCall::new(
			self.connection_id,
			&self.payload.destination,
			&self.operation,
			&self.target,
			&self.payload.arguments,
		)?;
		Ok(OperationKey::new(event, &call))
	}
}

fn requires_consent(error: &aidash_domain::Error) -> bool {
	matches!(
		error.work_refusal(),
		Some(WorkRefusal::Consent(
			ConsentRefusal::Undecided
				| ConsentRefusal::AdvanceEnded
				| ConsentRefusal::DeciderLeft
				| ConsentRefusal::OtherCall
		))
	)
}

/// What holds up whoever waits for `operation`.
fn awaited(operation: &ExternalOperation) -> WaitReason {
	match operation.state {
		OperationState::ConsentPending | OperationState::PayloadConflict => WaitReason::Consent,
		_ => WaitReason::ExternalOperation,
	}
}

/// Work still requiring a decision from this person.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Approval {
	Consent {
		consent: Box<Consent>,
		arguments: Value,
	},
	PickPayload(Box<ExternalOperation>),
	Reconcile(Box<ExternalOperation>),
}

impl TaskState {
	pub(crate) fn cancel_unsent_operations(
		&mut self,
		recipients: &std::collections::BTreeSet<aidash_domain::RunId>,
		now: DateTime<Utc>,
	) -> Result<()> {
		for index in 0..self.operations.len() {
			let op = &mut self.operations[index];
			if recipients.contains(&op.dispatcher_run_id) && op.cancel_before_send(now) {
				let id = op.id;
				self.invalidate_consents(id);
				self.wake_dependents(index, now)?;
			}
		}
		Ok(())
	}

	fn operation_index(&self, id: OperationId) -> Result<usize> {
		self.operations
			.iter()
			.position(|op| {
				op.id == id
					&& op.key.task_id == self.task.id
					&& op.key.workspace_id == self.task.workspace_id
			})
			.ok_or_else(|| Error::NotFound("external operation".into()))
	}

	fn check_hold(
		&self,
		auth: RunAuthority,
		hold: Option<ClaimHold>,
		now: DateTime<Utc>,
	) -> Result<()> {
		if let Some(held) = hold {
			let claim = self.claim(held.claim_id)?;
			claim
				.authorizes(auth.run_id, held.claim_generation, now)
				.map_err(aidash_domain::Error::from)?;
		}
		Ok(())
	}

	fn ask_consent(&mut self, index: usize, now: DateTime<Utc>) -> ConsentId {
		let op = &mut self.operations[index];
		op.state = OperationState::ConsentPending;
		op.consent = None;
		op.updated_at = now;
		let id = Uuid::new_v4().into();
		self.consents.push(Consent::ask(id, op, now));
		id
	}

	fn invalidate_consents(&mut self, id: OperationId) {
		for consent in &mut self.consents {
			if consent.operation_id == id
				&& matches!(
					consent.status,
					ConsentStatus::Pending | ConsentStatus::Approved
				) {
				consent.status = ConsentStatus::Invalidated;
			}
		}
	}

	/// If a response arrived before the wait was installed, the same transaction
	/// releases that wait. A consent wakes only the dispatcher while peers go on to wait
	/// for the outcome.
	fn wake_dependents(&mut self, index: usize, now: DateTime<Utc>) -> Result<()> {
		let op = &self.operations[index];
		let (wake, wait): (Vec<_>, Vec<_>) = self
			.operation_waits
			.iter()
			.filter(|&(_, id)| *id == op.id)
			.map(|(&run, _)| run)
			.partition(|run| {
				!op.holds_up_dependents()
					|| (op.state == OperationState::Reserved && *run == op.dispatcher_run_id)
			});
		for id in wait {
			if let Some(run) = self.runs.get_mut(&id) {
				run.wait_reason = Some(awaited(op));
			}
		}
		let input =
			json!({"operation_id":op.id,"state":op.state,"dependent_work_stopped":op.is_stopped()});
		for run in wake {
			self.resolve_wait(run, input.clone(), now)?;
		}
		Ok(())
	}
}

impl WorkspaceState {
	/// Nothing leaves any more through a Connection that this Workspace has lost.
	pub(crate) fn stop_lost_operations(&mut self, now: DateTime<Utc>) -> Result<()> {
		let mut lost = Vec::new();
		for state in self.tasks.values() {
			for (index, op) in state.operations.iter().enumerate() {
				if !op.was_sent() && !op.is_stopped() && self.has_lost(op.key.connection_id) {
					lost.push((state.task.id, index));
				}
			}
		}
		for (task, index) in lost {
			let state = self.task_mut(task)?;
			let op = &mut state.operations[index];
			op.state = OperationState::Stopped;
			op.updated_at = now;
			let id = op.id;
			state.invalidate_consents(id);
			state.wake_dependents(index, now)?;
		}
		Ok(())
	}

	fn advance_cover<'a>(
		&'a self,
		state: &'a TaskState,
		op: &ExternalOperation,
		expected: Option<ConsentId>,
		now: DateTime<Utc>,
	) -> Option<Cover<'a>> {
		let event_id = state.task.duty_event_id?;
		let event = self.duties.events.iter().find(|e| e.id == event_id)?;
		let duty = self.duties.duties.get(&event.duty_id)?;
		let requester = self.access(state.task.requester_identity_id).ok()?;
		let granter = |grant: &AdvanceConsent| self.access(grant.granted_by).ok();
		let consent = self.duties.advance_consents.iter().find(|grant| {
			expected.is_none_or(|id| grant.id == id)
				&& grant
					.permits(granter(grant), duty.id, &op.call(), now)
					.is_ok()
		})?;
		Some(Cover::Advance {
			consent,
			granter: granter(consent),
			execution: duty.execution(event, &state.task, requester),
		})
	}

	fn cover<'a>(
		&'a self,
		state: &'a TaskState,
		op: &ExternalOperation,
		now: DateTime<Utc>,
	) -> Option<Cover<'a>> {
		match op.consent? {
			CoveredBy::Consent(id) => {
				let consent = state.consents.iter().find(|c| c.id == id)?;
				Some(Cover::Exact {
					consent,
					task: &state.task,
					decider: consent.decided_by.and_then(|by| self.access(by).ok()),
				})
			}
			CoveredBy::AdvanceConsent(id) => self.advance_cover(state, op, Some(id), now),
		}
	}

	/// The repository locks the Task and inserts under the unique intent key.
	/// A join keeps the first dispatch, its spending attribution and its receipts.
	pub fn reserve_external(
		&mut self,
		auth: RunAuthority,
		mut action: Action,
		now: DateTime<Utc>,
	) -> Result<ExternalOperation> {
		let run = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let connection = self.connection(action.connection_id)?;
		action.payload.arguments.sort_all_objects();
		let key = action.key(state)?;
		if let Some(index) = state.operations.iter().position(|op| op.key == key) {
			let mut op = state.operations[index].clone();
			let joined = op.join(&action.payload, connection, run, &auth, now)?;
			if joined == Joined::Conflict {
				let state = self.task_mut(auth.task_id)?;
				state.invalidate_consents(op.id);
				op.consent = None;
				state.operations[index] = op.clone();
			}
			return Ok(op);
		}
		self.guard_workspace_action(state, &key, action.effect)?;
		state.check_hold(auth, action.claim, now)?;
		if let Some(id) = action.attempt_id {
			let attempt = self
				.reservations
				.get(&id)
				.ok_or_else(|| Error::NotFound("inference attempt".into()))?;
			if attempt.workspace_id != auth.workspace_id
				|| attempt.task_id != auth.task_id
				|| attempt.run_id != auth.run_id
				|| attempt.execution_generation != auth.generation
			{
				return Err(Error::Conflict(
					"the operation must name its own attempt".into(),
				));
			}
		}
		let new = NewOperation {
			id: Uuid::new_v4().into(),
			key,
			payload: action.payload,
			effect: action.effect,
			claim: action.claim,
			attempt_id: action.attempt_id,
		};
		let mut op = ExternalOperation::reserve(new, connection, run, &auth, now)?;
		if op.state == OperationState::ConsentPending
			&& let Some(cover) = self.advance_cover(state, &op, None, now)
			&& let Err(error) = op.consented(cover, now)
			&& !requires_consent(&error)
		{
			return Err(error.into());
		}
		let state = self.task_mut(auth.task_id)?;
		if op.state == OperationState::ConsentPending {
			state
				.consents
				.push(Consent::ask(Uuid::new_v4().into(), &op, now));
		}
		state.operations.push(op.clone());
		Ok(op)
	}

	pub fn approvals(&self, person: IdentityId) -> Result<Vec<Approval>> {
		let access = self.access(person)?;
		let mut pending = vec![];
		for state in self.tasks.values() {
			if state.task.workspace_id != self.workspace.id
				|| access
					.require_requester_or_administrator(state.task.requester_identity_id)
					.is_err()
			{
				continue;
			}
			for op in &state.operations {
				if op.key.workspace_id != self.workspace.id || op.key.task_id != state.task.id {
					continue;
				}
				match op.state {
					OperationState::ConsentPending if state.task.status.is_open() => {
						if let Some(consent) = state
							.consents
							.iter()
							.find(|c| c.operation_id == op.id && c.status == ConsentStatus::Pending)
						{
							pending.push(Approval::Consent {
								consent: Box::new(consent.clone()),
								arguments: op.arguments_json.clone(),
							});
						}
					}
					OperationState::PayloadConflict if state.task.status.is_open() => {
						pending.push(Approval::PickPayload(Box::new(op.clone())))
					}
					OperationState::DispatchedOutcomeUnknown if !op.is_stopped() => {
						pending.push(Approval::Reconcile(Box::new(op.clone())))
					}
					_ => {}
				}
			}
		}
		Ok(pending)
	}

	/// A choice resolves the disagreement. The chosen payload needs its own
	/// permission, even when the person picks the original proposal.
	pub fn pick_payload(
		&mut self,
		person: IdentityId,
		task: TaskId,
		id: OperationId,
		picked: &ExactCall,
		now: DateTime<Utc>,
	) -> Result<ConsentId> {
		let by = self.access(person)?;
		let state = self.task_mut(task)?;
		state
			.task
			.require_open()
			.map_err(aidash_domain::Error::from)?;
		let index = state.operation_index(id)?;
		state.operations[index].pick_payload(by, &state.task, picked, now)?;
		state.invalidate_consents(id);
		Ok(state.ask_consent(index, now))
	}

	pub fn decide_consent(
		&mut self,
		person: IdentityId,
		task: TaskId,
		id: ConsentId,
		shown: &ExactCall,
		approve: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		// It may wait for a new key meanwhile. The dispatch asks about that.
		let connection = &self.registry.connection(shown.connection_id)?.scope;
		connection
			.for_workspace(&self.workspace)?
			.scope()
			.covers(shown)
			.map_err(aidash_domain::Error::from)?;
		let state = self.task_mut(task)?;
		state
			.task
			.require_open()
			.map_err(aidash_domain::Error::from)?;
		let c = state
			.consents
			.iter()
			.position(|c| c.id == id)
			.ok_or_else(|| Error::NotFound("tool consent".into()))?;
		let mut consent = state.consents[c].clone();
		let index = state.operation_index(consent.operation_id)?;
		let op = &mut state.operations[index];
		if op.state != OperationState::ConsentPending || op.call() != *shown {
			return Err(Error::Conflict("the call has changed".into()));
		}
		consent.decide(by, &state.task, shown, approve, now)?;
		if approve {
			op.consented(
				Cover::Exact {
					consent: &consent,
					task: &state.task,
					decider: Some(by),
				},
				now,
			)?;
		} else {
			op.answer(by, &state.task, Answer::StopDependentWork, now)?;
		}
		state.consents[c] = consent;
		state.wake_dependents(index, now)
	}

	/// A successor must still hold the same resource. The previous grant cannot
	/// authorize it, even after a receipt proves the call never left.
	pub fn take_dispatch(
		&mut self,
		auth: RunAuthority,
		id: OperationId,
		hold: Option<ClaimHold>,
		now: DateTime<Utc>,
	) -> Result<()> {
		let run = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let index = state.operation_index(id)?;
		let mut op = state.operations[index].clone();
		if op.is_stopped() || op.claim.map(|h| h.claim_id) != hold.map(|h| h.claim_id) {
			return Err(Error::Conflict("the dispatch right cannot move".into()));
		}
		self.connection(op.key.connection_id)?
			.scope()
			.covers(&op.call())
			.map_err(aidash_domain::Error::from)?;
		state.check_hold(auth, hold, now)?;
		if op.state == OperationState::DefinitelyNotSent {
			op.rearm(run, &auth, now)?;
		} else {
			let old = state
				.runs
				.get(&op.dispatcher_run_id)
				.ok_or_else(|| Error::NotFound("dispatcher".into()))?;
			op.take_over(old, run, &auth, now)?;
		}
		op.claim = hold;
		self.task_mut(auth.task_id)?.operations[index] = op;
		Ok(())
	}

	/// Commit the returned decision before handing the unique permit to Egress.
	/// Stale approvals and changes to a tool's schema return to ordinary consent.
	pub fn dispatch_external(
		&mut self,
		auth: RunAuthority,
		id: OperationId,
		effect: CallEffect,
		now: DateTime<Utc>,
	) -> Result<DispatchDecision> {
		let run = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let index = state.operation_index(id)?;
		let mut op = state.operations[index].clone();
		let connection = self.connection(op.key.connection_id)?;
		connection
			.scope()
			.covers(&op.call())
			.map_err(aidash_domain::Error::from)?;
		if op.dispatcher_run_id != auth.run_id || op.state != OperationState::Reserved {
			return Err(Error::Conflict(
				"the operation is not reserved for this dispatcher".into(),
			));
		}
		self.guard_workspace_action(state, &op.key, effect)?;
		op.arguments_json.sort_all_objects();
		if aidash_domain::registry::digest(&op.arguments_json) != op.arguments_sha256 {
			return Err(Error::Conflict(
				"the stored arguments changed after reservation".into(),
			));
		}
		op.take_over(run, run, &auth, now)?;
		state.check_hold(auth, op.claim, now)?;
		let cover = self.cover(state, &op, now);
		let checks = DispatchChecks {
			dispatcher: run,
			authority: &auth,
			claim: op
				.claim
				.map(|held| state.claim(held.claim_id))
				.transpose()?,
			connection,
			cover,
		};
		if op.consent.is_some() || effect == CallEffect::KnownRead {
			match op.dispatch(checks, now) {
				Ok(permit) => {
					self.task_mut(auth.task_id)?.operations[index] = op;
					return Ok(DispatchDecision::Send(Box::new(permit)));
				}
				Err(error) if requires_consent(&error) => {}
				Err(error) => return Err(error.into()),
			}
		}
		let state = self.task_mut(auth.task_id)?;
		state.invalidate_consents(id);
		Ok(DispatchDecision::ConsentRequired(
			state.ask_consent(index, now),
		))
	}

	pub fn wait_external(
		&mut self,
		auth: RunAuthority,
		id: OperationId,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let index = state.operation_index(id)?;
		let reason = awaited(&state.operations[index]);
		self.leave(auth, Leave::Wait(reason), now)?;
		let state = self.task_mut(auth.task_id)?;
		state.operation_waits.insert(auth.run_id, id);
		state.wake_dependents(index, now)
	}

	/// A report is retained but never wakes a dependent, changes an outcome
	/// or releases a reservation. A supplied reference must first be verified.
	pub fn answer_operation(
		&mut self,
		person: IdentityId,
		task: TaskId,
		id: OperationId,
		answer: Answer,
		now: DateTime<Utc>,
	) -> Result<Answered> {
		let by = self.access(person)?;
		let state = self.task_mut(task)?;
		let index = state.operation_index(id)?;
		let op = &mut state.operations[index];
		if op.state != OperationState::DispatchedOutcomeUnknown {
			return Err(Error::Conflict(
				"the operation has no unknown outcome".into(),
			));
		}
		if let Answer::Receipt(receipt) = &answer
			&& (receipt.receipt().source != ReceiptSource::PersonSupplied
				|| receipt.receipt().supplied_by != Some(person))
		{
			return Err(Error::Invalid(
				"this receipt is not from the person answering".into(),
			));
		}
		let answered = op.answer(by, &state.task, answer, now)?;
		state.wake_dependents(index, now)?;
		Ok(answered)
	}

	/// The trusted receipt adapter has checked the exact dispatch. Late
	/// receipts survive lease loss and never grant the old Run a write.
	pub fn settle_external(
		&mut self,
		task: TaskId,
		id: OperationId,
		receipt: VerifiedReceipt,
		now: DateTime<Utc>,
	) -> Result<Settlement> {
		if receipt.receipt().source == ReceiptSource::PersonSupplied {
			return Err(Error::Invalid(
				"a person must answer the operation directly".into(),
			));
		}
		let state = self.task_mut(task)?;
		let index = state.operation_index(id)?;
		let settlement = state.operations[index].settle(receipt, now)?;
		state.wake_dependents(index, now)?;
		Ok(settlement)
	}
}

#[derive(Debug)]
#[must_use]
pub enum DispatchDecision {
	Send(Box<DispatchPermit>),
	ConsentRequired(ConsentId),
}

#[cfg(test)]
mod tests;

impl WorkspaceState {
	/// Compare host-owned initiating evidence before handing out a dispatch permit.
	/// A fresh human Message and a new scheduled event are independent requests.
	fn guard_workspace_action(
		&self,
		task: &TaskState,
		key: &OperationKey,
		effect: CallEffect,
	) -> Result<()> {
		if matches!(effect, CallEffect::KnownRead)
			|| key.initiating_event_key.starts_with("message:")
			|| key.target_key.trim().is_empty()
		{
			return Ok(());
		}
		let root = self.cause(task).map_or(task.task.id, |c| c.root);
		let event = |state: &TaskState| {
			self.duties
				.events
				.iter()
				.find(|e| Some(e.id) == state.task.duty_event_id)
		};
		let purpose = |state: &TaskState, k: &OperationKey| {
			state
				.goals
				.iter()
				.find(|g| format!("goal:{}", g.revision) == k.initiating_event_key)
				.map(|g| {
					g.text
						.as_str()
						.split_whitespace()
						.collect::<Vec<_>>()
						.join(" ")
				})
		};
		for other in self
			.tasks
			.values()
			.filter(|s| s.task.id != task.task.id && s.task.workspace_id == task.task.workspace_id)
		{
			let chain = root == self.cause(other).map_or(other.task.id, |c| c.root);
			let same_case = !task.discovery.cases.is_disjoint(&other.discovery.cases);
			for previous in &other.operations {
				let past = &previous.key;
				if previous.is_stopped() && previous.dispatched_at.is_none()
					|| matches!(
						previous.state,
						OperationState::DefinitelyNotSent | OperationState::Stopped
					) || past.connection_id != key.connection_id
					|| past.operation_name != key.operation_name
					|| past.target_key != key.target_key
					|| past.initiating_event_key.starts_with("message:")
				{
					continue;
				}
				let same_request = match (event(task), event(other)) {
					(Some(a), Some(b)) => a.external_event_key == b.external_event_key && same_case,
					(None, None) => {
						purpose(task, key).is_some_and(|p| Some(p) == purpose(other, past))
							&& (same_case
								|| task.discovery.cases.is_empty()
								|| other.discovery.cases.is_empty())
					}
					_ => false,
				};
				if chain || same_request {
					return Err(Error::Conflict("Another Task already holds this external action. Check its outcome before requesting another.".into()));
				}
			}
		}
		Ok(())
	}
}
