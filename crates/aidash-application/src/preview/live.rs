//! Live previews serve directly from their Run's Execution Pod.
use crate::{Error, Result};
use aidash_domain::preview::live::{
	Limits, LivePreview, State, StopReason, admit_start, startup_tail,
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, RunId, WorkspaceId, capabilities::faults::PodFault,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The Sandboxed tools' request: a command whose Web server declares a port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Start {
	pub command: String,
	pub port: u16,
}

/// What the dashboard and the model read about a Run's Live preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
	pub id: Uuid,
	pub state: State,
	pub stop_reason: Option<StopReason>,
	pub port: u16,
	pub limits: Limits,
	pub started_at: DateTime<Utc>,
	pub last_request_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
}

impl Status {
	pub fn of(preview: &LivePreview) -> Self {
		Self {
			id: preview.id,
			state: preview.state(),
			stop_reason: preview.stop_reason(),
			port: preview.port,
			limits: preview.limits.clone(),
			started_at: preview.started_at,
			last_request_at: preview.last_request_at,
			expires_at: preview.expires_at,
		}
	}
}

/// What a start returns: the state and, on failure, the bounded Pod log tail.
/// It never carries an address for viewing. Viewing takes a ticket (ADR 0068).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
	pub status: Status,
	pub startup_log: String,
}

/// The authority and persistence a preview needs.
#[async_trait]
pub trait Scope: Send {
	fn workspace_id(&self) -> WorkspaceId;
	fn domain(&self) -> Option<&str>;
	/// The Deployment's ceilings from configuration.
	fn ceilings(&self) -> Limits;
	/// The Workspace's lowered values, when it set any.
	async fn workspace_limits(&mut self, workspace_id: WorkspaceId) -> Result<Option<Limits>>;
	async fn run(&mut self) -> Result<RunAuthority>;
	/// The Run's latest Live preview, whatever its state.
	async fn current(&mut self, run: RunId) -> Result<Option<LivePreview>>;
	async fn by_id(&mut self, id: Uuid) -> Result<Option<LivePreview>>;
	/// Verify and pin the lease in the transaction that records this start.
	async fn insert(&mut self, preview: &LivePreview, authority: &RunAuthority) -> Result<()>;
	/// Check the pinned RunAuthority against the current Run and its Workspace
	/// inside the transaction reading this preview. A new lease is a new Pod.
	async fn authorized(&mut self, id: Uuid) -> Result<bool>;
	async fn save(&mut self, preview: &LivePreview) -> Result<()>;
	/// Every preview that is still running or awaiting termination.
	async fn unsettled(&mut self) -> Result<Vec<LivePreview>>;
}

/// The Workspace may lower the Deployment's ceilings.
pub async fn effective(scope: &mut dyn Scope, workspace_id: WorkspaceId) -> Result<Limits> {
	if scope.workspace_id() != workspace_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let ceilings = scope.ceilings();
	match scope.workspace_limits(workspace_id).await? {
		Some(workspace) => Ok(workspace.lower_than(&ceilings)?),
		None => Ok(ceilings),
	}
}

/// Record a preview before dispatching its process to the Execution Pod.
pub async fn start(scope: &mut dyn Scope, request: &Start) -> Result<LivePreview> {
	if scope.domain().is_none() {
		return Err(PodFault::PreviewUnavailable.into());
	}
	let run = scope.run().await?;
	let limits = effective(scope, run.workspace_id).await?;
	let id = Uuid::new_v4();
	let now = Utc::now();
	admit_start(&request.command, request.port)?;
	let preview =
		LivePreview::starting(id, run.workspace_id, run.run_id, request.port, limits, now)?;
	if let Some(mut prior) = scope.current(run.run_id).await? {
		if prior.workspace_id != run.workspace_id || prior.run_id != run.run_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if !prior.state().is_stopped() {
			prior.stopping(StopReason::Replaced);
			scope.save(&prior).await?;
		}
	}
	scope.insert(&preview, &run).await?;
	Ok(preview)
}

/// A late Runner reply cannot revive a preview stopped or replaced while
/// the process was starting.
async fn current_dispatch(scope: &mut dyn Scope, preview: &LivePreview) -> Result<LivePreview> {
	let current = scope
		.by_id(preview.id)
		.await?
		.ok_or_else(|| Error::NotFound("live preview unavailable".into()))?;
	if current.workspace_id != scope.workspace_id()
		|| current.workspace_id != preview.workspace_id
		|| current.run_id != preview.run_id
		|| current.id != preview.id
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(current)
}

