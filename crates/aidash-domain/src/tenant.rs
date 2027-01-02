//! A Tenant: who may use its Registry and its Workspaces, and who pays (ADR 0284, ADR 0285).
//!
//! A Personal Tenant belongs to one person for good. A Shared Tenant has one Owner or more, and any
//! number of Administrators and Members. The kind never changes, so a Personal Tenant can never be
//! opened to someone else. What people see inside a Workspace is decided there
//! ([`crate::workspace::Access`]).
use crate::ids::{IdentityId, TenantId};
use crate::text::{self, slugs, text_enum};
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod invitation;

pub use invitation::{INVITATION_LIFETIME, InvitedRole, NewMember, TenantInvitation};

text_enum! {
	pub enum TenantKind {
		/// One person's own. Made on their first sign-in; takes no invitations.
		Personal => "personal",
		/// Made on purpose, joined by invitation.
		Shared => "shared",
	}

	pub enum TenantRole {
		/// Decides about billing, roles and deletion, and about all that an Administrator does.
		Owner => "owner",
		/// Manages the Tenant Registry, invitations and Workspaces.
		Administrator => "admin",
		Member => "member",
	}
}

impl TenantRole {
	/// Whether it does an Administrator's work. An Owner's does.
	pub fn administrates(self) -> bool {
		match self {
			Self::Owner | Self::Administrator => true,
			Self::Member => false,
		}
	}
}

slugs! {
	/// A Tenant's name in a URL.
	TenantSlug of "Tenant";
}

