//! Consent to one exact external action, and when it is needed (ADR 0289).
//!
//! An Administrator configures what a Connection may reach, and from which Workspaces. Inside that,
//! a known read passes, and anything that changes the outside, discloses private data for the first
//! time or might do either waits for the Requester, or an Owner or Administrator who is in the
//! Workspace. Outside it, nobody's consent helps.
use crate::external_operations::ExternalOperation;
use crate::ids::{
	ConnectionId, ConsentId, DutyId, IdentityId, OperationId, RunId, TaskId, TenantId, WorkspaceId,
};
use crate::registry::digest;
use crate::task::Task;
use crate::text::{refusals, text_enum};
use crate::workspace::{Access, Workspace};
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// The longest an advance consent lasts before somebody grants it again.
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
			"An Administrator revoked this Connection."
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
			"Whoever gave the consent may no longer answer for this Task."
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

/// Which Workspaces of its Tenant may use a Connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "workspace_ids")]
pub enum ConnectionWorkspaceScope {
	/// Each of them, with those made later.
	#[default]
	#[serde(rename = "all")]
	AllWorkspaces,
	#[serde(rename = "selected")]
	SelectedWorkspaces(BTreeSet<WorkspaceId>),
}

impl ConnectionWorkspaceScope {
	pub fn permits(&self, workspace: WorkspaceId) -> bool {
		match self {
			Self::AllWorkspaces => true,
			Self::SelectedWorkspaces(selected) => selected.contains(&workspace),
		}
	}
}

/// What an Administrator allows one Connection to be used for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionScope {
	pub connection_id: ConnectionId,
	pub tenant_id: TenantId,
	#[serde(default)]
	pub workspace_scope: ConnectionWorkspaceScope,
	/// Host names. The Egress gateway enforces the same list on every byte.
	pub destinations: BTreeSet<String>,
	pub operations: BTreeSet<String>,
	pub revoked_at: Option<DateTime<Utc>>,
}

/// A Connection as one Workspace may use it. Only [`ConnectionScope::for_workspace`] makes one, so
/// no call can leave through a Connection that its Workspace may not use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceConnection<'a> {
	workspace_id: WorkspaceId,
	scope: &'a ConnectionScope,
}

impl<'a> WorkspaceConnection<'a> {
	pub fn workspace_id(self) -> WorkspaceId {
		self.workspace_id
	}

	pub fn scope(self) -> &'a ConnectionScope {
		self.scope
	}
}

impl ConnectionScope {
	/// The Connection for `workspace`, if it is of the same Tenant and the Connection permits it.
	/// Read it again for each call: an Administrator can take the Workspace off the list.
	pub fn for_workspace(&self, workspace: &Workspace) -> Result<WorkspaceConnection<'_>> {
		if self.tenant_id != workspace.tenant_id || !self.workspace_scope.permits(workspace.id) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(WorkspaceConnection {
			workspace_id: workspace.id,
			scope: self,
		})
	}

	/// Whether its credential may go to `destination` for `operation` now.
	pub fn allows(
		&self,
		operation: &str,
		destination: &str,
	) -> std::result::Result<(), ConsentRefusal> {
		if self.revoked_at.is_some() {
			return Err(ConsentRefusal::ConnectionRevoked);
		}
		if !self.operations.contains(operation) || !self.destinations.contains(destination) {
			return Err(ConsentRefusal::OutsideScope);
		}
		Ok(())
	}

	/// Checked again when the call leaves, not only when it is asked for.
	pub fn covers(&self, call: &ExactCall) -> std::result::Result<(), ConsentRefusal> {
		self.allows(&call.operation, &call.destination)?;
		if self.connection_id != call.connection_id {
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
	/// Ask the Requester or an Administrator about this exact call.
	Ask,
}

/// Whether a call may leave, needs a person first, or is refused whatever anyone says.
pub fn decide(
	connection: WorkspaceConnection<'_>,
	call: &ExactCall,
	effect: CallEffect,
) -> std::result::Result<Decision, ConsentRefusal> {
	connection.scope().covers(call)?;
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
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mcp_client: Option<crate::identity::mcp_clients::McpClientProvenance>,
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
			mcp_client: None,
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
		by.require_requester_or_administrator(task.requester_identity_id)?;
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
					.require_requester_or_administrator(task.requester_identity_id)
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

/// An Administrator's consent, given in advance, to what one Duty does each time (ADR 0290).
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

/// What an Administrator grants.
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
		connection: WorkspaceConnection<'_>,
		grant: AdvanceGrant,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.require_administrator(connection.workspace_id())?;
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
		let scope = connection.scope();
		let is_covered = scope.revoked_at.is_none()
			&& scope.connection_id == grant.connection_id
			&& scope.operations.contains(&grant.operation)
			&& scope.destinations.contains(&grant.destination);
		if !is_covered {
			return Err(ConsentRefusal::OutsideScope.into());
		}
		Ok(Self {
			id,
			workspace_id: connection.workspace_id(),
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
	/// from the event. `granter` is the current access of whoever granted it: the grant ends when
	/// they lose the role or the Workspace.
	pub fn permits(
		&self,
		granter: Option<Access>,
		duty: DutyId,
		call: &ExactCall,
		now: DateTime<Utc>,
	) -> std::result::Result<(), ConsentRefusal> {
		let still_stands = granter.is_some_and(|access| {
			access.identity_id() == self.granted_by
				&& access.require_administrator(self.workspace_id).is_ok()
		});
		if self.revoked_at.is_some() || now >= self.expires_at || !still_stands {
			return Err(ConsentRefusal::AdvanceEnded);
		}
		let is_covered = self.duty_id == duty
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
		by.require_administrator(self.workspace_id)?;
		self.revoked_at.get_or_insert(now);
		Ok(())
	}
}
