//! Consent to one exact external action, and when it is needed (ADR 0286).
//!
//! The Owner configures what a Connection may reach. Inside that, a known read passes, and anything
//! that changes the outside, discloses private data for the first time or might do either waits for
//! the Requester or the Owner. Outside it, nobody's consent helps.
use crate::external_operations::ExternalOperation;
use crate::ids::{
	ConnectionId, ConsentId, DutyId, IdentityId, OperationId, RunId, TaskId, WorkspaceId,
};
use crate::registry::digest;
use crate::task::Task;
use crate::text::{refusals, text_enum};
use crate::workspace::{Access, Workspace};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// The longest an advance consent lasts before its Owner grants it again.
pub const MAX_ADVANCE_CONSENT: Duration = Duration::days(365);

refusals! {
	/// Why a consent does not cover a call.
	pub enum ConsentRefusal {
		OutsideScope => (
			"outside_connection_scope", FailsAgain,
			"The Connection does not allow this operation or destination. Consent cannot allow it either."
		),
		ConnectionRevoked => (
			"connection_revoked", FailsAgain,
			"The Owner revoked this Connection."
		),
		Undecided => ("consent_pending", MaySucceed, "Nobody has decided about this call yet."),
		Denied => ("consent_denied", FailsAgain, "A person denied this call."),
		/// Another target or other arguments make another call.
		OtherCall => (
			"consent_for_another_call", FailsAgain,
			"The consent is for another call: its target or arguments differ."
		),
		DeciderLeft => (
			"consent_decider_left", FailsAgain,
			"Whoever gave the consent is no longer the Requester or the Owner here."
		),
		AdvanceEnded => (
			"advance_consent_ended", FailsAgain,
			"The advance consent has expired or was withdrawn."
		),
	}
}

/// One call, down to its arguments. Equal calls have equal values here, and nothing else does.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExactCall {
	pub connection_id: ConnectionId,
	/// The host it goes to.
	pub destination: String,
	pub operation: String,
	/// What it acts on, such as a repository or a recipient.
	pub target: String,
	pub arguments_sha256: String,
}

impl ExactCall {
	/// Key order does not make other arguments: they are compared in canonical form.
	pub fn new(
		connection_id: ConnectionId,
		destination: impl Into<String>,
		operation: impl Into<String>,
		target: impl Into<String>,
		arguments: &Value,
	) -> Result<Self> {
		let (destination, operation, target) =
			(destination.into(), operation.into(), target.into());
		for part in [&destination, &operation, &target] {
			if part.trim().is_empty() || part.len() > 2048 || part.chars().any(char::is_control) {
				return Err(Error::Invalid(
					"an external call names its host, its operation and its target in 1 to 2048 bytes"
						.into(),
				));
			}
		}
		Ok(Self {
			connection_id,
			destination,
			operation,
			target,
			arguments_sha256: digest(arguments),
		})
	}
}

/// What the Owner allows one Connection to be used for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionScope {
	pub connection_id: ConnectionId,
	pub workspace_id: WorkspaceId,
	/// Host names. The Egress gateway enforces the same list on every byte.
	pub destinations: BTreeSet<String>,
	pub operations: BTreeSet<String>,
	pub revoked_at: Option<DateTime<Utc>>,
}

impl ConnectionScope {
	/// Checked again when the call leaves, not only when it is asked for.
	pub fn covers(&self, call: &ExactCall) -> std::result::Result<(), ConsentRefusal> {
		if self.revoked_at.is_some() {
			return Err(ConsentRefusal::ConnectionRevoked);
		}
		if self.connection_id != call.connection_id
			|| !self.operations.contains(&call.operation)
			|| !self.destinations.contains(&call.destination)
		{
			return Err(ConsentRefusal::OutsideScope);
		}
		Ok(())
	}
}

/// What a call does outside, as far as Aidash knows it. A tool's own word for it is not enough:
/// see [`ToolContract`](crate::tool::contract::ToolContract) for when a declared read counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEffect {
	/// Known to read only, and to send nothing private that the destination does not have.
	KnownRead,
	/// Reads, and sends private data of the Workspace somewhere new.
	Discloses,
	Changes,
	Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
	Allow,
	/// Ask the Requester or the Owner about this exact call.
	Ask,
}

/// Whether a call may leave, needs a person first, or is refused whatever anyone says.
pub fn decide(
	scope: &ConnectionScope,
	call: &ExactCall,
	effect: CallEffect,
) -> std::result::Result<Decision, ConsentRefusal> {
	scope.covers(call)?;
	Ok(match effect {
		CallEffect::KnownRead => Decision::Allow,
		CallEffect::Discloses | CallEffect::Changes | CallEffect::Uncertain => Decision::Ask,
	})
}

text_enum! {
	pub enum ConsentStatus {
		Pending => "pending",
		Approved => "approved",
		Denied => "denied",
		/// The call it was asked for changed before it left. It covers nothing any more.
		Invalidated => "invalidated",
	}
}

/// A question to a person about one exact call, with their answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Consent {
	pub id: ConsentId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub operation_id: OperationId,
	pub requested_by_run_id: RunId,
	pub call: ExactCall,
	pub status: ConsentStatus,
	pub decided_by: Option<IdentityId>,
	pub decided_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
}

impl Consent {
	/// Ask about what `operation` would send.
	pub fn ask(id: ConsentId, operation: &ExternalOperation, now: DateTime<Utc>) -> Self {
		Self {
			id,
			workspace_id: operation.key.workspace_id,
			task_id: operation.key.task_id,
			operation_id: operation.id,
			requested_by_run_id: operation.dispatcher_run_id,
			call: operation.call(),
			status: ConsentStatus::Pending,
			decided_by: None,
			decided_at: None,
			created_at: now,
		}
	}

