// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Whose library holds a plugin, and which Deployment may download from it.
use aidash_domain::TenantId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub(crate) enum LibraryOwner {
	Account(Uuid),
	/// Every Workspace of the Tenant installs from this library. Two Deployments may use the
	/// same Tenant ID, so the Deployment is part of the owner.
	Tenant {
		deployment_id: String,
		tenant_id: TenantId,
	},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Entitlement {
	pub plugin_id: Uuid,
	pub owner: LibraryOwner,
	pub expires_at: Option<DateTime<Utc>>,
	pub billing_event_id: Option<String>,
}

impl Entitlement {
	pub fn active_at(&self, now: DateTime<Utc>) -> bool {
		self.expires_at.is_none_or(|expires| expires > now)
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Connection {
	pub id: Uuid,
	pub account_id: Uuid,
	pub deployment_id: String,
	/// An account connection can use a Tenant library only when bound to that Tenant.
	pub tenant_id: Option<TenantId>,
	pub credential_digest: String,
	pub revoked: bool,
}
