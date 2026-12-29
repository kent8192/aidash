// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use app::workspace_secrets::Metadata;
use hmac::{Hmac, Mac};
use sha2::Sha256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
	expected_revision: i64,
	value: Option<SecretString>,
	hosts: Option<Vec<String>>,
}

pub(super) fn resource(ws: WorkspaceId, name: String) -> Resource {
	let now = Utc::now();
	Resource {
		resource: name,
		workspace_id: ws.get(),
		next_version: 1,
		secret_id: None,
		name: None,
		hosts: None,
		fingerprint: None,
		last4: None,
		pinned_version: None,
		revision: 1,
		created_at: now,
		updated_at: now,
		retired_at: None,
	}
}

pub(super) async fn named(tx: &mut Tx, ws: WorkspaceId, name: &str) -> Result<Option<Resource>> {
	Ok(lookup(tx, ws, name)
		.await?
		.filter(|row| row.retired_at.is_none()))
}

async fn lookup(tx: &mut Tx, ws: WorkspaceId, name: &str) -> Result<Option<Resource>> {
	domain::validate_name(name)?;
	Ok(Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_name().eq(Some(name.to_owned())))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|row| row.secret_id.is_some()))
}

pub(super) async fn remove(tx: &mut Tx, ws: WorkspaceId, key: &str) -> Result<()> {
	Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_resource().eq(key))
		.delete_with_conn(tx)
		.await?;
	Ok(())
}

fn metadata(row: Resource) -> Result<Metadata> {
	Ok(Metadata {
		id: row.secret_id.ok_or_else(missing)?,
		workspace_id: row.workspace_id.into(),
		name: row.name.ok_or_else(missing)?,
		hosts: row.hosts.ok_or_else(missing)?,
		fingerprint: row.fingerprint.ok_or_else(missing)?,
		last4: row.last4.ok_or_else(missing)?,
		created_at: row.created_at,
		updated_at: row.updated_at,
		revision: row.revision,
	})
}

fn validate(value: &SecretString) -> Result<()> {
	let raw = value.expose_secret();
	if raw.is_empty()
		|| raw.len() > 4096
		|| raw.trim() != raw
		|| !raw.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
	{
		return Err(Error::Invalid(
			"A credential needs 1 to 4096 printable ASCII characters".into(),
		));
	}
	Ok(())
}

impl Managed {
	// The fingerprint and the one-use OAuth verifier use different keys in
	// different Workspaces even when their inputs are identical.
	pub(super) fn digest(&self, ws: WorkspaceId, context: &[u8], value: &str) -> Result<String> {
		let key = self
			.key
			.as_ref()
			.ok_or(app::Error::ConnectionStoreUnavailable)?;
		let mut workspace =
			Hmac::<Sha256>::new_from_slice(key.expose_secret().as_bytes()).expect("HMAC key");
		workspace.update(context);
		workspace.update(ws.get().as_bytes());
		let mut mac = Hmac::<Sha256>::new_from_slice(&workspace.finalize().into_bytes())
			.expect("derived key");
		mac.update(value.as_bytes());
		Ok(mac
			.finalize()
			.into_bytes()
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect())
	}

