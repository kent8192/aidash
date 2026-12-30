//! A Workspace: the boundary of Tasks, files and Memory inside a Tenant (ADR 0284, ADR 0285).
//!
//! In a Personal Tenant only its person is in any of them. In a Shared Tenant a Workspace is open
//! to every Tenant Member, or restricted to those who are in it themselves. Whoever is in a
//! Workspace reads all of it, from before they joined as well.
use crate::egress::AllowedHosts;
use crate::ids::{IdentityId, TenantId, WorkspaceId};
use crate::tenant::{TenantAccess, TenantKind, TenantMembership, TenantRole};
use crate::text::{self, slugs, text_enum};
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

text_enum! {
	/// Who of a Shared Tenant is in a Workspace. In a Personal Tenant either means its person.
	pub enum WorkspaceAccessMode {
		/// Every Tenant Member.
		Open => "open",
		/// Workspace Members alone. An Owner or Administrator who is none sees that the Workspace
		/// exists and how it is set, and nothing that is in it.
		Restricted => "restricted",
	}
}

slugs! {
	/// A Workspace's name in a URL, unique in its Tenant.
	WorkspaceSlug of "Workspace";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Workspace {
	pub id: WorkspaceId,
	pub tenant_id: TenantId,
	pub slug: WorkspaceSlug,
	pub label: String,
	pub access_mode: WorkspaceAccessMode,
	pub created_by: IdentityId,
	/// Whether finished Tasks are turned into Memory notes (ADR 0285).
	pub dreaming_enabled: bool,
	/// Where sandboxed tools and External Agents can connect to.
	#[serde(default)]
	pub network: AllowedHosts,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Workspace {
	/// A Workspace that is open to its Tenant. Its settings are an Administrator's, whether they
	/// are in it or not.
	pub fn new(
		id: WorkspaceId,
		by: TenantAccess,
		slug: WorkspaceSlug,
		label: impl Into<String>,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.require_administrator(by.tenant_id())?;
		Ok(Self {
			id,
			tenant_id: by.tenant_id(),
			slug,
			label: text::label("Workspace", label)?,
			access_mode: WorkspaceAccessMode::Open,
			created_by: by.identity_id(),
			// People of a Shared Tenant learn from each other only once an Administrator says so.
			dreaming_enabled: by.kind() == TenantKind::Personal,
			network: AllowedHosts::default(),
			created_at: now,
			updated_at: now,
		})
	}

	pub fn rename(
		&mut self,
		by: TenantAccess,
		label: impl Into<String>,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.label = text::label("Workspace", label)?;
		self.updated_at = now;
		Ok(())
	}

	/// Open the Workspace to the Tenant, or restrict it to its Workspace Members.
	///
	/// Opening shows all of it to everyone, so whoever does it has to be in it: otherwise an
	/// Administrator could read it without having joined.
	pub fn set_access_mode(
		&mut self,
		by: TenantAccess,
		joined: Option<&WorkspaceMembership>,
		mode: WorkspaceAccessMode,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		if mode == WorkspaceAccessMode::Open {
			Access::read(self, by, joined)?;
		}
		self.access_mode = mode;
		self.updated_at = now;
		Ok(())
	}

	pub fn set_dreaming(
		&mut self,
		by: TenantAccess,
		enabled: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.dreaming_enabled = enabled;
		self.updated_at = now;
		Ok(())
	}

	/// Say which hosts what runs here can connect to. Runs under way follow it as well.
	pub fn set_network(
		&mut self,
		by: TenantAccess,
		network: AllowedHosts,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.network = network.normalized()?;
		self.updated_at = now;
		Ok(())
	}

	/// Let a Tenant Member in. Whoever adds them states first that they know what that discloses.
	pub fn add_member(
		&self,
		by: TenantAccess,
		person: &TenantMembership,
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<WorkspaceMembership> {
		if person.tenant_id != self.tenant_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		self.admit(by, person.identity_id, disclosure, now)
	}

	/// Join as an Administrator, to see what is in the Workspace. The role alone does not show it.
	pub fn join(
		&self,
		by: TenantAccess,
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<WorkspaceMembership> {
		self.admit(by, by.identity_id(), disclosure, now)
	}

	fn admit(
		&self,
		by: TenantAccess,
		person: IdentityId,
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<WorkspaceMembership> {
		by.require_administrator(self.tenant_id)?;
		by.require_shared()?;
		disclosure.require_from(by.identity_id())?;
		Ok(WorkspaceMembership {
			workspace_id: self.id,
			identity_id: person,
			added_by: by.identity_id(),
			history_disclosure_accepted: true,
			// The audit shows who let themselves in, whichever way they asked for it.
			admin_self_join: person == by.identity_id(),
			joined_at: now,
		})
	}

	/// Whether `by` may end `member`'s access: an Administrator anyone's, everyone else their own.
	pub fn require_removal_of(&self, by: TenantAccess, member: &WorkspaceMembership) -> Result<()> {
		by.within(self.tenant_id)?;
		if member.workspace_id != self.id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if by.identity_id() == member.identity_id {
			return Ok(());
		}
		by.require_administrator(self.tenant_id)
	}
}

/// One person's own access to one Workspace. An Open Workspace needs none; a Restricted one lets
/// nobody in without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceMembership {
	pub workspace_id: WorkspaceId,
	pub identity_id: IdentityId,
	pub added_by: IdentityId,
	/// Whether it was made in the knowledge that earlier Tasks and Artifacts become readable.
	pub history_disclosure_accepted: bool,
	/// Whether an Owner or Administrator let themselves in.
	pub admin_self_join: bool,
	pub joined_at: DateTime<Utc>,
}

impl WorkspaceMembership {
	fn admits(&self, person: IdentityId, workspace: WorkspaceId) -> bool {
		self.history_disclosure_accepted
			&& self.identity_id == person
			&& self.workspace_id == workspace
	}
}

/// One person's current access to one Workspace and everything in it.
///
/// Read it again for each request and after each wait. It has no deserializer, so neither a request
/// body nor a stored row can stand in for a current membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
	workspace_id: WorkspaceId,
	tenant: TenantAccess,
}

impl Access {
	/// `joined` is the caller's row in `workspace`, or `None` when they have none. To somebody who
	/// administrates nothing, a Workspace they are not in reads as one that does not exist.
	pub fn read(
		workspace: &Workspace,
		tenant: TenantAccess,
		joined: Option<&WorkspaceMembership>,
	) -> Result<Self> {
		if tenant.tenant_id() != workspace.tenant_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		let is_in = match (tenant.kind(), workspace.access_mode) {
			(TenantKind::Personal, _) | (TenantKind::Shared, WorkspaceAccessMode::Open) => true,
			(TenantKind::Shared, WorkspaceAccessMode::Restricted) => {
				joined.is_some_and(|member| member.admits(tenant.identity_id(), workspace.id))
			}
		};
		if is_in {
			Ok(Self {
				workspace_id: workspace.id,
				tenant,
			})
		} else if tenant.role().administrates() {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		}
	}

	pub fn workspace_id(self) -> WorkspaceId {
		self.workspace_id
	}

	/// What the person may do in the Tenant around it.
	pub fn tenant(self) -> TenantAccess {
		self.tenant
	}

	pub fn identity_id(self) -> IdentityId {
		self.tenant.identity_id()
	}

	pub fn role(self) -> TenantRole {
		self.tenant.role()
	}

	/// Access to one Workspace says nothing about another.
	pub fn within(self, workspace: WorkspaceId) -> Result<()> {
		if self.workspace_id == workspace {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		}
	}

	/// Advance consent and the end of someone else's Duty are an Administrator's who is in the
	/// Workspace (ADR 0290). Everything else in it is open to everyone who is.
	pub fn require_administrator(self, workspace: WorkspaceId) -> Result<()> {
		self.within(workspace)?;
		self.tenant.require_administrator(self.tenant.tenant_id())
	}

	/// Whether this person may answer for a Task that `requester` asked for (ADR 0289).
	pub fn require_requester_or_administrator(self, requester: IdentityId) -> Result<()> {
		if self.role().administrates() || self.identity_id() == requester {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				ForbiddenReason::RequesterOrAdministratorOnly,
			))
		}
	}
}

/// One person's statement that they know what access to a Workspace discloses: every Task and
/// Artifact in it becomes readable, including those from before.
///
/// Only [`accept`](Self::accept) makes one, so no access can be granted with the notice left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HistoryDisclosure {
	accepted_by: IdentityId,
	accepted_at: DateTime<Utc>,
}

impl HistoryDisclosure {
	pub fn accept(accepted: bool, by: IdentityId, now: DateTime<Utc>) -> Result<Self> {
		if !accepted {
			return Err(Error::Invalid(
				"history_disclosure_accepted must be true: earlier Tasks and Artifacts of the \
				 Workspace become readable"
					.into(),
			));
		}
		Ok(Self {
			accepted_by: by,
			accepted_at: now,
		})
	}

	/// The statement a trusted store recorded earlier.
	pub fn recorded(accepted_by: IdentityId, accepted_at: DateTime<Utc>) -> Self {
		Self {
			accepted_by,
			accepted_at,
		}
	}

	pub fn accepted_by(self) -> IdentityId {
		self.accepted_by
	}

	pub fn accepted_at(self) -> DateTime<Utc> {
		self.accepted_at
	}

	/// Nobody states it for someone else.
	pub(crate) fn require_from(self, person: IdentityId) -> Result<()> {
		if self.accepted_by == person {
			Ok(())
		} else {
			Err(Error::Invalid(
				"whoever grants the access must accept the history disclosure".into(),
			))
		}
	}
}

#[cfg(test)]
mod tests;
