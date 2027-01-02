//! One durable record for each intended external action of a Task (ADR 0286).
//!
//! The record is found by what was asked for, not by who acts on it: two Agents that answer the
//! same event find the same one, and so does a successor after a crash. It is written before the
//! call leaves. From then on the outcome is unknown until a receipt says otherwise, and nobody's
//! word, no timeout and no second try can turn it back into "not sent".
use crate::consent::{
	AdvanceConsent, CallEffect, Consent, ConsentRefusal, Decision, ExactCall, WorkspaceConnection,
	decide,
};
use crate::ids::{
	AttemptId, ClaimGeneration, ClaimId, ConnectionId, ConsentId, DutyEventId, ExecutionGeneration,
	GoalRevision, IdentityId, MessageId, OperationId, RunId, TaskId, WorkspaceId,
};
use crate::message::{Author, Message};
use crate::registry::digest;
use crate::task::{RunAuthority, Task, TaskRun};
use crate::text::{refusals, text_enum};
use crate::work_claims::WorkClaim;
use crate::workspace::Access;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ARGUMENTS_BYTES: usize = 1024 * 1024;

text_enum! {
	pub enum OperationState {
		/// Its dispatcher may send it once every check holds.
		Reserved => "reserved",
		/// Waits for a person's consent to exactly this call.
		ConsentPending => "consent_pending",
		/// Two Runs want different calls for the same intent. A person picks one before any leaves.
		PayloadConflict => "payload_conflict",
		/// It left, or may have. Written before the call, so a crash cannot hide it.
		DispatchedOutcomeUnknown => "dispatched_outcome_unknown",
		Succeeded => "succeeded",
		/// A receipt shows that nothing reached the service.
		DefinitelyNotSent => "definitely_not_sent",
		/// A receipt shows that the service refused or failed it.
		FailedAfterSend => "failed_after_send",
		/// Ended before it was ever sent.
		Stopped => "stopped",
	}
}

refusals! {
	/// Why an external action does not happen now.
	pub enum OperationRefusal {
		OutcomeUnknown { operation: OperationId } => (
			"operation_outcome_unknown", MaySucceed,
			"Operation {operation} was sent and its outcome is not known. It is not sent again before a receipt settles it."
		),
		AlreadySent { operation: OperationId } => (
			"operation_already_sent", FailsAgain,
			"Operation {operation} for the same request was sent with other arguments. Another effect needs a request of its own."
		),
		Settled { operation: OperationId } => (
			"operation_settled", FailsAgain,
			"Operation {operation} for the same request has its outcome already."
		),
		PayloadConflict { operation: OperationId } => (
			"operation_payload_conflict", MaySucceed,
			"Operation {operation} has two proposals with different arguments. A person decides which one is sent."
		),
		ConsentPending { operation: OperationId } => (
			"operation_consent_pending", MaySucceed,
			"Operation {operation} waits for a person's consent."
		),
		Stopped { operation: OperationId } => (
			"operation_stopped", FailsAgain,
			"Operation {operation} was stopped before it was sent."
		),
		HeldByAnother { operation: OperationId } => (
			"operation_held", MaySucceed,
			"Another Run holds the right to send operation {operation}."
		),
	}
}

/// What asked for the action. A repeat on purpose has a request of its own.
///
/// A Run cannot make one up: its id, a retry or a payload is no request. It belongs to one Task, so
/// a request made in another cannot stand in for a new one here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InitiatingEvent {
	workspace_id: WorkspaceId,
	task_id: TaskId,
	event: Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Event {
	Goal(GoalRevision),
	Request(MessageId),
	Duty(DutyEventId),
}

impl InitiatingEvent {
	fn in_task(task: &Task, event: Event) -> Self {
		Self {
			workspace_id: task.workspace_id,
			task_id: task.id,
			event,
		}
	}

	/// What the Task was started for: the Duty event behind it, or the Goal in force.
	pub fn of_task(task: &Task) -> Self {
		Self::in_task(
			task,
			match task.duty_event_id {
				Some(event) => Event::Duty(event),
				None => Event::Goal(task.current_goal_revision),
			},
		)
	}

