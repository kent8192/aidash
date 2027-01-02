//! The meter keeps a reference to a dispatch, never another permit to send.
//! Each check sees the rows of a fresh Workspace transaction.
use super::ScopeSettings;
use crate::{
	Error, Result,
	coordination::{TaskState, WorkspaceState},
};
use aidash_domain::{
	AgentEngine, ExactCall, ExternalOperation, ForbiddenReason, RunAuthority, TaskId,
	duties::EventOutcome,
	egress::AllowedHosts,
	external_operations::{CoveredBy, Dispatch, DispatchPermit, InitiatingEvent, OperationState},
	ids::OperationId,
};
use chrono::{DateTime, Utc};

fn revoked() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

impl WorkspaceState {
	/// Recheck an opaque tunnel on admission and while open. Access to a
	/// host through such a tunnel cannot authorize a Connection operation.
	pub fn check_egress(
		&self,
		scope: &ScopeSettings,
		task_id: TaskId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let state = self.task(task_id).map_err(|_| revoked())?;
		let auth = RunAuthority {
			workspace_id: scope.id.workspace_id,
			task_id,
			run_id: scope.id.run_id,
			generation: scope.execution_generation,
		};
		let grant = state
			.grants
			.iter()
			.find(|g| {
				g.run_id == auth.run_id
					&& g.execution_generation == auth.generation
					&& g.workspace_id == auth.workspace_id
					&& g.revoked_at.is_none()
			})
			.ok_or_else(revoked)?;
		let run = self.participant(auth, now).map_err(|_| revoked())?;
		scope.check_grant(grant, run, now)
	}

	/// The public hosts that the Run of `auth` can connect to, as its Workspace says now.
	/// External Agent model requests go through the Egress gateway rather than the public-host proxy.
	pub fn allowed_hosts(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<AllowedHosts> {
		self.participant(auth, now)?;
		Ok(self.workspace.network.clone())
	}

	/// Vendor hosts permitted only on the ACP harness credential (`aidash-harness-v1`),
	/// separated from Workspace `allowed_hosts` so sandbox commands cannot reach them (EG27).
	pub fn vendor_hosts(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<Vec<String>> {
		let run = self.participant(auth, now)?;
		if let Ok(definition) = self.definition(run)
			&& let AgentEngine::ExternalAcp { harness, .. } = definition.agent.engine
		{
			return Ok(harness
				.vendor_hosts()
				.iter()
				.map(|host| (*host).to_owned())
				.collect());
		}
		Ok(Vec::new())
	}

	/// Dependency-policy egress restrictions for this Workspace: package hosts forbidden by
	/// effective `allowed_sources` and whether `inspect_before_install` is enabled (`PO7`, `PO9`).
	pub fn egress_dependency_policy(&self) -> (std::collections::BTreeSet<String>, bool) {
		let denied = aidash_domain::dependency_policy::PACKAGE_HOSTS
			.iter()
			.filter(|host| self.registry.dependencies.package_host_denied(host))
			.map(|host| (*host).to_owned())
			.collect();
		let inspect = self
			.registry
			.dependencies
			.effective()
			.inspect_before_install;
		(denied, inspect)
	}
}

/// The non-secret identity of an ongoing response. This has no arguments
/// or credentials and cannot start another request.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Transfer {
	authority: RunAuthority,
	operation_id: OperationId,
	dispatch: Dispatch,
	call: ExactCall,
	service: String,
}

impl Transfer {
	/// Validate the committed dispatch before sending the permit's arguments.
	pub fn admit(
		state: &WorkspaceState,
		scope: &ScopeSettings,
		service: &str,
		permit: &DispatchPermit,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let transfer = Self {
			authority: *permit.authority(),
			operation_id: permit.operation_id(),
			dispatch: permit.dispatch(),
			call: permit.call().clone(),
			service: service.to_owned(),
		};
		transfer.check_active(state, scope, now)?;
		Ok(transfer)
	}

	/// Recheck from the meter even when the response is idle. Reject a
	/// stale stream independently of whether the request's cost has settled.
	pub fn check_active(
		&self,
		state: &WorkspaceState,
		scope: &ScopeSettings,
		now: DateTime<Utc>,
	) -> Result<()> {
		let auth = self.authority;
		if auth.run_id != scope.id.run_id
			|| auth.workspace_id != scope.id.workspace_id
			|| auth.generation != scope.execution_generation
			|| !scope.permits_service(&self.service)
		{
			return Err(revoked());
		}
		state.check_egress(scope, auth.task_id, now)?;
		let task = state.task(auth.task_id)?;
		let operation = task
			.operations
			.iter()
			.find(|op| {
				op.id == self.operation_id
					&& op.key.task_id == auth.task_id
					&& op.key.workspace_id == auth.workspace_id
					&& op.dispatcher_run_id == auth.run_id
					&& op.dispatcher_execution_generation == auth.generation
					&& op.state == OperationState::DispatchedOutcomeUnknown
					&& !op.is_stopped()
					&& op.last_dispatch() == Some(self.dispatch)
					&& op.call() == self.call
			})
			.ok_or_else(revoked)?;
		state
			.connection(self.call.connection_id)
			.map_err(|_| revoked())?
			.scope()
			.covers(&self.call)
			.map_err(|_| revoked())?;
		if let Some(hold) = operation.claim {
			let claim = task.claim(hold.claim_id).map_err(|_| revoked())?;
			if claim.workspace_id != auth.workspace_id || claim.resource.task_id != auth.task_id {
				return Err(revoked());
			}
			claim
				.authorizes(auth.run_id, hold.claim_generation, now)
				.map_err(|_| revoked())?;
		}
		self.check_consent(state, task, operation, now)
	}

	fn check_consent(
		&self,
		state: &WorkspaceState,
		task: &TaskState,
		operation: &ExternalOperation,
		now: DateTime<Utc>,
	) -> Result<()> {
		match operation.consent {
			None => Ok(()),
			Some(CoveredBy::Consent(id)) => {
				let consent = task
					.consents
					.iter()
					.find(|row| row.id == id)
					.ok_or_else(revoked)?;
				let decider = consent.decided_by.and_then(|by| state.access(by).ok());
				consent
					.permits(operation, &task.task, decider)
					.map_err(|_| revoked())
			}
			Some(CoveredBy::AdvanceConsent(id)) => {
				if operation.key.initiating_event_key != InitiatingEvent::of_task(&task.task).key()
				{
					return Err(revoked());
				}
				let event = state
					.duties
					.events
					.iter()
					.find(|event| {
						Some(event.id) == task.task.duty_event_id
							&& event.workspace_id == state.workspace.id
							&& event.outcome == EventOutcome::Started
					})
					.ok_or_else(revoked)?;
				let duty = state
					.duties
					.duties
					.get(&event.duty_id)
					.filter(|duty| duty.id == event.duty_id)
					.ok_or_else(revoked)?;
				let requester = state
					.access(task.task.requester_identity_id)
					.map_err(|_| revoked())?;
				duty.require_enabled(requester).map_err(|_| revoked())?;
				let consent = state
					.duties
					.advance_consents
					.iter()
					.find(|row| row.id == id)
					.ok_or_else(revoked)?;
				let granter = state.access(consent.granted_by).ok();
				consent
					.permits(granter, duty.id, &self.call, now)
					.map_err(|_| revoked())
			}
		}
	}
}

#[cfg(test)]
mod tests;
