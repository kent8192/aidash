//! A Live preview belongs to an exact Run generation. Only the Runner can
//! supply its socket. Keep it in the Run context, never the dashboard status.
use super::*;
use crate::registry::Runner;
use aidash_domain::preview::live::{Lifecycle, LivePreview, StopReason, admit_start};
use aidash_runner_protocol::{EgressCredential, PreviewStartRequest};
use api::live::{Start, Status};
use secrecy::ExposeSecret;
use std::net::SocketAddr;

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
}

fn current(
	state: &WorkspaceState,
	run: RunId,
	now: DateTime<Utc>,
) -> app::Result<Option<(RunAuthority, LivePreview)>> {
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
	Ok(Some((auth, preview)))
}

pub(super) fn by_id(
	state: &WorkspaceState,
	id: Uuid,
	now: DateTime<Utc>,
) -> app::Result<Option<(RunAuthority, LivePreview)>> {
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

pub(super) fn save(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	preview: &LivePreview,
) -> app::Result<()> {
	let value = serde_json::to_value(Saved {
		auth,
		status: Status::of(preview),
		address: preview.pod_host.clone(),
		confirmed: preview.termination_confirmed,
	})?;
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

pub(super) fn lease(
	auth: RunAuthority,
	expires_at: DateTime<Utc>,
) -> aidash_integrations::runner::PodLease {
	aidash_integrations::runner::PodLease {
		scope: app::ports::tools::SessionScope::Run(auth),
		pod_id: auth.run_id.get(),
		pod_generation: std::num::NonZeroU64::MIN,
		capacity: Default::default(),
		expires_at,
	}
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
		.transact(outside, preview.workspace_id, |state, now| {
			Ok(current(state, preview.run_id, now)?
				.filter(|(_, p)| p.id == preview.id)
				.map(|(auth, _)| auth))
		})
		.await?;
	let Some(owner) = owner else { return Ok(()) };
	runner()
		.await?
		.http
		.pod(&lease(owner, Utc::now() + chrono::Duration::seconds(30)))
		.preview_stop(outside, &preview.id.to_string())
		.await?;
	store
		.transact(outside, preview.workspace_id, |state, now| {
			if let Some((auth, mut p)) = current(state, preview.run_id, now)?
				&& p.id == preview.id
			{
				p.confirm_termination();
				save(state, auth, &p)?;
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
		.transact(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			let (_, p) = current(state, auth.run_id, now)?
				.filter(|(a, _)| *a == auth)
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
	let credential = crate::egress::issue(store, auth)?;
	// Revoke the previous origin before terminating its process. A failed stop
	// leaves the pinned operation available to retry, never a second server.
	let prior = store
		.transact(outside, auth.workspace_id, |state, now| {
			state.participant(auth, now)?;
			if let Some((owner, mut old)) = current(state, auth.run_id, now)? {
				if old.id != operation {
					old.stopping(StopReason::Replaced);
					save(state, owner, &old)?;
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
			if current(state, auth.run_id, now)?.map(|(_, p)| p.id) != prior.as_ref().map(|p| p.id)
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
			save(state, auth, &p)
		})
		.await?;
	let request = PreviewStartRequest {
		operation_id: operation.to_string(),
		scratch_space_id: auth.run_id.to_string(),
		run_id: auth.run_id.to_string(),
		code: request.command,
		cwd: None,
		port: request.port,
		proxy_credential: Some(EgressCredential(credential.expose_secret().to_owned())),
	};
	let target = upload::dispatch(store, outside, auth, operation, &runner, &request).await;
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
			let (_, mut p) = current(state, auth.run_id, now)?
				.filter(|(a, p)| *a == auth && p.id == operation)
				.ok_or_else(denied)?;
			if let Some(addr) = address {
				p.serving(addr.ip().to_string(), now)
			} else {
				p.stopping(StopReason::StartFailed)
			}
			save(state, auth, &p)?;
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
			runner
				.http
				.pod(&lease(auth, Utc::now() + chrono::Duration::seconds(30)))
				.preview_stop(outside, &request.operation_id)
				.await?;
			Err(error)
		}
	}
}

pub(super) async fn management(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	run: RunId,
	stop: bool,
) -> Result<Reply> {
	for (ws, _) in store.identity_workspaces(outside, person).await? {
		let result = store
			.transact(outside, ws.id, |state, now| {
				let access = state.access(person)?;
				let Some(task) = state.tasks.values().find(|t| t.runs.contains_key(&run)) else {
					return Ok(None);
				};
				let may_stop = access.is_owner() || task.task.requester_identity_id == person;
				if stop && !may_stop {
					return Err(denied().into());
				}
				let preview = if let Some((auth, mut preview)) = current(state, run, now)? {
					if stop {
						preview.stopping(StopReason::Stopped);
					}
					save(state, auth, &preview)?;
					Some(preview)
				} else {
					None
				};
				Ok(Some((may_stop, preview)))
			})
			.await?;
		if let Some((may_stop, preview)) = result {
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