fn default_mcp_clients_enabled() -> bool {
	true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tenant {
	pub id: TenantId,
	pub slug: TenantSlug,
	pub label: String,
	pub kind: TenantKind,
	/// Who made it, or an Owner who took their place. Always one of its Owners.
	pub owner_identity_id: IdentityId,
	/// Whether members may grant MCP clients access to this Tenant (ADR 0297).
	#[serde(default = "default_mcp_clients_enabled")]
	pub mcp_clients_enabled: bool,
	/// In a Shared Tenant, require an administrator other than the registrant to approve a custom image.
	#[serde(default)]
	pub separate_image_approver: bool,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Tenant {
	pub fn new(
		id: TenantId,
		kind: TenantKind,
		owner: IdentityId,
		slug: TenantSlug,
		label: impl Into<String>,
		now: DateTime<Utc>,
	) -> Result<Self> {
		Ok(Self {
			id,
			slug,
			label: text::label("Tenant", label)?,
			kind,
			owner_identity_id: owner,
			mcp_clients_enabled: true,
			separate_image_approver: false,
			created_at: now,
			updated_at: now,
		})
	}

	/// The first Owner's own membership, stored when the Tenant is made.
	pub fn owner_membership(&self) -> TenantMembership {
		TenantMembership {
			tenant_id: self.id,
			identity_id: self.owner_identity_id,
			role: TenantRole::Owner,
			joined_at: self.created_at,
		}
	}

	pub fn rename(
		&mut self,
		by: TenantAccess,
		label: impl Into<String>,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.id)?;
		self.label = text::label("Tenant", label)?;
		self.updated_at = now;
		Ok(())
	}

	/// Enable or disable MCP client access across a Shared Tenant (ADR 0297).
	pub fn set_mcp_clients_enabled(
		&mut self,
		by: TenantAccess,
		enabled: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.id)?;
		by.require_shared()?;
		if self.mcp_clients_enabled != enabled {
			self.mcp_clients_enabled = enabled;
			self.updated_at = now;
		}
		Ok(())
	}

	/// Require a different administrator to approve custom images registered in a Shared Tenant.
	pub fn set_separate_image_approver(
		&mut self,
		by: TenantAccess,
		enabled: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_owner(self.id)?;
		by.require_shared()?;
		self.separate_image_approver = enabled;
		self.updated_at = now;
		Ok(())
	}

	/// Whether a person's own subscription may pay for Runs here: a ChatGPT plan, or their account
	/// with an External Agent. A Shared Tenant uses the Connections of its Registry and never falls
	/// back to somebody's account (ADR 0285, ADR 0291).
	pub fn require_personal_account(&self) -> Result<()> {
		match self.kind {
			TenantKind::Personal => Ok(()),
			TenantKind::Shared => Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope)),
		}
	}

	/// Give someone another role. `members` are all current rows, read under the Tenant's lock, so
	/// that two Owners cannot step down at once.
	pub fn assign_role(
		&mut self,
		by: TenantAccess,
		members: &[TenantMembership],
		person: IdentityId,
		role: TenantRole,
		now: DateTime<Utc>,
	) -> Result<TenantMembership> {
		by.require_owner(self.id)?;
		by.require_shared()?;
		let mut member = self.member(members, person)?.clone();
		if member.role != role {
			if member.role == TenantRole::Owner {
				self.keep_an_owner_besides(person, members, now)?;
			}
			member.role = role;
		}
		Ok(member)
	}

	/// End someone's membership: their own, a Member's as an Administrator, or anyone's as an
	/// Owner. Their memberships in Workspaces end in the same transaction.
	pub fn remove_member(
		&mut self,
		by: TenantAccess,
		members: &[TenantMembership],
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.within(self.id)?;
		by.require_shared()?;
		let member = self.member(members, person)?;
		if by.identity_id != person {
			match member.role {
				TenantRole::Member => by.require_administrator(self.id)?,
				TenantRole::Owner | TenantRole::Administrator => by.require_owner(self.id)?,
			}
		}
		if member.role == TenantRole::Owner {
			self.keep_an_owner_besides(person, members, now)?;
		}
		Ok(())
	}

	fn member<'a>(
		&self,
		members: &'a [TenantMembership],
		person: IdentityId,
	) -> Result<&'a TenantMembership> {
		members
			.iter()
			.find(|member| member.tenant_id == self.id && member.identity_id == person)
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}

	/// `leaving` stops being an Owner, so another one has to stay.
	fn keep_an_owner_besides(
		&mut self,
		leaving: IdentityId,
		members: &[TenantMembership],
		now: DateTime<Utc>,
	) -> Result<()> {
		let other = members
			.iter()
			.filter(|member| member.tenant_id == self.id && member.role == TenantRole::Owner)
			.map(|member| member.identity_id)
			.find(|owner| *owner != leaving)
			.ok_or_else(|| Error::Conflict("a Tenant keeps at least one Owner".into()))?;
		if self.owner_identity_id == leaving {
			self.owner_identity_id = other;
			self.updated_at = now;
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TenantMembership {
	pub tenant_id: TenantId,
	pub identity_id: IdentityId,
	pub role: TenantRole,
	pub joined_at: DateTime<Utc>,
}

/// One person's current standing in one Tenant.
///
/// Read it again for each request and after each wait. It has no deserializer, so neither a request
/// body nor a stored row can stand in for a current membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantAccess {
	tenant_id: TenantId,
	kind: TenantKind,
	identity_id: IdentityId,
	role: TenantRole,
}

impl TenantAccess {
	/// `membership` is the caller's row in `tenant`, or `None` when they have none. A Tenant that
	/// someone does not belong to reads as one that does not exist.
	pub fn read(tenant: &Tenant, membership: Option<&TenantMembership>) -> Result<Self> {
		let hidden = Error::ForbiddenBecause(ForbiddenReason::NotVisible);
		let Some(member) = membership.filter(|member| member.tenant_id == tenant.id) else {
			return Err(hidden);
		};
		let role = match tenant.kind {
			TenantKind::Shared => member.role,
			// A Personal Tenant has nobody but its Owner, whatever a stray row says.
			TenantKind::Personal if member.identity_id == tenant.owner_identity_id => {
				TenantRole::Owner
			}
			TenantKind::Personal => return Err(hidden),
		};
		Ok(Self {
			tenant_id: tenant.id,
			kind: tenant.kind,
			identity_id: member.identity_id,
			role,
		})
	}

	pub fn tenant_id(self) -> TenantId {
		self.tenant_id
	}

	pub fn kind(self) -> TenantKind {
		self.kind
	}

	pub fn identity_id(self) -> IdentityId {
		self.identity_id
	}

	pub fn role(self) -> TenantRole {
		self.role
	}

	/// Access to one Tenant says nothing about another.
	pub fn within(self, tenant: TenantId) -> Result<()> {
		if self.tenant_id == tenant {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		}
	}

	/// Billing, roles and the deletion of the Tenant are an Owner's (ADR 0285).
	pub fn require_owner(self, tenant: TenantId) -> Result<()> {
		self.within(tenant)?;
		if self.role == TenantRole::Owner {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::OwnerOnly))
		}
	}

	/// The Tenant Registry, the Tenant Configurator, invitations and Workspaces are an
	/// Administrator's or an Owner's (ADR 0285).
	pub fn require_administrator(self, tenant: TenantId) -> Result<()> {
		self.within(tenant)?;
		if self.role.administrates() {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly))
		}
	}

	pub(crate) fn require_shared(self) -> Result<()> {
		match self.kind {
			TenantKind::Shared => Ok(()),
			TenantKind::Personal => Err(Error::Invalid(
				"a Personal Tenant stays with its person and takes nobody else in".into(),
			)),
		}
	}
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