	/// `shown` is the call the person had in front of them.
	pub fn decide(
		&mut self,
		by: Access,
		task: &Task,
		shown: &ExactCall,
		approve: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.within(self.workspace_id)?;
		if task.id != self.task_id {
			return Err(Error::Invalid("the consent is about another Task".into()));
		}
		by.require_requester_or_owner(task.requester_identity_id)?;
		if *shown != self.call {
			return Err(ConsentRefusal::OtherCall.into());
		}
		if self.status != ConsentStatus::Pending {
			return Err(Error::Conflict("the consent is already decided".into()));
		}
		self.status = if approve {
			ConsentStatus::Approved
		} else {
			ConsentStatus::Denied
		};
		self.decided_by = Some(by.identity_id());
		self.decided_at = Some(now);
		Ok(())
	}

	/// Whether it covers what `operation` would send right now. `decider` is the current access of
	/// whoever decided: someone who has left, or no longer answers for the Task, has no say in what
	/// leaves later.
	pub fn permits(
		&self,
		operation: &ExternalOperation,
		task: &Task,
		decider: Option<Access>,
	) -> std::result::Result<(), ConsentRefusal> {
		match self.status {
			ConsentStatus::Pending => return Err(ConsentRefusal::Undecided),
			ConsentStatus::Denied => return Err(ConsentRefusal::Denied),
			ConsentStatus::Invalidated => return Err(ConsentRefusal::OtherCall),
			ConsentStatus::Approved => {}
		}
		if self.operation_id != operation.id
			|| self.call != operation.call()
			|| self.task_id != task.id
		{
			return Err(ConsentRefusal::OtherCall);
		}
		let still_answers = decider.is_some_and(|access| {
			Some(access.identity_id()) == self.decided_by
				&& access.within(self.workspace_id).is_ok()
				&& access
					.require_requester_or_owner(task.requester_identity_id)
					.is_ok()
		});
		if still_answers {
			Ok(())
		} else {
			Err(ConsentRefusal::DeciderLeft)
		}
	}

	/// `operation` would now send something else, so the question is void, answered or not. A
	/// denial stays what it is.
	pub fn invalidate_if_changed(&mut self, operation: &ExternalOperation) -> bool {
		let is_void = matches!(
			self.status,
			ConsentStatus::Pending | ConsentStatus::Approved
		) && (self.operation_id != operation.id || self.call != operation.call());
		if is_void {
			self.status = ConsentStatus::Invalidated;
		}
		is_void
	}
}

/// The Owner's consent, given in advance, to what one Duty does each time (ADR 0287).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdvanceConsent {
	pub id: ConsentId,
	pub workspace_id: WorkspaceId,
	pub duty_id: DutyId,
	pub granted_by: IdentityId,
	pub connection_id: ConnectionId,
	pub destination: String,
	pub operation: String,
	pub target: String,
	pub expires_at: DateTime<Utc>,
	pub revoked_at: Option<DateTime<Utc>>,
}

/// What the Owner grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdvanceGrant {
	pub connection_id: ConnectionId,
	pub destination: String,
	pub operation: String,
	pub target: String,
	pub expires_at: DateTime<Utc>,
}

impl AdvanceConsent {
	pub fn grant(
		id: ConsentId,
		duty_id: DutyId,
		by: Access,
		scope: &ConnectionScope,
		grant: AdvanceGrant,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.require_owner(scope.workspace_id)?;
		if grant.expires_at <= now || grant.expires_at > now + MAX_ADVANCE_CONSENT {
			return Err(Error::Invalid(
				"an advance consent expires within a year from now".into(),
			));
		}
		if grant.destination.trim().is_empty()
			|| grant.operation.trim().is_empty()
			|| grant.target.trim().is_empty()
		{
			return Err(Error::Invalid("an advance consent names its target".into()));
		}
		let is_covered = scope.revoked_at.is_none()
			&& scope.connection_id == grant.connection_id
			&& scope.operations.contains(&grant.operation)
			&& scope.destinations.contains(&grant.destination);
		if !is_covered {
			return Err(ConsentRefusal::OutsideScope.into());
		}
		Ok(Self {
			id,
			workspace_id: scope.workspace_id,
			duty_id,
			granted_by: by.identity_id(),
			connection_id: grant.connection_id,
			destination: grant.destination,
			operation: grant.operation,
			target: grant.target,
			expires_at: grant.expires_at,
			revoked_at: None,
		})
	}

	/// Whether it covers a call of `duty` that leaves now. The arguments are free: they follow
	/// from the event. A former Owner's grant ended with their ownership.
	pub fn permits(
		&self,
		workspace: &Workspace,
		duty: DutyId,
		call: &ExactCall,
		now: DateTime<Utc>,
	) -> std::result::Result<(), ConsentRefusal> {
		if self.revoked_at.is_some()
			|| now >= self.expires_at
			|| self.granted_by != workspace.owner_identity_id
		{
			return Err(ConsentRefusal::AdvanceEnded);
		}
		let is_covered = self.workspace_id == workspace.id
			&& self.duty_id == duty
			&& self.connection_id == call.connection_id
			&& self.operation == call.operation
			&& self.target == call.target
			&& self.destination == call.destination;
		if is_covered {
			Ok(())
		} else {
			Err(ConsentRefusal::OtherCall)
		}
	}

	pub fn revoke(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.require_owner(self.workspace_id)?;
		self.revoked_at.get_or_insert(now);
		Ok(())
	}
}
