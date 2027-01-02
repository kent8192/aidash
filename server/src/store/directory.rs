//! The lookups that come before any scope, and what makes or deletes a whole Tenant or Workspace.
use super::*;
use crate::database::{postgres_timestamp, scope};
use aidash_application::{duties::DutyWebhook, tenants::TenantDirectory};
use aidash_domain::{Tenant, TenantId, TenantKind, TenantMembership, ids::IdentityId};

fn decode(row: scope::IdentityTenant, person: IdentityId) -> Result<(Tenant, TenantMembership)> {
	let id = row.id.into();
	Ok((
		Tenant {
			id,
			slug: row.slug.try_into()?,
			label: row.label,
			kind: row.kind.parse()?,
			owner_identity_id: row.owner_identity_id.into(),
			mcp_clients_enabled: row.mcp_clients_enabled,
			separate_image_approver: row.separate_image_approver,
			created_at: row.created_at,
			updated_at: row.updated_at,
		},
		TenantMembership {
			tenant_id: id,
			identity_id: person,
			role: row.role.parse()?,
			joined_at: row.joined_at,
		},
	))
}

/// The webhook Duties of the Workspace in scope.
async fn webhooks(
	tx: &mut Tx,
	tenant_id: TenantId,
	workspace_id: WorkspaceId,
) -> Result<Vec<DutyWebhook>> {
	Ok(Duties::rows(tx, workspace_id.get())
		.await?
		.into_iter()
		.filter(|duty| duty.trigger_kind == "webhook")
		.map(|duty| DutyWebhook {
			tenant_id,
			workspace_id,
			duty_id: duty.id.into(),
		})
		.collect())
}