	/// A person asked for it in this Task. An Agent's Message is no request.
	pub fn of_request(task: &Task, message: &Message) -> Result<Self> {
		if message.task_id != task.id || message.workspace_id != task.workspace_id {
			return Err(Error::Invalid("the Message belongs to another Task".into()));
		}
		match message.author {
			Author::Person(_) => Ok(Self::in_task(task, Event::Request(message.id))),
			Author::Run(_) | Author::System => Err(Error::Invalid(
				"only a person's Message is a request for an external action".into(),
			)),
		}
	}

	pub fn key(self) -> String {
		match self.event {
			Event::Goal(revision) => format!("goal:{revision}"),
			Event::Request(message) => format!("message:{message}"),
			Event::Duty(event) => format!("duty_event:{event}"),
		}
	}
}

/// The identity of an intended action. Unique in the database.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct OperationKey {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub initiating_event_key: String,
	pub connection_id: ConnectionId,
	pub operation_name: String,
	pub target_key: String,
}

impl OperationKey {
	pub fn new(event: InitiatingEvent, call: &ExactCall) -> Self {
		Self {
			workspace_id: event.workspace_id,
			task_id: event.task_id,
			initiating_event_key: event.key(),
			connection_id: call.connection_id,
			operation_name: call.operation.clone(),
			target_key: call.target.clone(),
		}
	}

	fn call(&self, payload: &Payload) -> ExactCall {
		ExactCall {
			connection_id: self.connection_id,
			destination: payload.destination.clone(),
			operation: self.operation_name.clone(),
			target: self.target_key.clone(),
			arguments_sha256: digest(&payload.arguments),
		}
	}

	/// The Connection is the one that the Workspace of the Task may use.
	fn require_in(
		&self,
		connection: WorkspaceConnection<'_>,
	) -> std::result::Result<(), ConsentRefusal> {
		if connection.workspace_id() == self.workspace_id {
			Ok(())
		} else {
			Err(ConsentRefusal::OutsideScope)
		}
	}

