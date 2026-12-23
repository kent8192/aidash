//! Provider Credential metadata only; Key Material is never an ORM field.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
#[model(app_label = "identity", table_name = "provider_credentials")]
#[derive(Serialize, Deserialize)]
pub struct ProviderCredential {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[field(field_type = "text")]
	pub base_url: String,
	#[field(field_type = "text")]
	pub secret_resource: String,
	#[field(field_type = "text", null = true)]
	pub pinned_version: Option<String>,
	#[field(field_type = "text")]
	pub fingerprint: String,
	#[field(field_type = "text")]
	pub last4: String,
	/// Unkeyed SHA-256 for the provider key-settings deep link (ADR 0006).
	#[field(field_type = "text", null = true)]
	pub key_digest: Option<String>,
	/// `authorization`, `pasted` or `host_access` (#892).
	#[field(field_type = "text")]
	pub key_origin: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub rotated_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field]
	pub revision: i64,
}
#[model(app_label = "identity", table_name = "provider_credential_bindings")]
#[derive(Serialize, Deserialize)]
pub struct ProviderCredentialBinding {
	#[field(primary_key = true, field_type = "text")]
	pub id: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "provider"],
		db_constraint = "provider_credential_bindings_tenant_target",
		db_index = false,
		null = true
	)]
	pub provider_credential: ForeignKeyField<ProviderCredential>,
	#[field]
	pub revision: i64,
}

/// Local-only admission evidence; never serialized into Run or peer messages.
#[model(app_label = "identity", table_name = "run_provider_credentials")]
#[derive(Serialize, Deserialize)]
pub struct RunProviderCredential {
	#[field(primary_key = true, field_type = "text")]
	pub id: String,
	#[field]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "provider"],
		db_constraint = "run_provider_credentials_tenant_target",
		db_index = false
	)]
	pub provider_credential: ForeignKeyField<ProviderCredential>,
}

/// Durable per-Tenant claim serializing Provider Credential mutations and
/// reconciliation without holding a DB transaction across validator or
/// Secret Store I/O (ADR 0234).
#[model(app_label = "identity", table_name = "provider_credential_claims")]
#[derive(Serialize, Deserialize)]
pub struct ProviderCredentialClaim {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field]
	pub generation: i64,
	#[field(null = true)]
	pub owner_token: Option<Uuid>,
	#[field(null = true)]
	pub lease_until: Option<DateTime<Utc>>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
