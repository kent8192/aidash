// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;

pub(super) fn gone(result: app::Result<()>) -> Result<()> {
	match result {
		Ok(()) | Err(app::Error::NotFound(_)) => Ok(()),
		Err(err) => Err(err.into()),
	}
}

impl Managed {
	// A refresh can reach Secret Manager even when its reply never reaches the
	// database. Retire every version and defer reporting revocation failures
	// until the stored grants and the dynamic client have been erased.
	async fn purge_grant(
		&self,
		outside: &mut OutsideTx,
		row: &Connection,
	) -> Result<Option<Error>> {
		let tenant = TenantId::new(row.tenant_id);
		let mut failure = None;
		if let Some(resource) = row.credential_resource.as_deref() {
			if row.settings["oauth"] == true {
				if resource != self.manager.connection_resource(row.id) {
					return Err(denied());
				}
				let versions = match self.manager.versions(outside, tenant, resource).await {
					Err(app::Error::NotFound(_)) => Vec::new(),
					versions => versions?,
				};
				for pin in versions {
					let version = number(&pin, resource)?.to_string();
					let revoked = match self.calls() {
						Ok(calls) => calls.oauth.revoke(tenant, row.id.into(), &version).await,
						Err(err) => Err(err),
					};
					if let Err(err) = revoked {
						failure.get_or_insert(err.into());
					}
					gone(self.manager.destroy(outside, tenant, &pin).await)?;
				}
				gone(self.manager.delete_emptied(outside, tenant, resource).await)?;
			} else {
				if resource != self.manager.secret_resource(row.id)
					&& resource != self.manager.resource(row.id)
				{
					return Err(denied());
				}
				gone(self.manager.delete(outside, tenant, resource).await)?;
			}
		}
		if let Some(client) = row.settings.get("dynamic_client") {
			let id = serde_json::from_value(client.clone())?;
			gone(
				self.manager
					.delete(outside, tenant, &self.manager.oauth_client_resource(id))
					.await,
			)?;
		}
		Ok(failure)
	}

	pub(super) async fn disconnect(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		id: ConnectionId,
	) -> Result<Option<Error>> {
		let scope = DatabaseScope::Tenant(tenant.get());
		// Preserve the resource and pin until remote cleanup succeeds. A retry
		// repeats the shared transition, including for a pending authorization.
		let row = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administrator(tx, tenant, person).await?;
				let mut row = connection(tx, tenant, id).await?;
				if row.revoked_at.is_none() {
					let now = Utc::now();
					row.revoked_at = Some(now);
					row.updated_at = now;
					row.state = "revoked".into();
					row.revision += 1;
					row.refresh_state = "disconnecting".into();
					row.refresh_owner = None;
					row.refresh_lease_until = None;
					row.refresh_base_revision = None;
					row.refresh_intent_version = None;
					row.put(tx).await?;
				}
				Ok(row)
			})
			.await?;
		// Runs that wait for the Connection in any Workspace of the Tenant stop waiting.
		app::tenants::change_tenant(outside, &self.store, tenant, |state, now| {
			state.revoke_connection(person, id, now)
		})
		.await?;
		self.finish_cleanup(outside, person, &row).await
	}

	pub(super) async fn finish_cleanup(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		row: &Connection,
	) -> Result<Option<Error>> {
		let tenant = TenantId::new(row.tenant_id);
		let scope = DatabaseScope::Tenant(tenant.get());
		let failure = self.purge_grant(outside, row).await?;
		self.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administrator(tx, tenant, person).await?;
				let mut current = connection(tx, tenant, row.id.into()).await?;
				if current.revoked_at.is_none()
					&& (current.state != "needs_reconnection"
						|| current.created_by != Some(person.get())
						|| current.credential_resource != row.credential_resource)
				{
					return Err(conflict());
				}
				current.refresh_state = "idle".into();
				current.credential_resource = None;
				current.settings = json!({});
				current.access_expires_at = None;
				current.refresh_expires_at = None;
				current.put(tx).await?;
				if let Some(resource) = row.credential_resource.as_deref() {
					secrets::remove(tx, tenant, resource).await?;
				}
				Ok(())
			})
			.await?;
		Ok(failure)
	}
}
