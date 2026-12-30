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

pub(super) fn resource(tenant: TenantId, name: String) -> Resource {
	let now = Utc::now();
	Resource {
		resource: name,
		tenant_id: tenant.get(),
		current_version: None,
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

/// Secret Manager gives out the numbers, and never the same one twice.
pub(super) fn pin(stored: &mut Resource, version: i64, now: DateTime<Utc>) {
	stored.current_version = Some(stored.current_version.unwrap_or(0).max(version));
	stored.pinned_version = Some(version);
	stored.updated_at = now;
}

pub(super) async fn stored(tx: &mut Tx, tenant: TenantId, resource: &str) -> Result<Resource> {
	Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_resource().eq(resource))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)
}

pub(super) async fn named(tx: &mut Tx, tenant: TenantId, name: &str) -> Result<Option<Resource>> {
	Ok(lookup(tx, tenant, name)
		.await?
		.filter(|row| row.retired_at.is_none()))
}

// A retired secret keeps its name until it is erased, beside a live one that took the name.
async fn lookup(tx: &mut Tx, tenant: TenantId, name: &str) -> Result<Option<Resource>> {
	domain::validate_name(name)?;
	Ok(Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_name().eq(Some(name.to_owned())))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.filter(|row| row.secret_id.is_some())
		.min_by_key(|row| row.retired_at.is_some()))
}

pub(super) async fn remove(tx: &mut Tx, tenant: TenantId, key: &str) -> Result<()> {
	Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_resource().eq(key))
		.delete_with_conn(tx)
		.await?;
	Ok(())
}