	pub(super) async fn list_secrets(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
	) -> Result<Reply> {
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				owner(tx, ws, person).await?;
				Reply::json(
					Resource::rows(tx, ws.get())
						.await?
						.into_iter()
						.filter(|r| r.secret_id.is_some() && r.retired_at.is_none())
						.map(metadata)
						.collect::<Result<Vec<_>>>()?,
				)
			})
			.await
	}

	pub(super) async fn store_inline(
		&self,
		outside: &mut OutsideTx,
		row: &mut Connection,
		value: &SecretString,
	) -> Result<()> {
		validate(value)?;
		let ws = row.workspace_id.into();
		let mut stored = resource(ws, self.manager.secret_resource(row.id));
		let hosts = row
			.allowed_destinations
			.iter()
			.map(|destination| domain::endpoint_host(&format!("https://{destination}/")))
			.collect::<aidash_domain::Result<Vec<_>>>()?;
		let hosts = domain::normalize_hosts(&hosts)?;
		self.manager.create_secret(outside, ws, row.id).await?;
		let result = async {
			stored.pinned_version = Some(
				self.manager
					.add_secret_version(outside, ws, &stored.resource, &hosts, value)
					.await?,
			);
			row.secret_resource = Some(stored.resource.clone());
			row.pinned_version = stored.pinned_version.clone();
			row.state = "active".into();
			self.store
				.pool
				.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
					owner(tx, ws, row.created_by.into()).await?;
					stored.add(tx).await?;
					row.add(tx).await
				})
				.await
		}
		.await;
		if result.is_err() {
			self.manager.delete(outside, ws, &stored.resource).await?;
		}
		result
	}

	pub(super) async fn erase_secret(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
		row: &Resource,
	) -> Result<()> {
		if row.retired_at.is_none()
			|| row.resource
				!= self
					.manager
					.secret_resource(row.secret_id.ok_or_else(missing)?)
		{
			return Err(denied());
		}
		cleanup::gone(self.manager.delete(outside, ws, &row.resource).await)?;
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				owner(tx, ws, person).await?;
				remove(tx, ws, &row.resource).await
			})
			.await
	}

	pub(super) async fn change_secret(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
		name: &str,
		req: &Request,
	) -> Result<Reply> {
		let change: Change = serde_json::from_slice(&req.body)?;
		let scope = DatabaseScope::of(ws);
		let previous = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				let mut existing = lookup(tx, ws, name).await?;
				if existing.as_ref().map_or(0, |r| r.revision) != change.expected_revision
					|| req.method != "DELETE"
						&& existing.as_ref().is_some_and(|r| r.retired_at.is_some())
				{
					return Err(conflict());
				}
				if req.method == "DELETE" {
					let row = existing.as_mut().ok_or_else(missing)?;
					row.retired_at = Some(Utc::now());
					row.put(tx).await?;
				}
				Ok(existing)
			})
			.await?;
		if req.method == "DELETE" {
			let row = previous.ok_or_else(missing)?;
			self.erase_secret(outside, ws, person, &row).await?;
			return Ok(Reply::empty(StatusCode::NO_CONTENT));
		}
		self.calls()?;
		let value = change.value.ok_or_else(|| {
			Error::Invalid(
				"Supply the value when setting a Workspace Secret or changing its hosts".into(),
			)
		})?;
		validate(&value)?;
		let hosts = domain::normalize_hosts(
			&change
				.hosts
				.or_else(|| previous.as_ref().and_then(|r| r.hosts.clone()))
				.unwrap_or_default(),
		)?;
		let raw = value.expose_secret();
		let fingerprint = self.digest(ws, b"aidash-workspace-secret-fingerprint-v1\0", raw)?;
		let is_new = previous.is_none();
		let mut row = match previous {
			Some(mut row) => {
				row.revision += 1;
				row
			}
			None => {
				let id = Uuid::now_v7();
				let mut row = resource(ws, self.manager.secret_resource(id));
				row.name = Some(name.to_owned());
				row.secret_id = Some(id);
				self.manager.create_secret(outside, ws, id).await?;
				row
			}
		};
		let id = row.secret_id.ok_or_else(missing)?;
		if row.resource != self.manager.secret_resource(id) {
			return Err(missing());
		}
		let old = row.pinned_version.take();
		let pin = self
			.manager
			.add_secret_version(outside, ws, &row.resource, &hosts, &value)
			.await;
		let pin = match pin {
			Ok(pin) => pin,
			Err(error) => {
				if is_new {
					cleanup::gone(self.manager.delete(outside, ws, &row.resource).await)?;
				}
				return Err(error.into());
			}
		};
		row.pinned_version = Some(pin.clone());
		row.fingerprint = Some(fingerprint[..16].to_owned());
		row.last4 = Some(if raw.len() <= 4 {
			"****".into()
		} else {
			raw[raw.len() - 4..].into()
		});
		row.updated_at = Utc::now();
		row.hosts = Some(hosts);
		let saved = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				let current = named(tx, ws, name).await?;
				if current.as_ref().map_or(0, |r| r.revision) != change.expected_revision
					|| current.is_some_and(|r| r.secret_id != Some(id))
				{
					return Err(conflict());
				}
				if is_new {
					row.add(tx).await
				} else {
					row.put(tx).await
				}
			})
			.await;
		if let Err(error) = saved {
			if is_new {
				cleanup::gone(self.manager.delete(outside, ws, &row.resource).await)?;
			} else {
				self.manager.destroy(outside, ws, &pin).await?;
			}
			return Err(error);
		}
		if let Some(old) = old {
			self.manager.destroy(outside, ws, &old).await?;
		}
		Reply::json(metadata(row)?)
	}
}