	/// The call that `payload` makes of this action, once `by` may ask for it: it works on the Task,
	/// and the Connection allows the call.
	fn admit(
		&self,
		payload: &Payload,
		connection: WorkspaceConnection<'_>,
		by: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<ExactCall> {
		self.admits(by, authority, now)?;
		self.require_in(connection)?;
		let call = self.call(payload);
		connection.scope().covers(&call)?;
		if payload.arguments.to_string().len() > MAX_ARGUMENTS_BYTES {
			return Err(Error::Invalid(
				"the arguments of an external operation are at most 1 MiB".into(),
			));
		}
		Ok(call)
	}

	/// Whether `by` works on the Task that the action belongs to. Reserving, taking over, sending
	/// and sending again all need it.
	fn admits(&self, by: &TaskRun, authority: &RunAuthority, now: DateTime<Utc>) -> Result<()> {
		Ok(by.admits_work_on(self.workspace_id, self.task_id, authority, now)?)
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExternalOperation {
	pub id: OperationId,
	#[serde(flatten)]
	pub key: OperationKey,
	/// The host it goes to. With the arguments, it is what may be sent and nothing else.
	pub destination: String,
	pub arguments_json: Value,
	pub arguments_sha256: String,
	/// What a second Run would send instead, until a person decides.
	pub conflicting: Option<Payload>,
	/// What it leaves under. `None` where nobody has to be asked, and while someone is asked.
	pub consent: Option<CoveredBy>,
	pub dispatcher_run_id: RunId,
	pub dispatcher_execution_generation: ExecutionGeneration,
	/// The Work Claim the action belongs to, if it is exclusive work.
	pub claim: Option<ClaimHold>,
	/// The charge of the original attempt, settled once.
	pub attempt_id: Option<AttemptId>,
	pub state: OperationState,
	/// Everything anyone supplied about the outcome, in order. Never edited.
	pub receipts: Vec<Receipt>,
	/// What people said that proves nothing, kept beside the receipts.
	pub reports: Vec<Report>,
	/// Set when a person ended what depends on an unknown outcome.
	pub dependent_work_stopped_at: Option<DateTime<Utc>>,
	/// When it last left. It stays when the call is made ready to leave again.
	pub dispatched_at: Option<DateTime<Utc>>,
	pub settled_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

/// What one action sends, and where to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Payload {
	pub destination: String,
	pub arguments: Value,
}

/// The consent a call left or will leave under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum CoveredBy {
	/// A person's, to this exact call.
	Consent(ConsentId),
	/// An Administrator's, given to a Duty in advance.
	AdvanceConsent(ConsentId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClaimHold {
	pub claim_id: ClaimId,
	pub claim_generation: ClaimGeneration,
}

/// An action as a Run wants it.
#[derive(Debug, Clone)]
pub struct NewOperation {
	pub id: OperationId,
	pub key: OperationKey,
	pub payload: Payload,
	/// What it does outside, as far as Aidash knows. It decides whether a person is asked.
	pub effect: CallEffect,
	pub claim: Option<ClaimHold>,
	pub attempt_id: Option<AttemptId>,
}

/// How a request for an action relates to the record that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joined {
	/// The same action with the same payload.
	Same,
	/// Another payload for the same action. Nothing leaves before a person picks.
	Conflict,
}

impl ExternalOperation {
	/// Write the record before anything is sent. The caller inserts it under the unique key; when
	/// one exists, [`join`](Self::join) it instead. What the Connection does not allow is never
	/// recorded: nobody could consent to it.
	pub fn reserve(
		new: NewOperation,
		connection: WorkspaceConnection<'_>,
		by: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let call = new
			.key
			.admit(&new.payload, connection, by, authority, now)?;
		let decision = decide(connection, &call, new.effect)?;
		Ok(Self {
			id: new.id,
			key: new.key,
			destination: new.payload.destination,
			arguments_sha256: call.arguments_sha256,
			arguments_json: new.payload.arguments,
			conflicting: None,
			consent: None,
			dispatcher_run_id: by.id,
			dispatcher_execution_generation: authority.generation,
			claim: new.claim,
			attempt_id: new.attempt_id,
			state: match decision {
				Decision::Ask => OperationState::ConsentPending,
				Decision::Allow => OperationState::Reserved,
			},
			receipts: Vec::new(),
			reports: Vec::new(),
			dependent_work_stopped_at: None,
			dispatched_at: None,
			settled_at: None,
			created_at: now,
			updated_at: now,
		})
	}

	pub fn call(&self) -> ExactCall {
		ExactCall {
			connection_id: self.key.connection_id,
			destination: self.destination.clone(),
			operation: self.key.operation_name.clone(),
			target: self.key.target_key.clone(),
			arguments_sha256: self.arguments_sha256.clone(),
		}
	}

	/// Whether it left, or may have.
	pub fn was_sent(&self) -> bool {
		match self.state {
			OperationState::DispatchedOutcomeUnknown
			| OperationState::Succeeded
			| OperationState::FailedAfterSend => true,
			OperationState::Reserved
			| OperationState::ConsentPending
			| OperationState::PayloadConflict
			| OperationState::DefinitelyNotSent
			| OperationState::Stopped => false,
		}
	}

	/// Another request for the same action found this record. Whoever joins needs what it takes to
	/// reserve: a proposal nobody could have recorded is no conflict either.
	pub fn join(
		&mut self,
		payload: &Payload,
		connection: WorkspaceConnection<'_>,
		by: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Joined> {
		let call = self.key.admit(payload, connection, by, authority, now)?;
		let operation = self.id;
		if self.was_sent() {
			return if call == self.call() {
				Ok(Joined::Same)
			} else {
				Err(OperationRefusal::AlreadySent { operation }.into())
			};
		}
		if self.is_stopped() {
			return Err(OperationRefusal::Stopped { operation }.into());
		}
		if call == self.call() {
			return Ok(Joined::Same);
		}
		self.conflicting = Some(payload.clone());
		self.set(OperationState::PayloadConflict, now);
		Ok(Joined::Conflict)
	}

	/// Whether a person ended it. No later receipt starts it again.
	pub fn is_stopped(&self) -> bool {
		self.state == OperationState::Stopped || self.dependent_work_stopped_at.is_some()
	}

	/// A person picks which payload may be sent. The pick is no consent: the call it makes needs
	/// its own.
	pub fn pick_payload(
		&mut self,
		by: Access,
		task: &Task,
		picked: &ExactCall,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.require_answerer(by, task)?;
		if self.state != OperationState::PayloadConflict {
			return Err(Error::Conflict(
				"the operation has no conflict to decide".into(),
			));
		}
		let other = self
			.conflicting
			.as_ref()
			.filter(|other| self.key.call(other) == *picked);
		if let Some(other) = other {
			self.destination = other.destination.clone();
			self.arguments_sha256 = picked.arguments_sha256.clone();
			self.arguments_json = other.arguments.clone();
		} else if self.call() != *picked {
			return Err(Error::Invalid("nobody proposed this call".into()));
		}
		self.conflicting = None;
		self.consent = None;
		self.set(OperationState::ConsentPending, now);
		Ok(())
	}

	/// A consent that covers this exact call arrived.
	pub fn consented(&mut self, cover: Cover<'_>, now: DateTime<Utc>) -> Result<()> {
		if self.state != OperationState::ConsentPending {
			return Err(self.refuse_dispatch().into());
		}
		self.consent = Some(self.covered_by(cover, now)?);
		self.set(OperationState::Reserved, now);
		Ok(())
	}

	/// The consent in `cover`, if it covers this operation right now.
	fn covered_by(
		&self,
		cover: Cover<'_>,
		now: DateTime<Utc>,
	) -> std::result::Result<CoveredBy, ConsentRefusal> {
		match cover {
			Cover::Exact {
				consent,
				task,
				decider,
			} => {
				consent.permits(self, task, decider)?;
				Ok(CoveredBy::Consent(consent.id))
			}
			Cover::Advance {
				consent,
				granter,
				execution,
			} => {
				if consent.workspace_id != self.key.workspace_id {
					return Err(ConsentRefusal::OtherCall);
				}
				execution.check(&self.key)?;
				consent.permits(granter, execution.duty_id(), &self.call(), now)?;
				Ok(CoveredBy::AdvanceConsent(consent.id))
			}
		}
	}

	/// Move the right to send to a successor. Only an operation that has not left can move, and
	/// only once its dispatcher no longer executes: a live one keeps it.
	pub fn take_over(
		&mut self,
		dispatcher: &TaskRun,
		successor: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.key.admits(successor, authority, now)?;
		if self.was_sent() {
			return Err(self.refuse_dispatch().into());
		}
		if dispatcher.id != self.dispatcher_run_id {
			return Err(Error::Invalid(
				"the operation belongs to another Run".into(),
			));
		}
		if self.is_held_by(authority) {
			return Ok(());
		}
		// The same Run under a newer lease has fenced its older one. Another Run that waits for the
		// consent to this very call still means to send it.
		if dispatcher.id != successor.id
			&& !dispatcher.phase.has_ended()
			&& !dispatcher.lease_has_expired(now)
		{
			return Err(OperationRefusal::HeldByAnother { operation: self.id }.into());
		}
		self.dispatcher_run_id = authority.run_id;
		self.dispatcher_execution_generation = authority.generation;
		self.updated_at = now;
		Ok(())
	}

	fn is_held_by(&self, authority: &RunAuthority) -> bool {
		self.dispatcher_run_id == authority.run_id
			&& self.dispatcher_execution_generation == authority.generation
	}

	/// Record that the call leaves, then hand out the one permit to send it.
	///
	/// Everything that was true when the call was asked for is checked again here: the dispatcher,
	/// its Work Claim, the Connection and the consent.
	pub fn dispatch(
		&mut self,
		checks: DispatchChecks<'_>,
		now: DateTime<Utc>,
	) -> Result<DispatchPermit> {
		self.key.admits(checks.dispatcher, checks.authority, now)?;
		if self.state != OperationState::Reserved {
			return Err(self.refuse_dispatch().into());
		}
		if !self.is_held_by(checks.authority) {
			return Err(OperationRefusal::HeldByAnother { operation: self.id }.into());
		}
		if let Some(hold) = self.claim {
			let claim = checks
				.claim
				.filter(|claim| {
					claim.id == hold.claim_id
						&& claim.workspace_id == self.key.workspace_id
						&& claim.resource.task_id == self.key.task_id
				})
				.ok_or_else(|| Error::Invalid("the operation's Work Claim is missing".into()))?;
			claim.authorizes(self.dispatcher_run_id, hold.claim_generation, now)?;
		}
		self.key.require_in(checks.connection)?;
		checks.connection.scope().covers(&self.call())?;
		if self.consent.is_some() {
			let cover = checks.cover.ok_or(ConsentRefusal::Undecided)?;
			self.consent = Some(self.covered_by(cover, now)?);
		}
		// The time tells the tries of one operation apart, so no two share it.
		let left_at = self
			.dispatched_at
			.map_or(now, |former| now.max(former + Duration::microseconds(1)));
		self.dispatched_at = Some(left_at);
		self.set(OperationState::DispatchedOutcomeUnknown, now);
		Ok(DispatchPermit {
			dispatch: Dispatch {
				operation_id: self.id,
				left_at,
			},
			call: self.call(),
			arguments: self.arguments_json.clone(),
			authority: *checks.authority,
		})
	}

	/// The try that `dispatch` last let go, to find out what became of it. Taken before the check,
	/// it keeps what the check finds away from any later try.
	pub fn last_dispatch(&self) -> Option<Dispatch> {
		self.was_sent()
			.then_some(self.dispatched_at)
			.flatten()
			.map(|left_at| Dispatch {
				operation_id: self.id,
				left_at,
			})
	}

	fn refuse_dispatch(&self) -> OperationRefusal {
		let operation = self.id;
		match self.state {
			OperationState::DispatchedOutcomeUnknown => {
				OperationRefusal::OutcomeUnknown { operation }
			}
			OperationState::Succeeded | OperationState::FailedAfterSend => {
				OperationRefusal::Settled { operation }
			}
			OperationState::PayloadConflict => OperationRefusal::PayloadConflict { operation },
			OperationState::ConsentPending => OperationRefusal::ConsentPending { operation },
			OperationState::Stopped => OperationRefusal::Stopped { operation },
			OperationState::DefinitelyNotSent if self.is_stopped() => {
				OperationRefusal::Stopped { operation }
			}
			OperationState::Reserved | OperationState::DefinitelyNotSent => {
				OperationRefusal::HeldByAnother { operation }
			}
		}
	}

	/// Record what a receipt shows, whoever still runs. The first one about the call that left last
	/// settles the outcome and its charge for good. Any other is kept and changes nothing: what
	/// showed that an earlier try never left says nothing about the next one. The service's
	/// reference tells pieces of evidence apart, however each of them got here.
	pub fn settle(&mut self, receipt: VerifiedReceipt, now: DateTime<Utc>) -> Result<Settlement> {
		let VerifiedReceipt { dispatch, receipt } = receipt;
		if dispatch.operation_id != self.id {
			return Err(Error::Invalid(
				"the receipt was checked for another operation".into(),
			));
		}
		let outcome = receipt.outcome;
		let is_known = self.receipts.iter().any(|known| {
			known.reference == receipt.reference
				&& (known.outcome == outcome || outcome == ReceiptOutcome::NotSent)
		});
		let is_open = self.state == OperationState::DispatchedOutcomeUnknown
			&& Some(dispatch.left_at) == self.dispatched_at
			&& !is_known;
		self.receipts.push(receipt);
		self.updated_at = now;
		if !is_open {
			return Ok(Settlement::Repeated);
		}
		self.settled_at = Some(now);
		self.set(
			match outcome {
				ReceiptOutcome::Succeeded => OperationState::Succeeded,
				ReceiptOutcome::Failed => OperationState::FailedAfterSend,
				ReceiptOutcome::NotSent => OperationState::DefinitelyNotSent,
			},
			now,
		);
		Ok(Settlement::First(outcome))
	}

	/// What the Requester or an Administrator says about this operation, and no other (ADR 0286).
	pub fn answer(
		&mut self,
		by: Access,
		task: &Task,
		answer: Answer,
		now: DateTime<Utc>,
	) -> Result<Answered> {
		self.require_answerer(by, task)?;
		match answer {
			Answer::Receipt(receipt) => Ok(Answered::Settled(self.settle(receipt, now)?)),
			Answer::StopDependentWork => {
				self.updated_at = now;
				if self.was_sent() {
					// What may have happened outside stays unknown. Only the work here ends.
					self.dependent_work_stopped_at.get_or_insert(now);
				} else {
					self.set(OperationState::Stopped, now);
				}
				Ok(Answered::Stopped)
			}
			Answer::SaysNotDelivered(words) => {
				self.reports.push(Report {
					by: by.identity_id(),
					words,
					reported_at: now,
				});
				self.updated_at = now;
				Ok(Answered::StillUnknown)
			}
		}
	}

	/// End a reservation that has not left yet when its Run must reconsider (ADR 0294).
	pub fn cancel_before_send(&mut self, now: DateTime<Utc>) -> bool {
		if self.state != OperationState::Reserved {
			return false;
		}
		self.receipts.push(Receipt {
			source: ReceiptSource::ServiceRecord,
			reference: format!(
				"cancelled_before_send:{}:{}",
				self.id,
				now.timestamp_micros()
			),
			outcome: ReceiptOutcome::NotSent,
			supplied_by: None,
			recorded_at: now,
		});
		self.consent = None;
		self.settled_at = Some(now);
		self.set(OperationState::DefinitelyNotSent, now);
		true
	}

	/// Make ready to send again, after a receipt has shown that nothing was sent. A consent to this
	/// call still stands, because the call has not happened; whether it holds is checked again when
	/// the call leaves, like everything else. What a person stopped stays unsent.
	pub fn rearm(
		&mut self,
		by: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.key.admits(by, authority, now)?;
		if self.state != OperationState::DefinitelyNotSent || self.is_stopped() {
			return Err(self.refuse_dispatch().into());
		}
		self.dispatcher_run_id = by.id;
		self.dispatcher_execution_generation = authority.generation;
		self.settled_at = None;
		self.set(OperationState::Reserved, now);
		Ok(())
	}

	/// Whether work that needs this outcome has to wait. Everything else goes on.
	pub fn holds_up_dependents(&self) -> bool {
		match self.state {
			OperationState::Reserved
			| OperationState::ConsentPending
			| OperationState::PayloadConflict
			| OperationState::DispatchedOutcomeUnknown => self.dependent_work_stopped_at.is_none(),
			OperationState::Succeeded
			| OperationState::DefinitelyNotSent
			| OperationState::FailedAfterSend
			| OperationState::Stopped => false,
		}
	}

	fn require_answerer(&self, by: Access, task: &Task) -> Result<()> {
		if task.id != self.key.task_id {
			return Err(Error::Invalid("the operation is of another Task".into()));
		}
		by.within(self.key.workspace_id)?;
		by.require_requester_or_administrator(task.requester_identity_id)
	}

	fn set(&mut self, state: OperationState, now: DateTime<Utc>) {
		self.state = state;
		self.updated_at = now;
	}
}

/// What is true right before a call leaves.
#[derive(Debug, Clone)]
pub struct DispatchChecks<'a> {
	pub dispatcher: &'a TaskRun,
	pub authority: &'a RunAuthority,
	/// The current row of the operation's Work Claim, if it has one.
	pub claim: Option<&'a WorkClaim>,
	/// What the Connection allows the Workspace now.
	pub connection: WorkspaceConnection<'a>,
	/// `None` for a call that needs no consent.
	pub cover: Option<Cover<'a>>,
}

/// The consent a call may leave under, as it is stored now. The operation judges it itself, so a
/// result that was worked out for another call cannot be handed in.
#[derive(Debug, Clone, Copy)]
pub enum Cover<'a> {
	/// A person's answer about this call, with their current access.
	Exact {
		consent: &'a Consent,
		task: &'a Task,
		decider: Option<Access>,
	},
	/// Current Duty, event, Task and access of the granter for an advance grant.
	Advance {
		consent: &'a AdvanceConsent,
		granter: Option<Access>,
		execution: crate::duties::DutyExecution<'a>,
	},
}

/// One try to send an operation. A receipt is about one try, never about the operation as such.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
	operation_id: OperationId,
	left_at: DateTime<Utc>,
}

/// The right to send one call once. It is made by [`ExternalOperation::dispatch`] alone and cannot
/// be copied; the Egress gateway spends it.
#[derive(Debug, Serialize, Deserialize)]
#[must_use = "the operation is recorded as sent"]
pub struct DispatchPermit {
	dispatch: Dispatch,
	call: ExactCall,
	arguments: Value,
	authority: RunAuthority,
}

impl DispatchPermit {
	pub fn operation_id(&self) -> OperationId {
		self.dispatch.operation_id
	}

