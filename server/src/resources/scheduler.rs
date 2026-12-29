//! A due trigger can wake a Worker with no Task Runs. Commit intake first,
//! then let the application match waits or run a model-free filter.
use super::*;
use crate::models::{ScriptTools, WorkspaceConnections};
use aidash_application::{self as app, duties::DutyWorker};
use aidash_domain::{
	Duty, ExactCall,
	consent::CallEffect,
	duties::{Definition, DutyStatus, EventOutcome, Trigger},
	ids::DutyId,
	tool::script::DeclaredEffect,
};
use serde_json::json;

pub(super) async fn check_scripts(
	tx: &mut Tx,
	ws: WorkspaceId,
	definition: &Definition,
) -> Result<()> {
	let filter = definition.filter_script_tool_id;
	let poll = definition.poll_script_tool_id;
	if filter.is_none() && poll.is_none() {
		return Ok(());
	}
	let scripts = ScriptTools::rows(tx, ws.get()).await?;
	for id in [filter, poll].into_iter().flatten() {
		let script = scripts
			.iter()
			.find(|s| s.id == id && s.enabled)
			.ok_or_else(|| Error::Unprocessable("Unknown Duty Script".into()))?;
		if script.replay != "read_only" {
			return Err(Error::Invalid(
				"A Duty filter or poll must be a read-only Script".into(),
			));
		}
		for effect in &script.effects {
			match effect.parse::<DeclaredEffect>()? {
				DeclaredEffect::RecordsRead | DeclaredEffect::Aidash(_) => {}
				DeclaredEffect::ExternalService(name) if poll == Some(id) && filter != Some(id) => {
					let permitted = WorkspaceConnections::rows(tx, ws.get())
						.await?
						.into_iter()
						.any(|c| {
							Some(c.id) == definition.connection_id.map(Into::into)
								&& c.name == name && c.state == "active"
								&& c.revoked_at.is_none()
						});
					if !permitted {
						return Err(Error::Invalid(
							"The poll must use its reviewed Connection".into(),
						));
					}
				}
				_ => return Err(Error::Invalid("Unexpected Duty Script effect".into())),
			}
		}
	}
	Ok(())
}

pub(super) fn poll_read(state: &WorkspaceState, duty: &Duty) -> app::Result<ExactCall> {
	let def = &duty.definition;
	let scope = state
		.connections
		.iter()
		.find(|s| Some(s.connection_id) == def.connection_id && s.revoked_at.is_none())
		.ok_or_else(|| app::Error::NotFound("Active poll Connection".into()))?;
	let invalid =
		|| app::Error::Invalid("A Watcher needs an allowed read destination and operation".into());
	let target = def.poll_script_tool_id.ok_or_else(invalid)?;
	let host = match def.input.get("destination") {
		Some(v) => v.as_str().filter(|host| scope.destinations.contains(*host)),
		None if scope.destinations.len() == 1 => scope.destinations.first().map(String::as_str),
		None => None,
	}
	.ok_or_else(invalid)?;
	let operation = ["read", "GET", "get"]
		.into_iter()
		.find(|op| scope.operations.contains(*op))
		.ok_or_else(invalid)?;
	Ok(ExactCall::new(
		scope.connection_id,
		host,
		operation,
		target.to_string(),
		&json!({"cursor":state.duties.cursors.get(&duty.id)}),
	)?)
}

async fn tick(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: DutyId,
) -> app::Result<()> {
	let (poll, agents) = store
		.transact(outside, ws, |state, now| {
			let duty = state
				.duties
				.duties
				.get(&id)
				.ok_or_else(|| app::Error::NotFound("Duty".into()))?;
			let mut poll = None;
			let agents = crate::tasks::default_agents(state, duty.definition.initial_participants);
			if duty.next_due_at.is_some_and(|t| t <= now) {
				match duty.definition.trigger {
					Trigger::Schedule(_) => {
						state.tick_duty(id, now)?;
					}
					Trigger::Poll(_) => poll = Some(poll_read(state, duty)?),
					_ => {}
				}
			}
			Ok((poll, agents))
		})
		.await?;
	let worker = DutyWorker {
		repository: store,
		scripts: store,
		runner: store,
	};
	if let Some(read) = poll {
		// The host checked the pinned Script, read operation and declared
		// effects on enable. prepare_poll rechecks the Connection at dispatch.
		worker
			.poll(outside, ws, id, read, CallEffect::KnownRead)
			.await?;
	}
	worker.deliver(outside, ws, id, &agents).await?;
	Ok(())
}

pub(crate) async fn advance(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
) -> app::Result<()> {
	let (due, cleanup) = store
		.transact(outside, ws, |state, now| {
			let cleanup = state.files.uploads.values().any(|u| {
				if u.completed.is_some() {
					!u.parts.is_empty()
				} else {
					u.expires_at <= now
				}
			});
			let due = state
				.duties
				.duties
				.values()
				.filter(|d| {
					d.status == DutyStatus::Enabled
						&& (d.next_due_at.is_some_and(|t| t <= now)
							|| state.duties.events.iter().any(|e| {
								e.duty_id == d.id
									&& e.outcome == EventOutcome::Pending
									&& e.next_attempt_at <= now
							}))
				})
				.map(|d| d.id)
				.collect::<Vec<_>>();
			Ok((due, cleanup))
		})
		.await?;
	let mut error = None;
	for id in due {
		if let Err(e) = tick(store, outside, ws, id).await {
			// One failed Script must not starve unrelated eligible Duties.
			error = Some(e);
		}
	}
	if cleanup {
		files::reap(store, outside, ws).await?;
	}
	if let Some(e) = error {
		return Err(e);
	}
	Ok(())
}
