//! A Live preview belongs to an exact Run generation. Only the Runner can
//! supply its socket. Keep it in the Run context, never the dashboard status.
use super::*;
use crate::registry::Runner;
use aidash_domain::preview::live::{Lifecycle, LivePreview, StopReason, admit_start};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::{ExecutionPodErrorCode, PreviewStartRequest};
use api::live::{Start, Status};
use std::{net::SocketAddr, num::NonZeroU64};

pub(super) fn pod_port() -> Result<u16> {
	let declared = port("AIDASH_PREVIEW_POD_PORT", 3000)?;
	if declared < 1024 || declared == port("AIDASH_PREVIEW_HANDOVER_PORT", 6080)? {
		return Err(Error::Invalid("Invalid Live preview port".into()));
	}
	Ok(declared)
}

#[derive(Serialize, Deserialize)]
struct Saved {
	auth: RunAuthority,
	status: Status,
	address: Option<String>,
	confirmed: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pod_generation: Option<NonZeroU64>,
}

fn current(
	state: &WorkspaceState,
	run: RunId,
	now: DateTime<Utc>,
) -> app::Result<Option<(RunAuthority, LivePreview, Option<NonZeroU64>)>> {
	let Some(task) = state
		.tasks
		.values()
		.find(|task| task.runs.contains_key(&run))
	else {
		return Ok(None);
	};
	let Some(row) = task.contexts.get(&run).and_then(|c| c.get("live_preview")) else {
		return Ok(None);
	};
	let Saved {
		auth,
		status: s,
		address,
		confirmed,
		pod_generation,
	} = serde_json::from_value(row.clone())?;
	if auth.workspace_id != state.workspace.id || auth.task_id != task.task.id || auth.run_id != run
	{
		return Err(denied().into());
	}
	let mut preview = LivePreview {
		id: s.id,
		workspace_id: auth.workspace_id,
		run_id: run,
		port: s.port,
		lifecycle: Lifecycle::restore(s.state, s.stop_reason)?,
		limits: s.limits,
		started_at: s.started_at,
		last_request_at: s.last_request_at,
		expires_at: s.expires_at,
		pod_host: address,
		termination_confirmed: confirmed,
	};
	if state.participant(auth, now).is_err() {
		preview.stopping(StopReason::RunAuthorityRevoked);
	} else {
		preview.tick(now);
	}
	Ok(Some((auth, preview, pod_generation)))
}

pub(super) fn by_id(
	state: &WorkspaceState,
	id: Uuid,
	now: DateTime<Utc>,
) -> app::Result<Option<(RunAuthority, LivePreview, Option<NonZeroU64>)>> {
	let Some(run) = state
		.tasks
		.values()
		.flat_map(|t| &t.contexts)
		.find_map(|(r, c)| {
			c.get("live_preview")?
				.get("status")?
				.get("id")?
				.as_str()?
				.parse::<Uuid>()
				.ok()
				.filter(|v| *v == id)
				.map(|_| *r)
		})
	else {
		return Ok(None);
	};
	current(state, run, now)
}

fn saved(
	auth: RunAuthority,
	preview: &LivePreview,
	pod_generation: Option<NonZeroU64>,
) -> app::Result<Value> {
	Ok(serde_json::to_value(Saved {
		auth,
		status: Status::of(preview),
		address: preview.pod_host.clone(),
		confirmed: preview.termination_confirmed,
		pod_generation,
	})?)
}

pub(super) fn save(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	preview: &LivePreview,
	pod_generation: Option<NonZeroU64>,
) -> app::Result<()> {
	let value = saved(auth, preview, pod_generation)?;
	state
		.task_mut(auth.task_id)?
		.contexts
		.entry(auth.run_id)
		.or_insert_with(|| json!({}))
		.as_object_mut()
		.ok_or_else(|| app::Error::Invalid("invalid Run context".into()))?
		.insert("live_preview".into(), value);
	Ok(())
}

fn dashboard(preview: &LivePreview) -> Value {
	let mut value = json!(Status::of(preview));
	value["idle_seconds"] = json!(preview.limits.idle_seconds);
	value["absolute_seconds"] = json!(preview.limits.absolute_seconds);
	value
}