/// The Runner reported the declared port accepting: the preview now serves.
pub async fn serving(
	scope: &mut dyn Scope,
	mut preview: LivePreview,
	pod_host: impl Into<String>,
	startup_log: &str,
	now: DateTime<Utc>,
) -> Result<Started> {
	preview = current_dispatch(scope, &preview).await?;
	apply_limits(scope, &mut preview, now).await?;
	preview.serving(pod_host, now);
	scope.save(&preview).await?;
	Ok(Started {
		status: Status::of(&preview),
		startup_log: startup_tail(startup_log),
	})
}

/// Record why the start never served.
pub async fn failed(
	scope: &mut dyn Scope,
	mut preview: LivePreview,
	reason: StopReason,
	startup_log: &str,
) -> Result<Started> {
	preview = current_dispatch(scope, &preview).await?;
	preview.stopped(reason);
	scope.save(&preview).await?;
	Ok(Started {
		status: Status::of(&preview),
		startup_log: startup_tail(startup_log),
	})
}

/// The Run's Live preview in its current state.
pub async fn status(scope: &mut dyn Scope, run: RunId) -> Result<Option<Status>> {
	let Some(preview) = scope.current(run).await? else {
		return Ok(None);
	};
	if preview.workspace_id != scope.workspace_id() || preview.run_id != run {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(Some(Status::of(&preview)))
}

/// Begin a stop and preserve the first stop reason on retries.
pub async fn stop(scope: &mut dyn Scope, id: Uuid, reason: StopReason) -> Result<LivePreview> {
	let mut preview = scope
		.by_id(id)
		.await?
		.ok_or_else(|| Error::NotFound("live preview unavailable".into()))?;
	if preview.workspace_id != scope.workspace_id() || preview.id != id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if preview.state().is_stopped() {
		return Ok(preview);
	}
	preview.stopping(reason);
	scope.save(&preview).await?;
	Ok(preview)
}

/// Confirm that the Runner stopped a preview process.
pub async fn settled(scope: &mut dyn Scope, id: Uuid) -> Result<Option<LivePreview>> {
	let Some(mut preview) = scope.by_id(id).await? else {
		return Ok(None);
	};
	if preview.workspace_id != scope.workspace_id() || preview.id != id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if !preview.state().is_stopped() {
		return Ok(Some(preview));
	}
	if !preview.termination_confirmed {
		preview.confirm_termination();
		scope.save(&preview).await?;
	}
	Ok(Some(preview))
}

/// Previews whose Pod process must still be stopped.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Sweep {
	pub terminate: Vec<LivePreview>,
}

async fn apply_limits(
	scope: &mut dyn Scope,
	preview: &mut LivePreview,
	now: DateTime<Utc>,
) -> Result<bool> {
	if preview.state().is_stopped() {
		return Ok(false);
	}
	if !scope.authorized(preview.id).await? {
		preview.stopping(StopReason::RunAuthorityRevoked);
		return Ok(true);
	}
	Ok(preview.tick(now))
}

/// Poll an active socket or admit a request after checking its viewer.
/// An idle poll cannot extend the lifetime of the server in the Pod.
pub async fn admit_request(
	scope: &mut dyn Scope,
	id: Uuid,
	activity: bool,
	now: DateTime<Utc>,
) -> Result<Option<LivePreview>> {
	let Some(mut preview) = scope.by_id(id).await? else {
		return Ok(None);
	};
	if preview.id != id || preview.workspace_id != scope.workspace_id() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if apply_limits(scope, &mut preview, now).await? {
		scope.save(&preview).await?;
		return Ok(None);
	}
	if !preview.admits(now) {
		return Ok(None);
	}
	if activity {
		preview.touched(now);
		scope.save(&preview).await?;
	}
	Ok(Some(preview))
}

/// Apply idle and absolute limits before asking the Runner to stop each process.
pub async fn sweep(scope: &mut dyn Scope, now: DateTime<Utc>) -> Result<Sweep> {
	let mut sweep = Sweep::default();
	for mut preview in scope.unsettled().await? {
		if preview.workspace_id != scope.workspace_id() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if preview.state().is_stopped() {
			if preview.needs_termination() {
				sweep.terminate.push(preview);
			}
			continue;
		}
		if apply_limits(scope, &mut preview, now).await? {
			scope.save(&preview).await?;
			sweep.terminate.push(preview);
			continue;
		}
	}
	Ok(sweep)
}

#[cfg(test)]
mod tests;
