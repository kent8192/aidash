//! Tenants, Workspaces and current access for the unit tests of this crate.
use super::{Tenant, TenantAccess, TenantKind, TenantMembership, TenantRole, TenantSlug};
use crate::ids::IdentityId;
use crate::workspace::{Workspace, WorkspaceSlug};
use chrono::DateTime;
use uuid::Uuid;

pub(crate) const fn person(id: u128) -> IdentityId {
	IdentityId::new(Uuid::from_u128(id))
}

pub(crate) fn tenant(id: u128, kind: TenantKind, owner: IdentityId) -> Tenant {
	Tenant::new(
		Uuid::from_u128(id).into(),
		kind,
		owner,
		TenantSlug::parse("example").unwrap(),
		"Example",
		DateTime::UNIX_EPOCH,
	)
	.unwrap()
}

pub(crate) fn membership(
	tenant: &Tenant,
	identity_id: IdentityId,
	role: TenantRole,
) -> TenantMembership {
	TenantMembership {
		identity_id,
		role,
		..tenant.owner_membership()
	}
}

pub(crate) fn access(tenant: &Tenant, identity_id: IdentityId, role: TenantRole) -> TenantAccess {
	TenantAccess::read(tenant, Some(&membership(tenant, identity_id, role))).unwrap()
}

/// The access of whoever made `tenant`.
pub(crate) fn owner_of(tenant: &Tenant) -> TenantAccess {
	access(tenant, tenant.owner_identity_id, TenantRole::Owner)
}

/// An Open Workspace of `tenant`.
pub(crate) fn workspace(id: u128, tenant: &Tenant) -> Workspace {
	Workspace::new(
		Uuid::from_u128(id).into(),
		owner_of(tenant),
		WorkspaceSlug::parse("example").unwrap(),
		"Example",
		DateTime::UNIX_EPOCH,
	)
	.unwrap()
}
