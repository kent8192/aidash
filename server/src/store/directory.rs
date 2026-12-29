//! Two narrow pre-scope lookups and ordered membership changes.
use super::*;
use crate::database::scope;
use aidash_application::workspaces::{InvitationRecord, WorkspaceDirectory};
use aidash_domain::{
	WorkspaceKind, WorkspaceRole,
	ids::IdentityId,
	workspace::{HistoryDisclosure, Invitation, Membership},
};

fn row(workspace: &Workspace) -> Result<Workspaces> {
	Ok(serde_json::from_value(serde_json::to_value(workspace)?)?)
}
fn member(workspace: &Workspace, membership: &Membership, now: DateTime<Utc>) -> WorkspaceMembers {
	WorkspaceMembers {
		workspace_id: workspace.id.get(),
		identity_id: membership.identity_id.get(),
		role: membership.role.to_string(),
		workspace_kind: workspace.kind.to_string(),
		created_at: crate::database::postgres_timestamp(membership.joined_at),
		updated_at: crate::database::postgres_timestamp(now),
	}
}
fn decode(row: scope::IdentityWorkspace, person: IdentityId) -> Result<(Workspace, Membership)> {
	let id = row.id.into();
	let workspace = Workspace {
		id,
		owner_identity_id: row.owner_identity_id.into(),
		kind: row.kind.parse()?,
		slug: row.slug.try_into()?,
		label: row.label,
		dreaming_enabled: row.dreaming_enabled,
		monthly_budget_nanocredits: row.monthly_budget_nanocredits,
		created_at: row.created_at,
		updated_at: row.updated_at,
	};
	Ok((
		workspace,
		Membership {
			workspace_id: id,
			identity_id: person,
			role: row.role.parse()?,
			joined_at: row.joined_at,
		},
	))
}