	/// What the receipt of this try is about.
	pub fn dispatch(&self) -> Dispatch {
		self.dispatch
	}

	pub fn call(&self) -> &ExactCall {
		&self.call
	}

	pub fn authority(&self) -> &RunAuthority {
		&self.authority
	}

	pub fn into_arguments(self) -> Value {
		self.arguments
	}
}

text_enum! {
	pub enum ReceiptSource {
		/// The answer on the connection the call was sent on.
		Response => "response",
		/// The service's own record, read by Aidash or sent by the service.
		ServiceRecord => "service_record",
		/// A reference a person supplied, which Aidash then found at the service.
		PersonSupplied => "person_supplied",
	}

	pub enum ReceiptOutcome {
		Succeeded => "succeeded",
		Failed => "failed",
		/// The request never reached the service.
		NotSent => "not_sent",
	}
}

/// Evidence about one operation's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Receipt {
	pub source: ReceiptSource,
	/// The service's name for it.
	pub reference: String,
	pub outcome: ReceiptOutcome,
	pub supplied_by: Option<IdentityId>,
	pub recorded_at: DateTime<Utc>,
}

/// A receipt Aidash checked against the service, for one try of one operation. Without a check
/// there is only a [`Report`].
///
/// It has no deserializer, so no request body can bring one along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedReceipt {
	dispatch: Dispatch,
	receipt: Receipt,
}

