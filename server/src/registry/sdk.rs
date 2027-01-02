//! Script API credentials identify one running command. The effect list comes
//! from the pinned version in the database, never from a request or token.
use super::*;
use crate::models::{Duties, ScriptCalls, Tasks, TenantConnections, TenantScriptTools};
use aidash_runner_protocol::EgressCredential;
use app::script_tools::ScriptCall;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use reinhardt::db::orm::Model;
use sha2::Sha256;
use std::collections::BTreeSet;

fn signature(store: &Store, payload: &str) -> app::Result<Hmac<Sha256>> {
	let mut mac = Hmac::new_from_slice(store.identity.signing_key()?)
		.map_err(|_| app::Error::Internal("Script signing key".into()))?;
	mac.update(b"script.v1.");
	mac.update(payload.as_bytes());
	Ok(mac)
}

pub(super) fn issue(
	store: &Store,
	call: &ScriptCall,
	operation: Uuid,
) -> app::Result<EgressCredential> {
	let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(call.workspace_id, operation))?);
	let tag = URL_SAFE_NO_PAD.encode(signature(store, &payload)?.finalize().into_bytes());
	Ok(EgressCredential(format!("script.v1.{payload}.{tag}")))
}

pub(super) fn proxy_credential(
	store: &Store,
	call: &ScriptCall,
	operation: Uuid,
) -> app::Result<EgressCredential> {
	let token = issue(store, call, operation)?;
	let payload = token
		.0
		.strip_prefix("script.v1.")
		.ok_or(app::Error::Unauthorized)?;
	let workspace = URL_SAFE_NO_PAD.encode(call.workspace_id.to_string());
	Ok(EgressCredential(format!(
		"aidash-script-v1.workspace.{workspace}.{payload}"
	)))
}

fn verify(store: &Store, ws: WorkspaceId, credential: &str) -> Result<Uuid> {
	let (payload, tag) = credential
		.strip_prefix("script.v1.")
		.filter(|s| s.len() < 256)
		.and_then(|s| s.split_once('.'))
		.ok_or(Error::Unauthorized)?;
	let bytes = URL_SAFE_NO_PAD
		.decode(tag)
		.map_err(|_| Error::Unauthorized)?;
	signature(store, payload)?
		.verify_slice(&bytes)
		.map_err(|_| Error::Unauthorized)?;
	let (signed, operation): (WorkspaceId, Uuid) = serde_json::from_slice(
		&URL_SAFE_NO_PAD
			.decode(payload)
			.map_err(|_| Error::Unauthorized)?,
	)
	.map_err(|_| Error::Unauthorized)?;
	if ws != signed {
		return Err(denied());
	}
	Ok(operation)
}

pub(super) fn effect(method: &str, path: &[&str]) -> Result<&'static str> {
	match (method, path) {
		("GET", ["tasks"] | ["tasks", _] | ["tasks", _, "artifacts"]) => Ok("aidash:tasks"),
		("GET", ["artifacts", _, "versions", _, "content"] | ["files"]) => Ok("aidash:files"),
		("GET", ["members"]) => Ok("aidash:members"),
		("GET", ["agents"]) => Ok("aidash:agents"),
		("GET", ["duties"]) => Ok("aidash:duties"),
		("GET", ["usage"]) => Ok("aidash:usage"),
		("GET", ["collections"] | ["collections", _, "records"]) => Ok("records:read"),
		("POST", ["collections", _, "records"]) | ("PATCH", ["collections", _, "records", _]) => {
			Ok("records:write")
		}
		("GET", ["scripts"]) | ("POST", ["scripts", _, "invoke"]) => Ok("scripts:invoke"),
		_ => Err(denied()),
	}
}

async fn live_command(
	tx: &mut Tx,
	ws: WorkspaceId,
	operation: Uuid,
	now: DateTime<Utc>,
) -> Result<(ScriptCalls, TenantScriptTools)> {
	let row = ScriptCalls::objects()
		.filter(ScriptCalls::field_workspace_id().eq(ws.get()))
		.filter(ScriptCalls::field_id().eq(operation))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|r| {
			r.status == "running"
				&& r.ended_at.is_none()
				&& now < r.started_at + chrono::Duration::seconds(600)
		})
		.ok_or_else(denied)?;
	let version = TenantScriptTools::objects()
		.filter(TenantScriptTools::field_tenant_id().eq(row.tenant_id))
		.filter(TenantScriptTools::field_id().eq(row.script_tool_id))
		.all_with_executor(tx)
		.await?
		.pop()
		.filter(|r| r.enabled)
		.ok_or_else(denied)?;
	Ok((row, version))
}

fn authority(row: &ScriptCalls, ws: WorkspaceId) -> Result<RunAuthority> {
	let run: RunAuthority =
		serde_json::from_value(row.logs[0]["authority"].clone()).map_err(|_| denied())?;
	if row.run_id != Some(run.run_id.get()) || run.workspace_id != ws {
		return Err(denied());
	}
	Ok(run)
}

fn effects(tool: &TenantScriptTools) -> Result<Vec<String>> {
	Ok(super::script_version(tool)?
		.config
		.declared_effects
		.iter()
		.map(ToString::to_string)
		.collect())
}