fn metadata(row: Resource) -> Result<Metadata> {
	Ok(Metadata {
		id: row.secret_id.ok_or_else(missing)?,
		tenant_id: row.tenant_id.into(),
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
	// different Tenants even when their inputs are identical.
	pub(super) fn digest(&self, tenant: TenantId, context: &[u8], value: &str) -> Result<String> {
		let key = self
			.key
			.as_ref()
			.ok_or(app::Error::ConnectionStoreUnavailable)?;
		let mut derived =
			Hmac::<Sha256>::new_from_slice(key.expose_secret().as_bytes()).expect("HMAC key");
		derived.update(context);
		derived.update(tenant.get().as_bytes());
		let mut mac =
			Hmac::<Sha256>::new_from_slice(&derived.finalize().into_bytes()).expect("derived key");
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
		tenant: TenantId,
		person: IdentityId,
	) -> Result<Reply> {
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				administrator(tx, tenant, person).await?;
				Reply::json(
					Resource::rows(tx, tenant.get())
						.await?
						.into_iter()
						.filter(|r| r.secret_id.is_some() && r.retired_at.is_none())
						.map(metadata)
						.collect::<Result<Vec<_>>>()?,
				)
			})
			.await
	}

	/// Store the credential that a person gave for this one Connection. `expected` is the
	/// revision of the stored row, and `None` is for a Connection that is new.
	pub(super) async fn store_inline(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		row: &mut Connection,
		expected: Option<i64>,
		value: &SecretString,
	) -> Result<()> {
		self.calls()?;
		validate(value)?;
		let tenant = row.tenant_id.into();
		let scope = DatabaseScope::Tenant(row.tenant_id);
		let name = self.manager.secret_resource(row.id);
		let replaced = match &row.credential_resource {
			None => None,
			Some(_) => Some(
				self.store
					.pool
					.atomic_with(outside, &scope, async |tx| {
						administrator(tx, tenant, person).await?;
						stored(tx, tenant, &name).await
					})
					.await?,
			),
		};
		let is_new = replaced.is_none();
		let old = replaced.as_ref().and_then(|row| row.pinned_version);
		let mut saved = replaced.unwrap_or_else(|| resource(tenant, name.clone()));
		let recorded = hosts(row)?
			.iter()
			.map(|destination| domain::endpoint_host(&format!("https://{destination}/")))
			.collect::<aidash_domain::Result<Vec<_>>>()?;
		let recorded = domain::normalize_hosts(&recorded)?;
		if is_new {
			self.manager.create_secret(outside, tenant, row.id).await?;
		}
		let mut added = None;
		let result = async {
			let version = self
				.manager
				.add_secret_version(outside, tenant, &name, &recorded, value)
				.await?;
			let number = number(&version, &name)?;
			added = Some(version);
			pin(&mut saved, number, Utc::now());
			row.credential_resource = Some(name.clone());
			row.state = "active".into();
			row.updated_at = Utc::now();
			self.store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					administrator(tx, tenant, person).await?;
					if is_new {
						saved.add(tx).await?;
					} else {
						saved.put(tx).await?;
					}
					let Some(expected) = expected else {
						return self.insert(tx, row).await;
					};
					let current = connection(tx, tenant, row.id.into()).await?;
					if current.revision != expected || current.revoked_at.is_some() {
						return Err(conflict());
					}
					row.revision = expected + 1;
					row.put(tx).await
				})
				.await
		}
		.await;
		if let Err(error) = result {
			if is_new {
				cleanup::gone(self.manager.delete(outside, tenant, &name).await)?;
			} else if let Some(version) = added {
				cleanup::gone(self.manager.destroy(outside, tenant, &version).await)?;
			}
			return Err(error);
		}
		if let Some(old) = old {
			let old = pin_name(&name, old);
			cleanup::gone(self.manager.destroy(outside, tenant, &old).await)?;
		}
		Ok(())
	}

	pub(super) async fn erase_secret(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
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
		cleanup::gone(self.manager.delete(outside, tenant, &row.resource).await)?;
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				administrator(tx, tenant, person).await?;
				remove(tx, tenant, &row.resource).await
			})
			.await
	}

	pub(super) async fn change_secret(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		name: &str,
		req: &Request,
	) -> Result<Reply> {
		let change: Change = serde_json::from_slice(&req.body)?;
		let scope = DatabaseScope::Tenant(tenant.get());
		let previous = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administrator(tx, tenant, person).await?;
				let mut existing = lookup(tx, tenant, name).await?;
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
			self.erase_secret(outside, tenant, person, &row).await?;
			return Ok(Reply::empty(StatusCode::NO_CONTENT));
		}
		self.calls()?;
		let value = change.value.ok_or_else(|| {
			Error::Invalid(
				"Supply the value when setting a Tenant secret or changing its hosts".into(),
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
		let fingerprint = self.digest(tenant, b"aidash-tenant-secret-fingerprint-v1\0", raw)?;
		let is_new = previous.is_none();
		let mut row = match previous {
			Some(mut row) => {
				row.revision += 1;
				row
			}
			None => {
				let id = Uuid::now_v7();
				let mut row = resource(tenant, self.manager.secret_resource(id));
				row.name = Some(name.to_owned());
				row.secret_id = Some(id);
				self.manager.create_secret(outside, tenant, id).await?;
				row
			}
		};
		let id = row.secret_id.ok_or_else(missing)?;
		if row.resource != self.manager.secret_resource(id) {
			return Err(missing());
		}
		let old = row.pinned_version;
		let resource_name = row.resource.clone();
		let pin = self
			.manager
			.add_secret_version(outside, tenant, &row.resource, &hosts, &value)
			.await;
		let pin = match pin {
			Ok(pin) => pin,
			Err(error) => {
				if is_new {
					cleanup::gone(self.manager.delete(outside, tenant, &row.resource).await)?;
				}
				return Err(error.into());
			}
		};
		self::pin(&mut row, number(&pin, &resource_name)?, Utc::now());
		row.fingerprint = Some(fingerprint[..16].to_owned());
		row.last4 = Some(if raw.len() <= 4 {
			"****".into()
		} else {
			raw[raw.len() - 4..].into()
		});
		row.hosts = Some(hosts);
		let saved = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administrator(tx, tenant, person).await?;
				let current = named(tx, tenant, name).await?;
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
				cleanup::gone(self.manager.delete(outside, tenant, &row.resource).await)?;
			} else {
				self.manager.destroy(outside, tenant, &pin).await?;
			}
			return Err(error);
		}
		if let Some(old) = old {
			self.manager
				.destroy(outside, tenant, &pin_name(&resource_name, old))
				.await?;
		}
		Reply::json(metadata(row)?)
	}
}