async fn runner() -> app::Result<Runner> {
	Runner::configured()
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))
}

pub(super) fn lease_for(
	auth: RunAuthority,
	pod_generation: std::num::NonZeroU64,
	expires_at: DateTime<Utc>,
) -> aidash_integrations::runner::PodLease {
	crate::registry::pod_lease_for(
		app::ports::tools::SessionScope::Run(auth),
		pod_generation,
		expires_at,
	)
}

// M2-2: Only confirm termination on refusals that prove the preview is absent
// or its Pod incarnation is permanently discarded. Never treat PodSuspended
// (which can occur while suspend_pending is still true) or StaleGeneration
// (which can occur on a merely expired lease) as termination proof.
fn preview_stop_confirmed_by_refusal(error: &app::Error) -> bool {
	RunnerRefusal::of(error).is_some_and(|r| {
		matches!(
			r.code,
			ExecutionPodErrorCode::PodDiscarded
				| ExecutionPodErrorCode::PodInterrupted
				| ExecutionPodErrorCode::OperationNotFound
				| ExecutionPodErrorCode::CommandNotFound
		)
	})
}

/// Persist the ensured `pod_generation` on the `Starting` preview BEFORE dispatching
/// `previews/start` so a crash mid-dispatch still knows which Pod generation to stop (M2-3).
pub(super) async fn record_pod_generation(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: Uuid,
	pod_generation: NonZeroU64,
) -> app::Result<()> {
	store
		.transact(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			let (owner, preview, _) = current(state, auth.run_id, now)?
				.filter(|(a, p, _)| {
					*a == auth
						&& p.id == operation
						&& p.state() == aidash_domain::preview::live::State::Starting
				})
				.ok_or_else(denied)?;
			save(state, owner, &preview, Some(pod_generation))
		})
		.await
}

pub(super) async fn terminate(
	store: &Store,
	outside: &mut OutsideTx,
	preview: &LivePreview,
) -> app::Result<()> {
	if !preview.needs_termination() {
		return Ok(());
	}
	let owner = store
		.read_workspace(outside, preview.workspace_id, |state, now| {
			Ok(current(state, preview.run_id, now)?
				.filter(|(_, p, _)| p.id == preview.id)
				.map(|(auth, _, stored_gen)| (auth, stored_gen)))
		})
		.await?;
	let Some((owner, stored_gen)) = owner else {
		return Ok(());
	};
	let pod_generation = match stored_gen {
		Some(pod_gen) => pod_gen,
		None => store
			.get_execution_pod(outside, preview.workspace_id, preview.run_id)
			.await?
			.map_or(NonZeroU64::MIN, |pod| pod.pod_generation),
	};
	let pod_lease = crate::registry::pod_lease_for(
		app::ports::tools::SessionScope::Run(owner),
		pod_generation,
		Utc::now() + chrono::Duration::seconds(30),
	);
	match runner()
		.await?
		.http
		.pod(&pod_lease)
		.preview_stop(outside, &preview.id.to_string())
		.await
	{
		Ok(()) => {}
		Err(error) if preview_stop_confirmed_by_refusal(&error) => {}
		Err(error) => return Err(error),
	}
	store
		.transact(outside, preview.workspace_id, |state, now| {
			if let Some((auth, mut p, pod_gen)) = current(state, preview.run_id, now)?
				&& p.id == preview.id
			{
				p.confirm_termination();
				save(state, auth, &p, pod_gen)?;
			}
			Ok(())
		})
		.await
}

pub(crate) async fn status(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> app::Result<Value> {
	store
		.read_workspace(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			let (_, p, _) = current(state, auth.run_id, now)?
				.filter(|(a, _, _)| *a == auth)
				.ok_or_else(denied)?;
			Ok(dashboard(&p))
		})
		.await
}

