//! A Tenant: its people, its Workspaces, what they spend and its Registry (ADR 0284, ADR 0285).
//!
//! What a change takes from somebody is gone at once, because every request and every Run reads its
//! standing again. What was still going on under it in a Workspace is ended there
//! ([`change_tenant`]).
use crate::{
	Error, OutsideTx, Result,
	coordination::Spending,
	ports::{TenantRepository, WorkspaceRepository},
	registry::Registry,
};
use aidash_domain::{
	ForbiddenReason, Tenant, TenantAccess, TenantId, TenantInvitation, TenantKind,
	TenantMembership, TenantRole, TenantSlug, Workspace, WorkspaceAccessMode, WorkspaceId,
	WorkspaceMembership, WorkspaceSlug,
	budgets::BudgetMonth,
	egress::AllowedHosts,
	external_agent::IsolationFacts,
	ids::{IdentityId, InvitationId},
	offering::Offering,
	tenant::InvitedRole,
	workspace::HistoryDisclosure,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The narrow reads that come before any scope, and the changes that reach over several of them.
#[async_trait]
pub trait TenantDirectory: Send + Sync {
	async fn identity_tenants(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> Result<Vec<(Tenant, TenantMembership)>>;
	/// The Workspaces that `person` may know of, and whether each is open to them. An
	/// administrator also knows of those that they have not joined.
	async fn tenant_workspaces(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<Vec<(Workspace, bool)>>;
	async fn workspace_tenant(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
	) -> Result<Option<TenantId>>;
	async fn invitation_tenant(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> Result<Option<TenantId>>;
	/// Insert the Tenant, its Owner and its first Workspace together. For a competing first login,
	/// return the existing Personal Tenant under the unique personal-owner index, with its oldest
	/// Workspace.
	async fn create_tenant(
		&self,
		outside: &mut OutsideTx,
		tenant: Tenant,
		owner: TenantMembership,
		first: Workspace,
	) -> Result<(Tenant, Workspace)>;
	/// Under the Tenant's lock ask [`TenantState::require_workspace_deletion`] again. Then revoke
	/// live access, cascade the owned rows and arrange idempotent removal of Scratch Space, uploads
	/// and stored objects.
	async fn delete_workspace(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: WorkspaceId,
		person: IdentityId,
	) -> Result<()>;
	/// The same with [`TenantState::require_deletion`], for all of its Workspaces and the external
	/// credentials of its Registry.
	async fn delete_tenant(
		&self,
		outside: &mut OutsideTx,
		id: TenantId,
		person: IdentityId,
	) -> Result<()>;
}

/// An invitation serves whoever has its single-use token first. Only the digest is stored.
#[derive(Debug, Clone)]
pub struct InvitationRecord {
	pub invitation: TenantInvitation,
	pub token_hash: [u8; 32],
}

pub fn token_hash(token: &SecretString) -> [u8; 32] {
	Sha256::digest(token.expose_secret().as_bytes()).into()
}

/// One locked Tenant. The rows of a Workspace stay out: it can add some, and change none.
#[derive(Clone)]
pub struct TenantState {
	pub registry_proposals: BTreeMap<Uuid, crate::coordination::improvements::Revision>,
	pub tenant: Tenant,
	pub members: BTreeMap<IdentityId, TenantMembership>,
	pub invitations: BTreeMap<InvitationId, InvitationRecord>,
	/// What each Workspace is called and how it is set. A new one is stored with the change.
	pub workspaces: BTreeMap<WorkspaceId, Workspace>,
	/// Who joins a Workspace with this change. Stored with it, each in the scope of its Workspace.
	pub joined: Vec<WorkspaceMembership>,
	pub registry: Registry,
	pub offering: Offering,
	pub isolation: IsolationFacts,
	/// What all Workspaces and the Tenant Configurator spent this month.
	pub spending: Spending,
	/// Audit events appended during this Tenant transaction, persisted before entering Workspace scopes.
	pub audit: Vec<aidash_domain::AuditEvent>,
	/// Current stored image + checkpoint bytes counted against Tenant storage quota (`IM47`, `IM48`).
	pub storage_used_bytes: u64,
}

/// A change of the Tenant's own settings. Absent means unchanged.
#[derive(Debug, Clone, Default)]
pub struct TenantSettings {
	pub label: Option<String>,
	pub mcp_clients_enabled: Option<bool>,
	pub separate_image_approver: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct NewTenant {
	pub label: String,
	pub slug: Option<TenantSlug>,
}

#[derive(Debug, Clone)]
pub struct NewWorkspace {
	pub label: String,
	/// Made from the label if nobody chose one.
	pub slug: Option<WorkspaceSlug>,
	pub access_mode: WorkspaceAccessMode,
	/// `None` leaves it as the kind of the Tenant sets it.
	pub dreaming_enabled: Option<bool>,
	/// `None` lets it connect to every public host.
	pub network: Option<AllowedHosts>,
	/// Who can read a Restricted Workspace beside whoever creates it.
	pub member_ids: BTreeSet<IdentityId>,
	/// That everyone in it will read all of it. There is nothing in it yet, so clients need not ask.
	pub history_disclosure_accepted: bool,
}

/// What somebody with the token sees before they accept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvitationPreview {
	pub tenant_id: TenantId,
	pub tenant_label: String,
	pub invited_by: IdentityId,
	pub role: InvitedRole,
	pub workspace_labels: Vec<String>,
	pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UsageSummary {
	/// Reads `YYYY-MM`.
	pub month: String,
	#[serde(flatten)]
	pub spending: Spending,
	#[serde(default)]
	pub stored_bytes: u64,
}

fn no_invitation() -> Error {
	Error::NotFound("invitation".into())
}

impl TenantState {
	/// A new Tenant, whose only person is its Owner.
	pub fn new(tenant: Tenant) -> Self {
		let owner = tenant.owner_membership();
		Self {
			tenant,
			registry_proposals: Default::default(),
			members: BTreeMap::from([(owner.identity_id, owner)]),
			invitations: BTreeMap::new(),
			workspaces: BTreeMap::new(),
			joined: Vec::new(),
			registry: Registry::default(),
			offering: Offering::default(),
			isolation: IsolationFacts::default(),
			spending: Spending::default(),
			audit: Vec::new(),
			storage_used_bytes: 0,
		}
	}

	pub fn audit(&mut self, event: aidash_domain::AuditEvent) {
		self.audit.push(event);
	}

	pub fn access(&self, person: IdentityId) -> Result<TenantAccess> {
		let member = self.members.get(&person);
		Ok(TenantAccess::read(
			&self.tenant,
			member.filter(|m| m.identity_id == person),
		)?)
	}

	pub fn workspace(&self, id: WorkspaceId) -> Result<&Workspace> {
		self.workspaces
			.get(&id)
			.filter(|workspace| workspace.id == id && workspace.tenant_id == self.tenant.id)
			.ok_or_else(|| Error::NotFound("Workspace".into()))
	}

	pub fn usage_summary(&self, now: DateTime<Utc>) -> UsageSummary {
		UsageSummary {
			month: BudgetMonth::of(now).to_string(),
			spending: self.spending,
			stored_bytes: self.storage_used_bytes,
		}
	}

	pub fn change_settings(
		&mut self,
		person: IdentityId,
		change: TenantSettings,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let mut updated = self.tenant.clone();
		if let Some(label) = change.label {
			updated.rename(by, label, now)?;
		}
		if let Some(enabled) = change.mcp_clients_enabled {
			updated.set_mcp_clients_enabled(by, enabled, now)?;
		}
		if let Some(separate) = change.separate_image_approver {
			updated.set_separate_image_approver(by, separate, now)?;
		}
		self.tenant = updated;
		Ok(())
	}

	pub fn create_workspace(
		&mut self,
		person: IdentityId,
		new: NewWorkspace,
		now: DateTime<Utc>,
	) -> Result<Workspace> {
		let by = self.access(person)?;
		let slug = match new.slug {
			Some(slug) if self.workspaces.values().any(|w| w.slug == slug) => {
				return Err(Error::Conflict(
					"The Tenant has a Workspace of this slug".into(),
				));
			}
			Some(slug) => slug,
			None => self.free_slug(&new.label)?,
		};
		let mut workspace = Workspace::new(Uuid::new_v4().into(), by, slug, new.label, now)?;
		if let Some(enabled) = new.dreaming_enabled {
			workspace.set_dreaming(by, enabled, now)?;
		}
		if let Some(network) = new.network {
			workspace.set_network(by, network, now)?;
		}
		let is_restricted = new.access_mode == WorkspaceAccessMode::Restricted;
		if is_restricted || !new.member_ids.is_empty() {
			// Only a Shared Tenant has somebody to keep out or to let in.
			let disclosure =
				HistoryDisclosure::accept(new.history_disclosure_accepted, person, now)?;
			let creator = workspace.join(by, disclosure, now)?;
			workspace.set_access_mode(by, Some(&creator), new.access_mode, now)?;
			self.joined.push(creator);
			for id in new.member_ids.into_iter().filter(|id| *id != person) {
				let member = self
					.members
					.get(&id)
					.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
				let added = workspace.add_member(by, member, disclosure, now)?;
				self.joined.push(added);
			}
		}
		self.workspaces.insert(workspace.id, workspace.clone());
		Ok(workspace)
	}

	fn free_slug(&self, label: &str) -> Result<WorkspaceSlug> {
		let base = slug_of(label, "workspace");
		let mut slug = WorkspaceSlug::parse(base.as_str())?;
		for number in 2.. {
			if !self.workspaces.values().any(|w| w.slug == slug) {
				break;
			}
			slug = WorkspaceSlug::parse(format!("{base}-{number}"))?;
		}
		Ok(slug)
	}

	/// Invite whoever gets the token. The caller hands it over; it is not stored.
	pub fn invite(
		&mut self,
		person: IdentityId,
		role: InvitedRole,
		workspaces: &BTreeSet<WorkspaceId>,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<(InvitationId, SecretString)> {
		let by = self.access(person)?;
		let workspaces = workspaces
			.iter()
			.map(|id| self.workspace(*id).cloned())
			.collect::<Result<Vec<_>>>()?;
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, person, now)?;
		let id = InvitationId::from(Uuid::new_v4());
		let invitation = self
			.tenant
			.invite(by, id, role, &workspaces, disclosure, now)?;
		let token = SecretString::from(Uuid::new_v4().to_string());
		self.invitations.insert(
			id,
			InvitationRecord {
				invitation,
				token_hash: token_hash(&token),
			},
		);
		Ok((id, token))
	}

	pub fn preview_invitation(
		&self,
		token: &SecretString,
		now: DateTime<Utc>,
	) -> Result<InvitationPreview> {
		let hash = token_hash(token);
		let invitation = self
			.invitations
			.values()
			.find(|record| record.token_hash == hash)
			.map(|record| &record.invitation)
			.ok_or_else(no_invitation)?;
		invitation.require_open(now)?;
		Ok(InvitationPreview {
			tenant_id: self.tenant.id,
			tenant_label: self.tenant.label.clone(),
			invited_by: invitation.invited_by,
			role: invitation.role,
			workspace_labels: invitation
				.workspace_ids
				.iter()
				.filter_map(|id| self.workspaces.get(id))
				.map(|workspace| workspace.label.clone())
				.collect(),
			expires_at: invitation.expires_at,
		})
	}

	/// Join the Tenant and the Workspaces that the invitation names. Returns the Workspace to begin
	/// in: one of those, or the oldest that is open to everyone.
	pub fn accept_invitation(
		&mut self,
		person: IdentityId,
		token: &SecretString,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<Option<WorkspaceId>> {
		let hash = token_hash(token);
		let invited_by = self
			.invitations
			.values()
			.find(|record| record.token_hash == hash)
			.map(|record| record.invitation.invited_by)
			.ok_or_else(no_invitation)?;
		let inviter = self.access(invited_by).ok();
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, person, now)?;
		let workspaces: Vec<_> = self.workspaces.values().cloned().collect();
		let joined = self
			.invitations
			.values_mut()
			.find(|record| record.token_hash == hash)
			.expect("just found the invitation")
			.invitation
			.accept(
				&self.tenant,
				inviter,
				self.members.get(&person),
				&workspaces,
				disclosure,
				now,
			)?;
		let is_named = |id| joined.workspaces.iter().any(|m| m.workspace_id == id);
		let first = workspaces
			.iter()
			.filter(|w| is_named(w.id) || w.access_mode == WorkspaceAccessMode::Open)
			.min_by_key(|w| (!is_named(w.id), w.created_at, w.id))
			.map(|w| w.id);
		self.members.insert(person, joined.membership);
		self.joined.extend(joined.workspaces);
		Ok(first)
	}

	pub fn revoke_invitation(
		&mut self,
		person: IdentityId,
		id: InvitationId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		self.invitations
			.get_mut(&id)
			.ok_or_else(no_invitation)?
			.invitation
			.revoke(by, now)?;
		Ok(())
	}

	pub fn assign_role(
		&mut self,
		by: IdentityId,
		person: IdentityId,
		role: TenantRole,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(by)?;
		let members: Vec<_> = self.members.values().cloned().collect();
		let member = self.tenant.assign_role(by, &members, person, role, now)?;
		self.members.insert(person, member);
		self.withdraw_invitations(now);
		Ok(())
	}

	pub fn remove_member(
		&mut self,
		by: IdentityId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(by)?;
		let members: Vec<_> = self.members.values().cloned().collect();
		self.tenant.remove_member(by, &members, person, now)?;
		self.members.remove(&person);
		self.withdraw_invitations(now);
		Ok(())
	}

	/// An invitation goes with the role that allowed it. Otherwise it would come back with the role.
	fn withdraw_invitations(&mut self, now: DateTime<Utc>) {
		for InvitationRecord { invitation, .. } in self.invitations.values_mut() {
			let role = self.members.get(&invitation.invited_by).map(|m| m.role);
			let stands = role.is_some_and(|role| match invitation.role {
				InvitedRole::Administrator => role == TenantRole::Owner,
				InvitedRole::Member => role.administrates(),
			});
			if !stands && invitation.accepted.is_none() {
				invitation.revoked_at.get_or_insert(now);
			}
		}
	}

	/// Whether `person` may delete a Workspace with all that is in it.
	pub fn require_workspace_deletion(&self, person: IdentityId, id: WorkspaceId) -> Result<()> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		self.workspace(id)?;
		if self.tenant.kind == TenantKind::Personal && self.workspaces.len() == 1 {
			return Err(Error::Conflict(
				"A Personal Tenant keeps at least one Workspace".into(),
			));
		}
		Ok(())
	}

	/// Whether `person` may delete the Tenant with all of its Workspaces.
	pub fn require_deletion(&self, person: IdentityId) -> Result<()> {
		self.access(person)?.require_owner(self.tenant.id)?;
		match self.tenant.kind {
			TenantKind::Shared => Ok(()),
			TenantKind::Personal => Err(Error::Conflict(
				"A Personal Tenant stays with its person".into(),
			)),
		}
	}
}

/// What a label looks like in a URL. `fallback` stands in for one without a Latin letter or digit.
fn slug_of(label: &str, fallback: &str) -> String {
	let words: Vec<String> = label
		.to_ascii_lowercase()
		.split(|c: char| !c.is_ascii_alphanumeric())
		.filter(|word| !word.is_empty())
		.map(str::to_owned)
		.collect();
	let mut slug = words.join("-");
	slug.truncate(48);
	let slug = slug.trim_end_matches('-');
	if slug.is_empty() { fallback } else { slug }.to_owned()
}

fn found(
	kind: TenantKind,
	owner: IdentityId,
	new: NewTenant,
	now: DateTime<Utc>,
) -> Result<(Tenant, Workspace)> {
	let id = Uuid::new_v4();
	let slug = match new.slug {
		Some(slug) => slug,
		// Slugs of Tenants are unique in the whole deployment, whose Tenants nobody can list.
		None => TenantSlug::parse(format!(
			"{}-{}",
			slug_of(&new.label, "tenant"),
			&id.simple().to_string()[..8]
		))?,
	};
	let tenant = Tenant::new(id.into(), kind, owner, slug, new.label, now)?;
	let by = TenantAccess::read(&tenant, Some(&tenant.owner_membership()))?;
	let first = Workspace::new(
		Uuid::new_v4().into(),
		by,
		WorkspaceSlug::parse("general")?,
		"General",
		now,
	)?;
	Ok((tenant, first))
}

/// The person's own Tenant and its oldest Workspace. Only the authenticated sign-in adapter
/// supplies the Identity.
pub async fn first_login(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	person: IdentityId,
	now: DateTime<Utc>,
) -> Result<(Tenant, Workspace)> {
	let own = directory
		.identity_tenants(outside, person)
		.await?
		.into_iter()
		.map(|(tenant, _)| tenant)
		.find(|tenant| tenant.kind == TenantKind::Personal && tenant.owner_identity_id == person);
	if let Some(tenant) = own {
		let oldest = directory
			.tenant_workspaces(outside, tenant.id, person)
			.await?
			.into_iter()
			.map(|(workspace, _)| workspace)
			.min_by_key(|workspace| (workspace.created_at, workspace.id))
			.ok_or_else(|| Error::Internal("a Personal Tenant without a Workspace".into()))?;
		return Ok((tenant, oldest));
	}
	let new = NewTenant {
		label: "Personal".into(),
		slug: None,
	};
	let (tenant, first) = found(TenantKind::Personal, person, new, now)?;
	let owner = tenant.owner_membership();
	let (tenant, first) = directory
		.create_tenant(outside, tenant, owner, first)
		.await?;
	if tenant.kind != TenantKind::Personal || tenant.owner_identity_id != person {
		return Err(Error::Conflict("wrong Personal Tenant".into()));
	}
	Ok((tenant, first))
}

/// A Shared Tenant with one Workspace that is open to everyone who joins.
pub async fn create_shared(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	owner: IdentityId,
	new: NewTenant,
	now: DateTime<Utc>,
) -> Result<(Tenant, Workspace)> {
	let (tenant, first) = found(TenantKind::Shared, owner, new, now)?;
	let member = tenant.owner_membership();
	directory
		.create_tenant(outside, tenant, member, first)
		.await
}

pub async fn preview_invitation(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	repository: &impl TenantRepository,
	token: &SecretString,
) -> Result<InvitationPreview> {
	let tenant = directory
		.invitation_tenant(outside, token_hash(token))
		.await?
		.ok_or_else(no_invitation)?;
	repository
		.read_tenant(outside, tenant, |state, now| {
			state.preview_invitation(token, now)
		})
		.await
}

/// The lookup before any scope only routes the request. The invitation and the standing of whoever
/// invited are read under the Tenant's lock.
pub async fn accept_invitation(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	repository: &impl TenantRepository,
	person: IdentityId,
	token: &SecretString,
	history_disclosure_accepted: bool,
) -> Result<(TenantId, Option<WorkspaceId>)> {
	let tenant = directory
		.invitation_tenant(outside, token_hash(token))
		.await?
		.ok_or_else(no_invitation)?;
	let first = repository
		.transact_tenant(outside, tenant, |state, now| {
			state.accept_invitation(person, token, history_disclosure_accepted, now)
		})
		.await?;
	Ok((tenant, first))
}

/// Change a Tenant and then end in each of its Workspaces what has lost its ground with that: the
/// Tasks and Duties of somebody who left, and calls that wait for a revoked Connection. That may be
/// repeated ([`WorkspaceState::apply_tenant_changes`]).
///
/// [`WorkspaceState::apply_tenant_changes`]: crate::coordination::WorkspaceState::apply_tenant_changes
pub async fn change_tenant<T: Send + 'static>(
	outside: &mut OutsideTx,
	repository: &(impl TenantRepository + WorkspaceRepository),
	tenant: TenantId,
	change: impl for<'a> FnOnce(&'a mut TenantState, DateTime<Utc>) -> Result<T> + Send,
) -> Result<T> {
	let (result, workspaces) = repository
		.transact_tenant(outside, tenant, |state, now| {
			let result = change(state, now)?;
			Ok((result, state.workspaces.keys().copied().collect::<Vec<_>>()))
		})
		.await?;
	settle_workspaces(outside, repository, workspaces).await?;
	Ok(result)
}

/// The second half of [`change_tenant`].
pub(crate) async fn settle_workspaces(
	outside: &mut OutsideTx,
	repository: &impl WorkspaceRepository,
	workspaces: Vec<WorkspaceId>,
) -> Result<()> {
	for workspace in workspaces {
		repository
			.transact(outside, workspace, |state, now| {
				state.apply_tenant_changes(now)
			})
			.await?;
	}
	Ok(())
}

pub async fn delete_workspace(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	repository: &impl TenantRepository,
	person: IdentityId,
	id: WorkspaceId,
) -> Result<()> {
	let tenant = directory
		.workspace_tenant(outside, id)
		.await?
		.ok_or_else(|| Error::NotFound("Workspace".into()))?;
	repository
		.read_tenant(outside, tenant, |state, _| {
			state.require_workspace_deletion(person, id)
		})
		.await?;
	directory
		.delete_workspace(outside, tenant, id, person)
		.await
}

pub async fn delete_tenant(
	outside: &mut OutsideTx,
	directory: &dyn TenantDirectory,
	repository: &impl TenantRepository,
	person: IdentityId,
	id: TenantId,
) -> Result<()> {
	repository
		.read_tenant(outside, id, |state, _| state.require_deletion(person))
		.await?;
	directory.delete_tenant(outside, id, person).await
}

#[cfg(test)]
mod tests;
