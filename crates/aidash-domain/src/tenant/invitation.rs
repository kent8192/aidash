//! How somebody joins a Shared Tenant, and which of its Workspaces they are let into on the way.
use super::{Tenant, TenantAccess, TenantMembership, TenantRole};
use crate::ids::{IdentityId, InvitationId, TenantId, WorkspaceId};
use crate::text::text_enum;
use crate::workspace::{HistoryDisclosure, Workspace, WorkspaceMembership};
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::BTreeSet;

/// How long an invitation can be accepted.
pub const INVITATION_LIFETIME: Duration = Duration::days(7);

text_enum! {
	/// What an invitation makes of someone. Nobody is invited as an Owner: an Owner gives that role
	/// to a person who is in the Tenant already.
	pub enum InvitedRole {
		Administrator => "admin",
		Member => "member",
	}
}

impl From<InvitedRole> for TenantRole {
	fn from(role: InvitedRole) -> Self {
		match role {
			InvitedRole::Administrator => Self::Administrator,
			InvitedRole::Member => Self::Member,
		}
	}
}

/// One use of one person. The token that finds it is the adapter's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TenantInvitation {
	pub id: InvitationId,
	pub tenant_id: TenantId,
	pub role: InvitedRole,
	/// Workspaces the invitee becomes a Workspace Member of.
	pub workspace_ids: BTreeSet<WorkspaceId>,
	pub invited_by: IdentityId,
	/// What `invited_by` stated. No invitation exists without it.
	pub inviter_disclosure: HistoryDisclosure,
	pub created_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
	/// Set by the one person who used it.
	pub accepted: Option<HistoryDisclosure>,
	pub revoked_at: Option<DateTime<Utc>>,
}

/// The rows that joining makes, stored together with the used invitation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMember {
	pub membership: TenantMembership,
	pub workspaces: Vec<WorkspaceMembership>,
}

impl TenantAccess {
	/// Administrators invite Members. Making someone an Administrator assigns a role, which is an
	/// Owner's.
	fn require_inviting(self, tenant: TenantId, role: InvitedRole) -> Result<()> {
		match role {
			InvitedRole::Administrator => self.require_owner(tenant),
			InvitedRole::Member => self.require_administrator(tenant),
		}
	}
}

impl Tenant {
	/// Invite one person, and let them into `workspaces`. Whoever invites states first that they
	/// know what that discloses.
	pub fn invite(
		&self,
		by: TenantAccess,
		id: InvitationId,
		role: InvitedRole,
		workspaces: &[Workspace],
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<TenantInvitation> {
		by.require_inviting(self.id, role)?;
		by.require_shared()?;
		disclosure.require_from(by.identity_id())?;
		if workspaces.iter().any(|w| w.tenant_id != self.id) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(TenantInvitation {
			id,
			tenant_id: self.id,
			role,
			workspace_ids: workspaces.iter().map(|w| w.id).collect(),
			invited_by: by.identity_id(),
			inviter_disclosure: disclosure,
			created_at: now,
			expires_at: now + INVITATION_LIFETIME,
			accepted: None,
			revoked_at: None,
		})
	}
}

impl TenantInvitation {
	/// Whether somebody can still accept it.
	pub fn require_open(&self, now: DateTime<Utc>) -> Result<()> {
		if self.accepted.is_some() || self.revoked_at.is_some() || now >= self.expires_at {
			return Err(Error::Conflict("the invitation is no longer open".into()));
		}
		Ok(())
	}

	/// Join `tenant`. The invitee is whoever accepts the disclosure.
	///
	/// `inviter` is the current access of whoever invited, and `current` the invitee's row in the
	/// Tenant, if they have one. A named Workspace that is gone since is left out.
	pub fn accept(
		&mut self,
		tenant: &Tenant,
		inviter: Option<TenantAccess>,
		current: Option<&TenantMembership>,
		workspaces: &[Workspace],
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<NewMember> {
		if self.tenant_id != tenant.id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		self.require_open(now)?;
		// Whoever invited may have left or lost the role since; their invitation goes with it.
		let inviter = inviter
			.filter(|inviter| {
				inviter.identity_id() == self.invited_by
					&& inviter.require_inviting(tenant.id, self.role).is_ok()
			})
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))?;
		inviter.require_shared()?;
		if current.is_some() {
			return Err(Error::Conflict("already in this Tenant".into()));
		}
		self.accepted = Some(disclosure);
		let invitee = disclosure.accepted_by();
		Ok(NewMember {
			membership: TenantMembership {
				tenant_id: tenant.id,
				identity_id: invitee,
				role: self.role.into(),
				joined_at: now,
			},
			workspaces: workspaces
				.iter()
				.filter(|w| w.tenant_id == tenant.id && self.workspace_ids.contains(&w.id))
				.map(|w| WorkspaceMembership {
					workspace_id: w.id,
					identity_id: invitee,
					added_by: self.invited_by,
					history_disclosure_accepted: true,
					admin_self_join: false,
					joined_at: now,
				})
				.collect(),
		})
	}

	pub fn revoke(&mut self, by: TenantAccess, now: DateTime<Utc>) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		if self.accepted.is_some() {
			return Err(Error::Conflict("the invitation was already used".into()));
		}
		self.revoked_at.get_or_insert(now);
		Ok(())
	}
}
