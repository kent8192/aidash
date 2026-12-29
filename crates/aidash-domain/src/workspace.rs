//! A Workspace: the only boundary for shared data, access and spending (ADR 0281, ADR 0282).
//!
//! A Personal Workspace belongs to one person for good. A Shared Workspace has one Owner and any
//! number of Members, and everyone in it reads all of it. The kind never changes, so a Personal
//! Workspace can never be opened to someone else.
use crate::ids::{IdentityId, InvitationId, WorkspaceId};
use crate::text::text_enum;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// How long an invitation can be accepted.
pub const INVITATION_LIFETIME: Duration = Duration::days(7);
const MAX_LABEL_CHARS: usize = 100;
const MAX_SLUG_BYTES: usize = 63;

text_enum! {
	pub enum WorkspaceKind {
		/// One person's own. Made on their first sign-in; takes no invitations.
		Personal => "personal",
		/// Made on purpose, joined by invitation.
		Shared => "shared",
	}

	pub enum WorkspaceRole {
		Owner => "owner",
		Member => "member",
	}

}

/// A Workspace's name in a URL: lowercase letters, digits and inner hyphens.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct WorkspaceSlug(String);

impl WorkspaceSlug {
	pub fn parse(slug: impl Into<String>) -> Result<Self> {
		let slug = slug.into();
		let inner = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
		if slug.is_empty()
			|| slug.len() > MAX_SLUG_BYTES
			|| !slug.bytes().all(inner)
			|| slug.starts_with('-')
			|| slug.ends_with('-')
		{
			return Err(Error::Invalid(
				"a Workspace slug has 1 to 63 lowercase letters, digits or inner hyphens".into(),
			));
		}
		Ok(Self(slug))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for WorkspaceSlug {
	type Error = Error;

	fn try_from(slug: String) -> Result<Self> {
		Self::parse(slug)
	}
}

impl From<WorkspaceSlug> for String {
	fn from(slug: WorkspaceSlug) -> Self {
		slug.0
	}
}

fn validate_label(label: &str) -> Result<()> {
	if label.trim().is_empty()
		|| label.chars().count() > MAX_LABEL_CHARS
		|| label.chars().any(char::is_control)
	{
		return Err(Error::Invalid(
			"a Workspace label has 1 to 100 printable characters".into(),
		));
	}
	Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Workspace {
	pub id: WorkspaceId,
	pub slug: WorkspaceSlug,
	pub label: String,
	pub kind: WorkspaceKind,
	pub owner_identity_id: IdentityId,
	/// Whether finished Tasks are turned into Memory notes (ADR 0282).
	pub dreaming_enabled: bool,
	/// What all Runs of the Workspace may spend in a calendar month; `None` sets no limit.
	pub monthly_budget_nanocredits: Option<i64>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Workspace {
	pub fn new(
		id: WorkspaceId,
		kind: WorkspaceKind,
		owner: IdentityId,
		slug: WorkspaceSlug,
		label: impl Into<String>,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let label = label.into();
		validate_label(&label)?;
		Ok(Self {
			id,
			slug,
			label,
			kind,
			owner_identity_id: owner,
			// Members of a Shared Workspace learn from each other only once its Owner says so.
			dreaming_enabled: kind == WorkspaceKind::Personal,
			monthly_budget_nanocredits: None,
			created_at: now,
			updated_at: now,
		})
	}

	/// The Owner's own membership, stored when the Workspace is made.
	pub fn owner_membership(&self) -> Membership {
		Membership {
			workspace_id: self.id,
			identity_id: self.owner_identity_id,
			role: WorkspaceRole::Owner,
			joined_at: self.created_at,
		}
	}

	pub fn rename(&mut self, label: impl Into<String>, now: DateTime<Utc>) -> Result<()> {
		let label = label.into();
		validate_label(&label)?;
		self.label = label;
		self.updated_at = now;
		Ok(())
	}

	pub fn set_dreaming(&mut self, by: Access, enabled: bool, now: DateTime<Utc>) -> Result<()> {
		by.require_owner(self.id)?;
		self.dreaming_enabled = enabled;
		self.updated_at = now;
		Ok(())
	}

	pub fn set_monthly_budget(
		&mut self,
		by: Access,
		nanocredits: Option<i64>,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.require_owner(self.id)?;
		if nanocredits.is_some_and(|limit| limit < 0) {
			return Err(Error::Invalid("a Budget cannot be negative".into()));
		}
		self.monthly_budget_nanocredits = nanocredits;
		self.updated_at = now;
		Ok(())
	}

	/// Invite one person. The Owner states first that they know what joining discloses.
	pub fn invite(
		&self,
		by: Access,
		id: InvitationId,
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<Invitation> {
		by.require_owner(self.id)?;
		self.require_shared("a Personal Workspace takes no invitations")?;
		if disclosure.accepted_by != by.identity_id {
			return Err(Error::Invalid(
				"the Owner who invites must accept the history disclosure".into(),
			));
		}
		Ok(Invitation {
			id,
			workspace_id: self.id,
			invited_by: by.identity_id,
			owner_disclosure: disclosure,
			created_at: now,
			expires_at: now + INVITATION_LIFETIME,
			accepted: None,
			revoked_at: None,
		})
	}

	/// Hand the Workspace to one of its Members. The former Owner stays as a Member.
	pub fn transfer_ownership(
		&mut self,
		by: Access,
		to: &Membership,
		now: DateTime<Utc>,
	) -> Result<OwnershipTransfer> {
		by.require_owner(self.id)?;
		self.require_shared("a Personal Workspace stays with its person")?;
		if to.workspace_id != self.id || to.role != WorkspaceRole::Member {
			return Err(Error::Invalid(
				"only a Member of this Workspace can become its Owner".into(),
			));
		}
		self.owner_identity_id = to.identity_id;
		self.updated_at = now;
		Ok(OwnershipTransfer {
			workspace_id: self.id,
			from: by.identity_id,
			to: to.identity_id,
		})
	}

	fn require_shared(&self, why: &str) -> Result<()> {
		match self.kind {
			WorkspaceKind::Shared => Ok(()),
			WorkspaceKind::Personal => Err(Error::Invalid(why.into())),
		}
	}
}

/// The two memberships an ownership transfer changes, in one transaction with the Workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipTransfer {
	pub workspace_id: WorkspaceId,
	/// Becomes a Member.
	pub from: IdentityId,
	/// Becomes the Owner.
	pub to: IdentityId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Membership {
	pub workspace_id: WorkspaceId,
	pub identity_id: IdentityId,
	pub role: WorkspaceRole,
	pub joined_at: DateTime<Utc>,
}

/// One person's current standing in one Workspace.
///
/// Read it again for each request and after each wait. It has no deserializer, so neither a request
/// body nor a stored row can stand in for a current membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
	workspace_id: WorkspaceId,
	identity_id: IdentityId,
	role: WorkspaceRole,
}

impl Access {
	/// `membership` is the caller's row in `workspace`, or `None` when they have none. A
	/// Workspace someone does not belong to reads as one that does not exist.
	pub fn read(workspace: &Workspace, membership: Option<&Membership>) -> Result<Self> {
		let member = membership
			.filter(|m| m.workspace_id == workspace.id)
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		let owns = member.identity_id == workspace.owner_identity_id;
		// A Personal Workspace has nobody but its Owner, whatever a stray row says.
		if !owns && workspace.kind == WorkspaceKind::Personal {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		Ok(Self {
			workspace_id: workspace.id,
			identity_id: member.identity_id,
			role: if owns {
				WorkspaceRole::Owner
			} else {
				WorkspaceRole::Member
			},
		})
	}

	pub fn workspace_id(self) -> WorkspaceId {
		self.workspace_id
	}

	pub fn identity_id(self) -> IdentityId {
		self.identity_id
	}

	pub fn role(self) -> WorkspaceRole {
		self.role
	}

	pub fn is_owner(self) -> bool {
		self.role == WorkspaceRole::Owner
	}

	/// Membership, connections, credentials, spending limits, Dreaming, advance consent, ownership
	/// and deletion are the Owner's (ADR 0282). Everything else in a Workspace is open to everyone
	/// who is in it.
	pub fn require_owner(self, workspace: WorkspaceId) -> Result<()> {
		self.within(workspace)?;
		if self.is_owner() {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::OwnerOnly))
		}
	}

	/// Access to one Workspace says nothing about another.
	pub fn within(self, workspace: WorkspaceId) -> Result<()> {
		if self.workspace_id == workspace {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		}
	}

	/// Whether this person may answer for a Task that `requester` asked for (ADR 0286).
	pub fn require_requester_or_owner(self, requester: IdentityId) -> Result<()> {
		if self.is_owner() || self.identity_id == requester {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				ForbiddenReason::RequesterOrOwnerOnly,
			))
		}
	}

	/// Whether this person may end `member`'s membership: the Owner anyone's, a Member their own.
	/// The Owner transfers the Workspace before leaving it.
	pub fn require_removal_of(self, member: &Membership) -> Result<()> {
		self.within(member.workspace_id)?;
		if member.role == WorkspaceRole::Owner {
			return Err(Error::Conflict(
				"the Owner transfers the Workspace before leaving it".into(),
			));
		}
		if self.identity_id == member.identity_id {
			return Ok(());
		}
		self.require_owner(member.workspace_id)
	}
}

/// One person's statement that they know what joining discloses: every Task and Artifact of the
/// Workspace becomes readable to the invitee, including those from before they joined.
///
/// Only [`accept`](Self::accept) makes one, so no invitation can leave the notice out.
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
}

