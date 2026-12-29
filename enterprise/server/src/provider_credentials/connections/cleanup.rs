// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use app::ports::WorkspaceRepository;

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
		let ws = row.workspace_id.into();
		let mut failure = None;
		if let Some(resource) = row.secret_resource.as_deref() {
			if row.settings["oauth"] == true {
				if resource != self.manager.connection_resource(row.id) {
					return Err(denied());
				}
				let versions = match self.manager.versions(outside, ws, resource).await {
					Err(app::Error::NotFound(_)) => Vec::new(),
					versions => versions?,
				};
				for pin in versions {
					let number = version(Some(&pin), resource)?;
					let revoked = match self.calls() {
						Ok(calls) => calls.oauth.revoke(ws, row.id.into(), number).await,
						Err(err) => Err(err),
					};
					if let Err(err) = revoked {
						failure.get_or_insert(err.into());
					}
					gone(self.manager.destroy(outside, ws, &pin).await)?;
				}
				gone(self.manager.delete_emptied(outside, ws, resource).await)?;
			} else {
				if resource != self.manager.secret_resource(row.id)
					&& resource != self.manager.resource(row.id)
				{
					return Err(denied());
				}
				gone(self.manager.delete(outside, ws, resource).await)?;
			}
		}
		if let Some(client) = row.settings.get("dynamic_client") {
			let id = serde_json::from_value(client.clone())?;
			gone(
				self.manager
					.delete(outside, ws, &self.manager.oauth_client_resource(id))
					.await,
			)?;
		}
		Ok(failure)
	}

	pub(super) async fn disconnect(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
		id: ConnectionId,
	) -> Result<Option<Error>> {
		let scope = DatabaseScope::of(ws);
		// Preserve the resource and pin until remote cleanup succeeds. A retry
		// repeats the shared transition, including for a pending authorization.
		let row = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				let mut row = connection(tx, ws, id).await?;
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
		self.store
			.transact(outside, ws, |state, now| {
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
		let ws = row.workspace_id.into();
		let scope = DatabaseScope::of(ws);
		let failure = self.purge_grant(outside, row).await?;
		self.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				let mut current = connection(tx, ws, row.id.into()).await?;
				if current.revoked_at.is_none()
					&& (current.state != "needs_reconnection"
						|| current.created_by != person.get()
						|| current.secret_resource != row.secret_resource)
				{
					return Err(conflict());
				}
				current.refresh_state = "idle".into();
				current.secret_resource = None;
				current.pinned_version = None;
				current.settings = json!({});
				current.access_expires_at = None;
				current.refresh_expires_at = None;
				current.put(tx).await?;
				if let Some(resource) = row.secret_resource.as_deref() {
					secrets::remove(tx, ws, resource).await?;
				}
				Ok(())
			})
			.await?;
		Ok(failure)
	}
}
