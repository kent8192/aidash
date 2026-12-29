//! Workspace creation runs under the *new* Workspace id. The two directory lookups
//! are the narrow pre-scope reads from workspaces/0003 (ADR 0281).
use crate::{Error, OutsideTx, Result, coordination::WorkspaceState};
use aidash_domain::{
	Workspace, WorkspaceId, WorkspaceKind, WorkspaceRole,
	ids::{IdentityId, InvitationId},
	workspace::{HistoryDisclosure, Invitation, Membership, WorkspaceSlug},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

#[async_trait]
pub trait WorkspaceDirectory: Send + Sync {
	async fn identity_workspaces(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> Result<Vec<(Workspace, Membership)>>;
	async fn invitation_workspace(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> Result<Option<WorkspaceId>>;
	/// Insert Workspace and Owner together. For a competing first login, return
	/// the existing Personal Workspace under the unique personal-owner index.
	async fn create(
		&self,
		outside: &mut OutsideTx,
		workspace: Workspace,
		owner: Membership,
	) -> Result<Workspace>;
	/// Under the Workspace lock compare the current Owner again, revoke live
	/// access, cascade the owned rows and arrange idempotent removal of all
	/// external credentials, Scratch Space, uploads and stored objects.
	async fn delete_owned(
		&self,
		outside: &mut OutsideTx,
		id: WorkspaceId,
		owner: IdentityId,
	) -> Result<()>;
}

/// Only the authenticated sign-in adapter supplies the Identity.
pub async fn first_login(
	outside: &mut OutsideTx,
	directory: &dyn WorkspaceDirectory,
	person: IdentityId,
	now: DateTime<Utc>,
) -> Result<Workspace> {
	for (workspace, member) in directory.identity_workspaces(outside, person).await? {
		if workspace.kind == WorkspaceKind::Personal
			&& workspace.owner_identity_id == person
			&& member.workspace_id == workspace.id
			&& member.identity_id == person
		{
			return Ok(workspace);
		}
	}
	let id = Uuid::new_v4();
	let workspace = Workspace::new(
		id.into(),
		WorkspaceKind::Personal,
		person,
		WorkspaceSlug::parse(format!("personal-{id}"))?,
		"Personal",
		now,
	)?;
	let owner = workspace.owner_membership();
	let created = directory.create(outside, workspace, owner).await?;
	if created.kind != WorkspaceKind::Personal || created.owner_identity_id != person {
		return Err(Error::Conflict("wrong Personal Workspace".into()));
	}
	Ok(created)
}

pub async fn create_shared(
	outside: &mut OutsideTx,
	directory: &dyn WorkspaceDirectory,
	owner: IdentityId,
	slug: WorkspaceSlug,
	label: String,
	now: DateTime<Utc>,
) -> Result<Workspace> {
	let workspace = Workspace::new(
		Uuid::new_v4().into(),
		WorkspaceKind::Shared,
		owner,
		slug,
		label,
		now,
	)?;
	let member = workspace.owner_membership();
	directory.create(outside, workspace, member).await
}

/// The pre-scope lookup only routes the request. Re-read the invitation,
/// membership and current Owner together under the Workspace lock.
pub async fn join_workspace(
	outside: &mut OutsideTx,
	directory: &dyn WorkspaceDirectory,
	repository: &impl crate::ports::WorkspaceRepository,
	person: IdentityId,
	verified_email_or_subject: &str,
	token: &SecretString,
	history_disclosure_accepted: bool,
) -> Result<WorkspaceId> {
	let workspace = directory
		.invitation_workspace(outside, token_hash(token))
		.await?
		.ok_or_else(|| Error::NotFound("invitation".into()))?;
	repository
		.transact(outside, workspace, |state, now| {
			state.accept_invitation(
				person,
				verified_email_or_subject,
				token,
				history_disclosure_accepted,
				now,
			)?;
			Ok(state.workspace.id)
		})
		.await
}

pub async fn delete_workspace(
	outside: &mut OutsideTx,
	directory: &dyn WorkspaceDirectory,
	person: IdentityId,
	id: WorkspaceId,
) -> Result<()> {
	let (workspace, member) = directory
		.identity_workspaces(outside, person)
		.await?
		.into_iter()
		.find(|(workspace, member)| workspace.id == id && member.identity_id == person)
		.ok_or_else(|| Error::NotFound("Workspace".into()))?;
	aidash_domain::workspace::Access::read(&workspace, Some(&member))?.require_owner(id)?;
	directory.delete_owned(outside, id, person).await
}

/// An invitation is bound to a principal and to a single-use secret.
/// Only the digest is stored. The adapter delivers the secret to its addressee.
#[derive(Clone)]
pub struct InvitationRecord {
	pub invitation: Invitation,
	pub invitee_email_or_subject: String,
	pub token_hash: [u8; 32],
}
pub type Invitations = BTreeMap<InvitationId, InvitationRecord>;

pub fn token_hash(token: &SecretString) -> [u8; 32] {
	Sha256::digest(token.expose_secret().as_bytes()).into()
}

#[derive(Default)]
pub struct Settings {
	pub label: Option<String>,
	/// Absent means unchanged. A present null removes the limit.
	pub monthly_budget_nanocredits: Option<Option<i64>>,
	pub dreaming_enabled: Option<bool>,
}

impl WorkspaceState {
	pub fn change_settings(
		&mut self,
		person: IdentityId,
		change: Settings,
		now: DateTime<Utc>,
	) -> Result<()> {
		let access = self.access(person)?;
		access.require_owner(self.workspace.id)?;
		let mut updated = self.workspace.clone();
		if let Some(label) = change.label {
			updated.rename(label, now)?;
		}
		if let Some(limit) = change.monthly_budget_nanocredits {
			updated.set_monthly_budget(access, limit, now)?;
		}
		if let Some(enabled) = change.dreaming_enabled {
			updated.set_dreaming(access, enabled, now)?;
		}
		if self.workspace.dreaming_enabled && !updated.dreaming_enabled {
			for state in self.tasks.values_mut().filter(|state| {
				!state.task.status.is_open()
					&& state.runs.values().any(|run| {
						run.role_kind == aidash_domain::RunKind::Dreaming && !run.phase.has_ended()
					})
			}) {
				state.end_all(now);
			}
		}
		self.workspace = updated;
		if change.monthly_budget_nanocredits.is_some() {
			for id in self.tasks.keys().copied().collect::<Vec<_>>() {
				self.advance(id, now)?;
			}
		}
		Ok(())
	}

	pub fn invite(
		&mut self,
		owner: IdentityId,
		invitee_email_or_subject: String,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<(InvitationId, SecretString)> {
		if invitee_email_or_subject.trim().is_empty()
			|| invitee_email_or_subject.chars().any(char::is_control)
		{
			return Err(Error::Invalid("an invitation needs a recipient".into()));
		}
		let access = self.access(owner)?;
		let id = InvitationId::from(Uuid::new_v4());
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, owner, now)?;
		let invitation = self.workspace.invite(access, id, disclosure, now)?;
		let token = SecretString::from(Uuid::new_v4().to_string());
		self.invitations.insert(
			id,
			InvitationRecord {
				invitation,
				invitee_email_or_subject,
				token_hash: token_hash(&token),
			},
		);
		Ok((id, token))
	}

	/// The subject or verified email comes from the authenticated session.
	pub fn accept_invitation(
		&mut self,
		person: IdentityId,
		verified_email_or_subject: &str,
		token: &SecretString,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		let hash = token_hash(token);
		let record = self
			.invitations
			.values_mut()
			.find(|row| {
				row.token_hash == hash && row.invitee_email_or_subject == verified_email_or_subject
			})
			.ok_or_else(|| Error::NotFound("invitation".into()))?;
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, person, now)?;
		let member = record.invitation.accept(
			&self.workspace,
			person,
			self.members.get(&person),
			disclosure,
			now,
		)?;
		self.members.insert(person, member);
		Ok(())
	}

	pub fn revoke_invitation(
		&mut self,
		owner: IdentityId,
		id: InvitationId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(owner)?;
		self.invitations
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("invitation".into()))?
			.invitation
			.revoke(by, now)?;
		Ok(())
	}

	pub fn transfer_ownership(
		&mut self,
		owner: IdentityId,
		successor: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let access = self.access(owner)?;
		let member = self
			.members
			.get(&successor)
			.ok_or_else(|| Error::NotFound("member".into()))?;
		let transfer = self.workspace.transfer_ownership(access, member, now)?;
		self.members
			.get_mut(&transfer.from)
			.expect("current Owner")
			.role = WorkspaceRole::Member;
		self.members
			.get_mut(&transfer.to)
			.expect("current Member")
			.role = WorkspaceRole::Owner;
		// A later transfer back must not reactivate old invitations or grants.
		for row in self
			.invitations
			.values_mut()
			.filter(|row| row.invitation.accepted.is_none())
		{
			row.invitation.revoke(access, now)?;
		}
		for grant in &mut self.duties.advance_consents {
			grant.revoke(access, now)?;
		}
		Ok(())
	}

	pub fn remove_member(
		&mut self,
		by: IdentityId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let access = self.access(by)?;
		let member = self
			.members
			.get(&person)
			.ok_or_else(|| Error::NotFound("member".into()))?;
		access.require_removal_of(member)?;
		for state in self
			.tasks
			.values_mut()
			.filter(|state| state.task.requester_identity_id == person)
		{
			if state.task.status.is_open() {
				state.task.stop(access, now)?;
			}
			state.end_all(now);
		}
		for duty in self.duties.duties.values_mut() {
			if duty.requester_removed(member, now) {
				for grant in self
					.duties
					.advance_consents
					.iter_mut()
					.filter(|g| g.duty_id == duty.id)
				{
					grant.revoked_at.get_or_insert(now);
				}
			}
		}
		self.members.remove(&person);
		Ok(())
	}
}

#[cfg(test)]
mod tests;