#[async_trait::async_trait]
impl WorkspaceDirectory for Store {
	async fn identity_workspaces(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> app::Result<Vec<(Workspace, Membership)>> {
		self.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				scope::identity_workspaces(tx, person.get())
					.await?
					.into_iter()
					.map(|r| decode(r, person))
					.collect()
			})
			.await
			.map_err(Into::into)
	}
	async fn invitation_workspace(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> app::Result<Option<WorkspaceId>> {
		self.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				Ok(scope::invitation_workspace(tx, &token_hash)
					.await?
					.map(Into::into))
			})
			.await
			.map_err(Into::into)
	}
	async fn create(
		&self,
		outside: &mut OutsideTx,
		mut workspace: Workspace,
		owner: Membership,
	) -> app::Result<Workspace> {
		if workspace.owner_membership() != owner {
			return Err(app::Error::Invalid("Workspace requires its Owner".into()));
		}
		workspace.created_at = crate::database::postgres_timestamp(workspace.created_at);
		workspace.updated_at = crate::database::postgres_timestamp(workspace.updated_at);
		let result = self
			.pool
			.atomic_with(outside, &DatabaseScope::of(workspace.id), async |tx| {
				row(&workspace)?.add(tx).await?;
				member(&workspace, &owner, workspace.created_at)
					.add(tx)
					.await?;
				Ok(())
			})
			.await;
		if workspace.kind == WorkspaceKind::Personal
			&& result.as_ref().is_err_and(|e| e.has_database_code("23505"))
			&& let Some((existing, _)) = self
				.identity_workspaces(outside, owner.identity_id)
				.await?
				.into_iter()
				.find(|(w, _)| {
					w.kind == WorkspaceKind::Personal && w.owner_identity_id == owner.identity_id
				}) {
			return Ok(existing);
		}
		result?;
		Ok(workspace)
	}
	async fn delete_owned(
		&self,
		outside: &mut OutsideTx,
		id: WorkspaceId,
		owner: IdentityId,
	) -> app::Result<()> {
		let (workspace, _) = self
			.identity_workspaces(outside, owner)
			.await?
			.into_iter()
			.find(|(w, _)| w.id == id && w.owner_identity_id == owner)
			.ok_or(app::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			))?;
		if let Some(keys) = &self.webhook_secrets {
			let duties = self
				.pool
				.atomic_with(outside, &DatabaseScope::of(id), async |tx| {
					Duties::rows(tx, id.get()).await
				})
				.await?;
			for duty in duties.iter().filter(|d| d.trigger_kind == "webhook") {
				keys.delete(outside, id, duty.id.into()).await?;
			}
		}
		identity::retire_connections(self, outside, id, owner).await?;
		if workspace.kind == WorkspaceKind::Personal {
			identity::retire_plan(self, outside, &workspace, owner).await?;
		}
		let revoked = self
			.pool
			.atomic_with(outside, &DatabaseScope::of(id), async |tx| {
				lock_workspace(tx, id).await?;
				let workspace = Workspaces::rows(tx, id.get())
					.await?
					.pop()
					.ok_or_else(|| Error::NotFound("Workspace".into()))?;
				if workspace.owner_identity_id != owner.get() {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				let runs = TaskRuns::rows(tx, id.get()).await?;
				workspace.remove(tx).await?;
				Ok(runs)
			})
			.await?;
		for run in revoked {
			self.revocations
				.revoke(id, run.id.into(), run.execution_generation.try_into()?);
		}
		outside
			.exclusive(async || self.blobs.delete_workspace(id).await)
			.await
	}
}
pub(super) async fn load(tx: &mut Tx, state: &mut WorkspaceState) -> Result<()> {
	let ws = state.workspace.id;
	state.members.clear();
	for m in WorkspaceMembers::rows(tx, ws.get()).await? {
		let person = m.identity_id.into();
		state.members.insert(
			person,
			Membership {
				workspace_id: ws,
				identity_id: person,
				role: m.role.parse()?,
				joined_at: m.created_at,
			},
		);
	}
	for i in WorkspaceInvitations::rows(tx, ws.get()).await? {
		let invited_by = i.invited_by.into();
		let invitation = Invitation {
			id: i.id.into(),
			workspace_id: ws,
			invited_by,
			owner_disclosure: HistoryDisclosure::accept(
				i.owner_history_disclosure_accepted,
				invited_by,
				i.created_at,
			)?,
			accepted: i
				.accepted_by
				.zip(i.accepted_at)
				.map(|(by, at)| {
					HistoryDisclosure::accept(i.invitee_history_disclosure_accepted, by.into(), at)
				})
				.transpose()?,
			created_at: i.created_at,
			expires_at: i.expires_at,
			revoked_at: i.revoked_at,
		};
		state.invitations.insert(
			invitation.id,
			InvitationRecord {
				invitation,
				invitee_email_or_subject: i.invitee_email_or_subject,
				token_hash: i
					.token_hash
					.try_into()
					.map_err(|_| Error::Internal("invalid invitation digest".into()))?,
			},
		);
	}
	Ok(())
}
pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	now: DateTime<Utc>,
) -> Result<()> {
	let workspace = &state.workspace;
	if workspace != &before.workspace {
		row(workspace)?.put(tx).await?;
	}
	// Demote the outgoing Owner before the partial unique index sees the successor.
	for role in [WorkspaceRole::Member, WorkspaceRole::Owner] {
		for m in state.members.values().filter(|m| m.role == role) {
			let record = member(workspace, m, now);
			match before.members.get(&m.identity_id) {
				None => record.add(tx).await?,
				Some(old) if old != m => record.put(tx).await?,
				_ => {}
			}
		}
	}
	for r in state.invitations.values() {
		let i = &r.invitation;
		let old = before.invitations.get(&i.id);
		if old.is_some_and(|v| v.invitation == i.clone()) {
			continue;
		}
		let record = WorkspaceInvitations {
			id: i.id.get(),
			workspace_id: workspace.id.get(),
			workspace_kind: workspace.kind.to_string(),
			invited_by: i.invited_by.get(),
			invitee_email_or_subject: r.invitee_email_or_subject.clone(),
			token_hash: r.token_hash.to_vec(),
			owner_history_disclosure_accepted: true,
			invitee_history_disclosure_accepted: i.accepted.is_some(),
			accepted_by: i.accepted.map(|v| v.accepted_by().get()),
			accepted_at: i.accepted.map(|v| v.accepted_at()),
			expires_at: i.expires_at,
			revoked_at: i.revoked_at,
			created_at: i.created_at,
			updated_at: now,
		};
		if old.is_none() {
			record.add(tx).await?
		} else {
			record.put(tx).await?
		}
	}
	Ok(())
}
pub(super) async fn remove_members(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
) -> Result<()> {
	for m in before
		.members
		.values()
		.filter(|m| !state.members.contains_key(&m.identity_id))
	{
		member(&before.workspace, m, m.joined_at).remove(tx).await?;
	}
	Ok(())
}