/// Pin the account as well as the Connection name. A replacement with
/// the same name must never inherit an already running command.
pub(super) async fn connections(
	tx: &mut Tx,
	tool: &TenantScriptTools,
	ws: WorkspaceId,
	now: DateTime<Utc>,
) -> Result<BTreeSet<(Uuid, i64)>> {
	let names = effects(tool)?
		.iter()
		.filter_map(|effect| effect.strip_prefix("external:").map(str::to_owned))
		.collect::<Vec<_>>();
	if names.is_empty() {
		return Ok(BTreeSet::new());
	}
	TenantConnections::objects()
		.filter(TenantConnections::field_tenant_id().eq(tool.tenant_id))
		.filter(TenantConnections::field_name().is_in(names))
		.filter(TenantConnections::field_revoked_at().is_null())
		.all_with_executor(tx)
		.await?
		.into_iter()
		.filter(|row| {
			row.state == "active" && row.access_expires_at.is_none_or(|expires| expires > now)
		})
		.filter_map(|row| {
			let pin = (row.id, row.revision);
			match crate::store::registry::connection(row) {
				// A Connection serves only the Workspaces that an administrator chose.
				Ok(connection) => connection
					.scope
					.workspace_scope
					.permits(ws)
					.then_some(Ok(pin)),
				Err(error) => Some(Err(error)),
			}
		})
		.collect()
}

/// Only a Script executing for a live Run has an Egress grant. The
/// ordinary Task dispatch permit and exact-call checks still apply.
pub(crate) async fn script_scope(
	store: &Store,
	outside: &mut OutsideTx,
	credential: &str,
) -> app::Result<(RunAuthority, BTreeSet<String>)> {
	let (name, payload) = credential
		.strip_prefix("aidash-script-v1.workspace.")
		.and_then(|s| s.split_once('.'))
		.filter(|(name, _)| name.len() <= 64)
		.ok_or(app::Error::Unauthorized)?;
	let ws: WorkspaceId = URL_SAFE_NO_PAD
		.decode(name)
		.ok()
		.and_then(|bytes| String::from_utf8(bytes).ok())
		.and_then(|s| s.parse().ok())
		.ok_or(app::Error::Unauthorized)?;
	let operation = verify(store, ws, &format!("script.v1.{payload}"))?;
	store
		.workspace_tx(outside, ws, async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let (row, tool) = live_command(tx, ws, operation, now).await?;
			let auth = authority(&row, ws)?;
			let pins: BTreeSet<(Uuid, i64)> =
				serde_json::from_value(row.logs[0]["connections"].clone()).map_err(|_| denied())?;
			let active = connections(tx, &tool, ws, now).await?;
			let allowed = pins
				.intersection(&active)
				.map(|(id, _)| id.to_string())
				.collect::<BTreeSet<_>>();
			if allowed.is_empty() {
				return Err(denied());
			}
			let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
			state.check_egress(&crate::egress::scope(auth), auth.task_id, now)?;
			Ok((auth, allowed))
		})
		.await
		.map_err(Into::into)
}

pub(super) async fn active(
	tx: &mut Tx,
	ws: WorkspaceId,
	operation: Uuid,
	effect: &str,
	now: DateTime<Utc>,
) -> Result<(IdentityId, Option<RunAuthority>, Uuid)> {
	let (row, tool) = live_command(tx, ws, operation, now).await?;
	if !effects(&tool)?.iter().any(|e| e == effect) {
		return Err(denied());
	}
	let (person, auth) = match (row.caller_identity_id, row.run_id, row.duty_id) {
		(Some(id), None, None) => (id.into(), None),
		(None, Some(_), None) => {
			let run = authority(&row, ws)?;
			participant(tx, ws, Principal::Run(run), now).await?;
			let task = Tasks::rows(tx, ws.get())
				.await?
				.into_iter()
				.find(|task| task.id == run.task_id.get() && task.ended_at.is_none())
				.ok_or_else(denied)?;
			(task.requester_identity_id.into(), Some(run))
		}
		(None, None, Some(id)) => {
			let requester = Duties::rows(tx, ws.get())
				.await?
				.into_iter()
				.find(|d| {
					d.id == id
						&& d.status == "enabled"
						&& [d.filter_script_tool_id, d.poll_script_tool_id]
							.contains(&Some(row.script_tool_id))
				})
				.and_then(|d| d.requester_identity_id)
				.ok_or_else(denied)?;
			if row.logs[0]["requester"] != requester.to_string() {
				return Err(denied());
			}
			(requester.into(), None)
		}
		_ => return Err(denied()),
	};
	participant(tx, ws, Principal::Person(person), now).await?;
	Ok((person, auth, operation))
}

pub(crate) async fn sdk_identity(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	credential: &str,
	method: &str,
	tail: &[&str],
) -> Result<(IdentityId, Option<RunAuthority>, Uuid)> {
	let operation = verify(store, ws, credential)?;
	let effect = effect(method, tail)?;
	let identify = async |tx: &mut Tx, now| active(tx, ws, operation, effect, now).await;
	if method == "GET" {
		return store.look(outside, ws, identify).await;
	}
	store
		.workspace_tx(outside, ws, async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			identify(tx, now).await
		})
		.await
}