pub(crate) async fn start(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: Uuid,
	args: Value,
) -> app::Result<Value> {
	let request: Start = serde_json::from_value(args)?;
	admit_start(&request.command, request.port)?;
	let limits = upload::limits(request.port).await?;
	let runner = runner().await?;
	let proxy_credential = crate::egress::pod_credential(store, outside, auth).await?;
	// Revoke the previous origin before terminating its process. A failed stop
	// leaves the pinned operation available to retry, never a second server.
	let prior = store
		.transact(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			if let Some((owner, mut old, old_gen)) = current(state, auth.run_id, now)? {
				if old.id != operation {
					old.stopping(StopReason::Replaced);
					save(state, owner, &old, old_gen)?;
				}
				return Ok(Some(old));
			}
			Ok(None)
		})
		.await?;
	if let Some(old) = &prior {
		if old.id == operation {
			return Ok(dashboard(old));
		}
		terminate(store, outside, old).await?;
	}
	store
		.transact(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			if current(state, auth.run_id, now)?.map(|(_, p, _)| p.id)
				!= prior.as_ref().map(|p| p.id)
			{
				return Err(app::Error::Conflict("Live preview replaced".into()));
			}
			let p = LivePreview::starting(
				operation,
				auth.workspace_id,
				auth.run_id,
				request.port,
				limits,
				now,
			)?;
			save(state, auth, &p, None)
		})
		.await?;
	let request = PreviewStartRequest {
		operation_id: operation.to_string(),
		scratch_space_id: auth.run_id.to_string(),
		run_id: auth.run_id.to_string(),
		code: request.command,
		cwd: None,
		port: request.port,
		proxy_credential,
	};
	let (dispatched_gen, target) =
		upload::dispatch(store, outside, auth, operation, &runner, &request).await;
	let address = target
		.as_ref()
		.ok()
		.filter(|t| t.operation_id == request.operation_id)
		.and_then(|t| t.address.parse::<SocketAddr>().ok())
		.filter(|s| {
			s.port() == request.port
				&& !s.ip().is_unspecified()
				&& !s.ip().is_multicast()
				&& !s.ip().is_loopback()
		});
	let result = store
		.transact(outside, auth.workspace_id, |state, now| {
			let (_, mut p, existing_gen) = current(state, auth.run_id, now)?
				.filter(|(a, p, _)| *a == auth && p.id == operation)
				.ok_or_else(denied)?;
			if let Some(addr) = address {
				p.serving(addr.ip().to_string(), now)
			} else {
				p.stopping(StopReason::StartFailed)
			}
			save(state, auth, &p, dispatched_gen.or(existing_gen))?;
			Ok(p)
		})
		.await;
	match result {
		Ok(p) if p.running() => Ok(dashboard(&p)),
		Ok(p) => {
			terminate(store, outside, &p).await?;
			target?;
			Ok(dashboard(&p))
		}
		Err(error) => {
			let pod_generation = match dispatched_gen {
				Some(pod_gen) => pod_gen,
				None => store
					.get_execution_pod(outside, auth.workspace_id, auth.run_id)
					.await?
					.map_or(NonZeroU64::MIN, |pod| pod.pod_generation),
			};
			match runner
				.http
				.pod(&lease_for(
					auth,
					pod_generation,
					Utc::now() + chrono::Duration::seconds(30),
				))
				.preview_stop(outside, &request.operation_id)
				.await
			{
				Ok(()) => {}
				Err(stop_err) if preview_stop_confirmed_by_refusal(&stop_err) => {}
				Err(stop_err) => return Err(stop_err),
			}
			Err(error)
		}
	}
}

/// The Live preview of a Run as a person finds or leaves it.
struct Managed {
	may_stop: bool,
	preview: Option<(RunAuthority, LivePreview, Option<NonZeroU64>)>,
	/// Whether the Run context says something else, as it does once the time of a preview is over.
	is_changed: bool,
}