impl Store {
	/// The Workspaces that `person` may enter now, in all of their Tenants.
	pub(crate) async fn open_workspaces(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> Result<Vec<WorkspaceId>> {
		let mut open = Vec::new();
		for (tenant, _) in self.identity_tenants(outside, person).await? {
			let known = self.tenant_workspaces(outside, tenant.id, person).await?;
			open.extend(
				known
					.into_iter()
					.filter(|(_, is_in)| *is_in)
					.map(|(ws, _)| ws.id),
			);
		}
		Ok(open)
	}

	/// The keys of its webhooks belong to the Tenant, so they do not go with the Workspace's rows.
	async fn retire_webhooks(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		workspace: WorkspaceId,
	) -> app::Result<()> {
		let webhooks = self
			.workspace_tx(outside, workspace, async |tx| {
				webhooks(tx, tenant, workspace).await
			})
			.await?;
		if let Some(keys) = &self.webhook_secrets {
			for webhook in webhooks {
				keys.delete(outside, webhook).await?;
			}
		}
		Ok(())
	}

	/// End what the Runs of a deleted Workspace still have open, and remove its stored objects.
	async fn purge_workspace(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		runs: Vec<TaskRuns>,
	) -> app::Result<()> {
		for run in runs {
			self.revocations.revoke(
				workspace,
				run.id.into(),
				run.execution_generation.try_into()?,
			);
		}
		outside
			.exclusive(async || self.blobs.delete_workspace(workspace).await)
			.await
	}
}

/// Delete one Workspace in its own scope, and the local keys of its webhooks with it.
async fn remove_workspace(
	tx: &mut Tx,
	tenant: TenantId,
	workspace: WorkspaceId,
) -> Result<Vec<TaskRuns>> {
	tenants::enter_workspace(tx, tenant, workspace).await?;
	lock_workspace(tx, workspace).await?;
	let runs = TaskRuns::rows(tx, workspace.get()).await?;
	for webhook in webhooks(tx, tenant, workspace).await? {
		let resource = format!("{}webhooks/{}", identity::LOCAL_CREDENTIAL, webhook.duty_id);
		identity::purge_credential(tx, tenant, &resource).await?;
	}
	Workspaces::rows(tx, workspace.get())
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Workspace".into()))?
		.remove(tx)
		.await?;
	Ok(runs)
}

#[async_trait::async_trait]
impl TenantDirectory for Store {
	async fn identity_tenants(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> app::Result<Vec<(Tenant, TenantMembership)>> {
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				scope::identity_tenants(tx, person.get())
					.await?
					.into_iter()
					.map(|row| decode(row, person))
					.collect::<Result<_>>()
			})
			.await?)
	}

	async fn tenant_workspaces(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> app::Result<Vec<(Workspace, bool)>> {
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				tenants::read_workspaces(tx, person).await
			})
			.await?)
	}

	async fn workspace_tenant(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
	) -> app::Result<Option<TenantId>> {
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				Ok::<_, Error>(
					scope::workspace_tenant(tx, workspace.get())
						.await?
						.map(Into::into),
				)
			})
			.await?)
	}

	async fn invitation_tenant(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> app::Result<Option<TenantId>> {
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				Ok::<_, Error>(
					scope::invitation_tenant(tx, &token_hash)
						.await?
						.map(Into::into),
				)
			})
			.await?)
	}

	async fn create_tenant(
		&self,
		outside: &mut OutsideTx,
		mut tenant: Tenant,
		owner: TenantMembership,
		mut first: Workspace,
	) -> app::Result<(Tenant, Workspace)> {
		if tenant.owner_membership() != owner || first.tenant_id != tenant.id {
			return Err(app::Error::Invalid(
				"A Tenant needs its Owner and a Workspace of its own".into(),
			));
		}
		// What the caller gets back is what the next read finds.
		for at in [
			&mut tenant.created_at,
			&mut tenant.updated_at,
			&mut first.created_at,
			&mut first.updated_at,
		] {
			*at = postgres_timestamp(*at);
		}
		let created = self
			.pool
			.atomic_with(
				outside,
				&DatabaseScope::Tenant(tenant.id.get()),
				async |tx| {
					tenants::tenant_row(&tenant).add(tx).await?;
					tenants::tenant_member_row(&owner).add(tx).await?;
					tenants::enter_workspace(tx, tenant.id, first.id).await?;
					tenants::workspace_row(&first).add(tx).await
				},
			)
			.await;
		if tenant.kind == TenantKind::Personal
			&& created
				.as_ref()
				.is_err_and(|error| error.has_database_code("23505"))
		{
			// The same person signed in twice at once, and the other one was first.
			let person = owner.identity_id;
			let existing = self
				.identity_tenants(outside, person)
				.await?
				.into_iter()
				.map(|(tenant, _)| tenant)
				.find(|t| t.kind == TenantKind::Personal && t.owner_identity_id == person);
			if let Some(existing) = existing {
				let oldest = self
					.tenant_workspaces(outside, existing.id, person)
					.await?
					.into_iter()
					.map(|(workspace, _)| workspace)
					.min_by_key(|workspace| (workspace.created_at, workspace.id));
				if let Some(oldest) = oldest {
					return Ok((existing, oldest));
				}
			}
		}
		created?;
		Ok((tenant, first))
	}

	async fn delete_workspace(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: WorkspaceId,
		person: IdentityId,
	) -> app::Result<()> {
		self.retire_webhooks(outside, tenant, id).await?;
		let runs = self
			.in_tenant(outside, tenant, async |tx| {
				let (state, _) = tenants::load(tx, tenant).await?;
				state.require_workspace_deletion(person, id)?;
				remove_workspace(tx, tenant, id).await
			})
			.await?;
		self.purge_workspace(outside, id, runs).await
	}

	async fn delete_tenant(
		&self,
		outside: &mut OutsideTx,
		id: TenantId,
		person: IdentityId,
	) -> app::Result<()> {
		let state = self
			.in_tenant(outside, id, async |tx| {
				let (state, _) = tenants::load(tx, id).await?;
				state.require_deletion(person)?;
				Ok(state)
			})
			.await?;
		// What other services keep for it goes first, while the rows still say where it is.
		for workspace in state.workspaces.keys() {
			self.retire_webhooks(outside, id, *workspace).await?;
		}
		identity::retire_connections(self, outside, id, person).await?;
		if state.tenant.kind == TenantKind::Personal {
			identity::retire_plan(self, outside, &state.tenant, person).await?;
		}
		let removed = self
			.in_tenant(outside, id, async |tx| {
				let (state, _) = tenants::load(tx, id).await?;
				state.require_deletion(person)?;
				let mut removed = Vec::new();
				for workspace in state.workspaces.keys() {
					removed.push((*workspace, remove_workspace(tx, id, *workspace).await?));
				}
				scope::enter(tx, &DatabaseScope::Tenant(id.get()), None).await?;
				tenants::tenant_row(&state.tenant).remove(tx).await?;
				Ok(removed)
			})
			.await?;
		for (workspace, runs) in removed {
			self.purge_workspace(outside, workspace, runs).await?;
		}
		// The Registry's own files are kept under the Tenant's id.
		let registry = registry::files_of(id);
		outside
			.exclusive(async || self.blobs.delete_workspace(registry).await)
			.await?;
		// Tenant-shared package cache objects live under `package-cache/{sha256(tenant)}/`.
		if let Some(objects) = &self.package_objects {
			outside
				.exclusive(async || objects.delete_tenant(id).await)
				.await?;
		}
		Ok(())
	}
}
