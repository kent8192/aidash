// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_capability::workspace_secret::{Attach, SecretSubject};
use app::plan_connections::RefreshFailure;
use chrono::Duration;

enum Pin {
	Secret(Uuid, String),
	OAuth(String),
	Refresh { owner: Uuid, pin: String },
}

impl Managed {
	// Reserve a single refresh before leaving the transaction. A worker
	// crash after dispatch must never result in replaying a spent grant.
	async fn reserve(
		&self,
		tx: &mut Tx,
		ws: WorkspaceId,
		id: ConnectionId,
		call: &SecretCall,
	) -> Result<Pin> {
		let now = lock_workspace(tx, ws).await?;
		let mut row = connection(tx, ws, id).await?;
		if row.revoked_at.is_some()
			|| row.state != "active"
			|| !row
				.allowed_destinations
				.iter()
				.any(|host| format!("https://{host}") == call.destination.origin)
		{
			return Err(denied());
		}
		if let Some(name) = row.settings["secret"].as_str() {
			let stored = secrets::named(tx, ws, name).await?.ok_or_else(missing)?;
			let secret = stored.secret_id.ok_or_else(missing)?;
			if row.settings["secret_id"] != json!(secret)
				|| self.manager.secret_resource(secret) != stored.resource
			{
				return Err(missing());
			}
			app::workspace_secrets::admit(
				name,
				&format!("{}/", call.destination.origin),
				stored.hosts.as_deref(),
			)?;
			return Ok(Pin::Secret(
				secret,
				version(stored.pinned_version.as_deref(), &stored.resource)?.to_owned(),
			));
		}
		let resource = row.secret_resource.as_ref().ok_or_else(missing)?;
		let pin = version(row.pinned_version.as_deref(), resource)?.to_owned();
		if row.settings["oauth"] != true {
			if *resource != self.manager.secret_resource(row.id) {
				return Err(denied());
			}
			return Ok(Pin::Secret(row.id, pin));
		}
		if self.manager.connection_resource(row.id) != *resource
			|| row.settings["resource"] != call.destination.origin
		{
			return Err(denied());
		}
		if row.refresh_state != "idle" {
			return Err(Error::Unavailable(
				"Connection refresh in progress or uncertain".into(),
			));
		}
		if row.access_expires_at.is_none_or(|end| end > now) {
			return Ok(Pin::OAuth(pin));
		}
		if row.settings["refresh"] != true {
			return Err(missing());
		}
		let owner = Uuid::now_v7();
		row.refresh_state = "dispatched".into();
		row.refresh_owner = Some(owner);
		row.refresh_generation += 1;
		row.refresh_base_revision = Some(row.revision);
		row.refresh_lease_until = Some(now + Duration::seconds(60));
		row.refresh_intent_version = row.pinned_version.clone();
		row.put(tx).await?;
		Ok(Pin::Refresh { owner, pin })
	}

	async fn refresh(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: ConnectionId,
		owner: Uuid,
		pin: &str,
	) -> Result<String> {
		let outcome = self.calls()?.oauth.refresh(ws, id, pin).await;
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = lock_workspace(tx, ws).await?;
				let mut row = connection(tx, ws, id).await?;
				if row.state != "active"
					|| row.revoked_at.is_some()
					|| row.refresh_owner != Some(owner)
					|| row.refresh_state != "dispatched"
					|| row.refresh_base_revision != Some(row.revision)
					|| row.refresh_intent_version != row.pinned_version
					|| row.refresh_lease_until.is_none_or(|end| end <= now)
				{
					return Err(conflict());
				}
				row.refresh_owner = None;
				row.refresh_lease_until = None;
				row.refresh_state = "idle".into();
				let result = match outcome {
					Ok(receipt) => {
						let pin = receipt.version.clone();
						oauth::apply_receipt(&mut row, receipt, now)?;
						row.updated_at = now;
						row.revision += 1;
						Ok(pin)
					}
					Err(RefreshFailure::Unavailable(error)) => Err(error.into()),
					Err(RefreshFailure::Terminal) => {
						row.state = "needs_reconnection".into();
						Err(missing())
					}
					Err(RefreshFailure::Ambiguous(error)) => {
						row.state = "needs_reconnection".into();
						row.refresh_state = "uncertain".into();
						Err(error.into())
					}
				};
				if row.refresh_state == "idle" {
					row.refresh_intent_version = None;
					row.refresh_base_revision = None;
				}
				row.put(tx).await?;
				Ok(result)
			})
			.await?
	}

	pub(super) async fn resolve_route(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute> {
		match &call.subject {
			SecretSubject::Run(run) if run.workspace_id == ws.get() => {
				super::super::authority::active(&self.store, outside, *run).await?;
			}
			SecretSubject::Workbench { workspace_id, call }
				if *workspace_id == ws.get() && !call.is_nil() => {}
			_ => return Err(denied().into()),
		}
		let calls = self.calls()?;
		let pin = self
			.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				self.reserve(tx, ws, id, &call).await
			})
			.await?;
		let pin = match pin {
			Pin::Secret(secret, version) => {
				let grant = SecretCallGrant {
					workspace_id: ws,
					secret,
					version,
					destination: call.destination,
					methods: call.methods,
					attach: call.attach,
					subject: call.subject,
					max_response_bytes: call.max_response_bytes,
				};
				return calls.secrets.route(grant).await;
			}
			Pin::OAuth(pin) => pin,
			Pin::Refresh { owner, pin } => self.refresh(outside, ws, id, owner, &pin).await?,
		};
		if call.attach != Attach::Bearer {
			return Err(denied().into());
		}
		calls.oauth.route(ws, id, &pin, call).await
	}
}
