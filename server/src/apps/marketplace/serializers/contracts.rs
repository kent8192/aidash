//! Immutable distribution and installation contracts.
use crate::registry::EntityRef;
use reinhardt::Validate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, JsonSchema, Validate)]
#[schemars(rename = "MarketplacePublish")]
#[serde(deny_unknown_fields)]
pub struct Publish {
	pub source: EntityRef,
	pub package_id: String,
	pub author: String,
	#[serde(default)]
	pub permissions: Vec<String>,
	#[serde(default)]
	pub dependencies: Vec<EntityRef>,
	/// The digest of the Playbook document the person was shown. A Playbook
	/// publication requires it; every other kind has none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub document_digest: Option<String>,
	pub idempotency_key: Uuid,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema, Validate)]
#[schemars(rename = "MarketplaceAudienceInput")]
#[serde(deny_unknown_fields)]
pub struct AudienceInput {
	pub expected_revision: i64,
	pub tenants: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema, Validate)]
#[schemars(rename = "MarketplaceInstall")]
#[serde(deny_unknown_fields)]
pub struct Install {
	pub digest: String,
	#[serde(default = "crate::domain::empty_object")]
	pub config: Value,
	#[serde(default)]
	pub bindings: Vec<DependencyBinding>,
	/// For each Tenant Secret the package declares, which of the installing
	/// Tenant's Tenant Secrets fills it.
	#[serde(default)]
	pub secrets: std::collections::BTreeMap<String, String>,
	pub idempotency_key: Uuid,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema, Validate)]
#[schemars(rename = "MarketplaceConfigure")]
#[serde(deny_unknown_fields)]
pub struct Configure {
	pub expected_revision: i64,
	pub config: Value,
	#[serde(default)]
	pub bindings: Vec<DependencyBinding>,
	/// For each Tenant Secret the package declares, which of the installing
	/// Tenant's Tenant Secrets fills it.
	#[serde(default)]
	pub secrets: std::collections::BTreeMap<String, String>,
	pub idempotency_key: Uuid,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema, Validate)]
#[schemars(rename = "MarketplaceActivate")]
#[serde(deny_unknown_fields)]
pub struct Activate {
	pub tenant: String,
	pub revision: i64,
	pub expected_activation_revision: i64,
	pub expected_catalog_revision: i64,
	pub enabled: bool,
}

pub use aidash_domain::registry::Projection;

pub use aidash_domain::marketplace::{
	Audience, DependencyBinding, Detail, Installation, InstallationRevision, PublicationPreview,
	Summary,
};