/// How an adapter checked that a receipt is about this very call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptCheck {
	/// It came back on the call's own connection.
	SameConnection,
	/// Aidash read the record at the service through the operation's Connection.
	ReadAtService,
	/// The service's signature on it is valid.
	Signature,
	/// Nothing at the service confirms it, such as a search that found no entry.
	Inconclusive,
}

impl VerifiedReceipt {
	/// `dispatch` is the try that was checked: the permit's, or the one read before the check began.
	pub fn new(dispatch: Dispatch, mut receipt: Receipt, check: ReceiptCheck) -> Result<Self> {
		receipt.reference = receipt.reference.trim().into();
		let is_verified = match check {
			ReceiptCheck::SameConnection => receipt.source == ReceiptSource::Response,
			ReceiptCheck::ReadAtService | ReceiptCheck::Signature => true,
			ReceiptCheck::Inconclusive => false,
		};
		if !is_verified || receipt.reference.is_empty() {
			return Err(Error::Invalid(
				"the receipt could not be verified at the service".into(),
			));
		}
		Ok(Self { dispatch, receipt })
	}

	pub fn receipt(&self) -> &Receipt {
		&self.receipt
	}
}

/// What a person said about an operation. It proves nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Report {
	pub by: IdentityId,
	pub words: String,
	pub reported_at: DateTime<Utc>,
}

/// What a person can do about an operation whose outcome is unknown. Marking it unsent and
/// sending it again are not among them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
	Receipt(VerifiedReceipt),
	StopDependentWork,
	SaysNotDelivered(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answered {
	Settled(Settlement),
	Stopped,
	StillUnknown,
}

/// Whether a receipt settled the operation. Only the first settlement moves money.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
	First(ReceiptOutcome),
	Repeated,
}