/// One use of one person. The token that finds it is the adapter's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Invitation {
	pub id: InvitationId,
	pub workspace_id: WorkspaceId,
	pub invited_by: IdentityId,
	pub owner_disclosure: HistoryDisclosure,
	pub created_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
	/// Set by the one person who used it.
	pub accepted: Option<HistoryDisclosure>,
	pub revoked_at: Option<DateTime<Utc>>,
}

impl Invitation {
	/// Join as a Member. `current` is the invitee's row in `workspace`, if they have one.
	pub fn accept(
		&mut self,
		workspace: &Workspace,
		invitee: IdentityId,
		current: Option<&Membership>,
		disclosure: HistoryDisclosure,
		now: DateTime<Utc>,
	) -> Result<Membership> {
		if self.workspace_id != workspace.id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		workspace.require_shared("a Personal Workspace takes no invitations")?;
		if self.accepted.is_some() || self.revoked_at.is_some() || now >= self.expires_at {
			return Err(Error::Conflict("the invitation is no longer open".into()));
		}
		// Whoever invited may have lost the Workspace since; their invitation goes with it.
		if self.invited_by != workspace.owner_identity_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		if disclosure.accepted_by != invitee {
			return Err(Error::Invalid(
				"the person who joins must accept the history disclosure".into(),
			));
		}
		if current.is_some() {
			return Err(Error::Conflict("already in this Workspace".into()));
		}
		self.accepted = Some(disclosure);
		Ok(Membership {
			workspace_id: workspace.id,
			identity_id: invitee,
			role: WorkspaceRole::Member,
			joined_at: now,
		})
	}

	pub fn revoke(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.require_owner(self.workspace_id)?;
		if self.accepted.is_some() {
			return Err(Error::Conflict("the invitation was already used".into()));
		}
		self.revoked_at.get_or_insert(now);
		Ok(())
	}
}

#[cfg(test)]
mod tests;