/// `None` in a Workspace that does not have `run`.
fn manage(
	state: &WorkspaceState,
	person: IdentityId,
	run: RunId,
	stop: bool,
	now: DateTime<Utc>,
) -> app::Result<Option<Managed>> {
	let access = state.access(person)?;
	let Some(task) = state.tasks.values().find(|t| t.runs.contains_key(&run)) else {
		return Ok(None);
	};
	let may_stop = access
		.require_requester_or_administrator(task.task.requester_identity_id)
		.is_ok();
	if stop && !may_stop {
		return Err(denied().into());
	}
	let mut preview = current(state, run, now)?;
	let mut is_changed = false;
	if let Some((auth, preview, pod_gen)) = &mut preview {
		if stop {
			preview.stopping(StopReason::Stopped);
		}
		let kept = task.contexts.get(&run).and_then(|c| c.get("live_preview"));
		is_changed = kept != Some(&saved(*auth, preview, *pod_gen)?);
	}
	Ok(Some(Managed {
		may_stop,
		preview,
		is_changed,
	}))
}

pub(super) async fn management(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	run: RunId,
	stop: bool,
) -> Result<Reply> {
	for ws in store.open_workspaces(outside, person).await? {
		let mut found = store
			.read_workspace(outside, ws, |state, now| {
				manage(state, person, run, stop, now)
			})
			.await?;
		// Only the Workspace of the Run is locked, and only for a change.
		if found.as_ref().is_some_and(|found| found.is_changed) {
			found = store
				.transact(outside, ws, |state, now| {
					let found = manage(state, person, run, stop, now)?;
					if let Some((auth, preview, pod_gen)) =
						found.as_ref().and_then(|f| f.preview.as_ref())
					{
						save(state, *auth, preview, *pod_gen)?;
					}
					Ok(found)
				})
				.await?;
		}
		if let Some(Managed {
			may_stop, preview, ..
		}) = found
		{
			let preview = preview.map(|(_, preview, _)| preview);
			if let Some(p) = &preview {
				terminate(store, outside, p).await?;
			}
			if stop {
				return Ok(Reply::empty(http::StatusCode::NO_CONTENT));
			}
			return Reply::json(
				json!({"live_preview":preview.as_ref().map(dashboard),"may_stop":may_stop}),
			);
		}
	}
	Err(Error::NotFound("Run".into()))
}

pub(super) fn upstream(
	row: crate::models::TaskRuns,
	ws: WorkspaceId,
	id: Uuid,
) -> Result<Option<String>> {
	let Some(saved) = row
		.context_state
		.get("harness")
		.and_then(|v| v.get("live_preview"))
	else {
		return Ok(None);
	};
	let Saved {
		auth,
		status,
		address,
		..
	} = serde_json::from_value(saved.clone())?;
	if status.id != id {
		return Ok(None);
	}
	let now = Utc::now();
	if auth.workspace_id != ws
		|| auth.run_id.get() != row.id
		|| auth.task_id.get() != row.task_id
		|| auth.generation
			!= aidash_domain::ExecutionGeneration::try_from(row.execution_generation)
				.map_err(|_| denied())?
		|| row.lease_expires_at.is_none_or(|t| t <= now)
		|| status.state != aidash_domain::preview::live::State::Running
		|| status.port != pod_port()?
		|| status.expires_at <= now
		|| status.last_request_at + status.limits.idle() <= now
	{
		return Err(denied());
	}
	let ip = address.and_then(|s| s.parse().ok()).ok_or_else(denied)?;
	Ok(Some(SocketAddr::new(ip, status.port).to_string()))
}

#[cfg(test)]
mod refusal_tests {
	use super::*;

	fn refusal(code: ExecutionPodErrorCode) -> app::Error {
		app::Error::Port(Box::new(RunnerRefusal {
			route: "/v3/tasks/t/previews/stop".into(),
			status: 409,
			code,
			message: "test".into(),
			detail: None,
			trace_id: None,
		}))
	}

	#[test]
	fn suspended_and_stale_generation_do_not_confirm_preview_termination() {
		assert!(!preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::PodSuspended
		)));
		assert!(!preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::StaleGeneration
		)));
		assert!(!preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::PodUnavailable
		)));
		assert!(preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::PodDiscarded
		)));
		assert!(preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::OperationNotFound
		)));
		assert!(preview_stop_confirmed_by_refusal(&refusal(
			ExecutionPodErrorCode::CommandNotFound
		)));
	}
}
