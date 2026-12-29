use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "identity", table_name = "identities")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Identities {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub issuer: String,
	#[field(field_type = "text")]
	pub subject: String,
	#[field(field_type = "text", null = true)]
	pub verified_email: Option<String>,
	#[field(field_type = "text", null = true)]
	pub display_name: Option<String>,
	#[field(null = true)]
	pub valid_since: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub last_valid_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub disabled_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(Identities, id: field_id);
impl Identities {
	pub async fn rows(tx: &mut AtomicTransaction) -> Result<Vec<Self>> {
		Ok(Self::objects().all().all_with_executor(tx).await?)
	}
}

#[model(app_label = "identity", table_name = "oidc_exchanges")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OidcExchanges {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub state_hash: Vec<u8>,
	#[field]
	pub browser_hash: Vec<u8>,
	#[field(field_type = "text")]
	pub issuer: String,
	#[field(field_type = "text")]
	pub nonce: String,
	#[field(field_type = "text")]
	pub pkce_verifier: String,
	#[field(field_type = "text")]
	pub callback_uri: String,
	#[field(field_type = "text")]
	pub return_to: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub consumed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub identity_id: Option<Uuid>,
	#[field(null = true)]
	pub auth_time: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub provider_session: Option<String>,
	#[field(null = true)]
	pub session_token_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub csrf_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub session_expires_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub session_last_seen_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub session_ended_at: Option<DateTime<Utc>>,
}
write_row!(OidcExchanges, id: field_id);
impl OidcExchanges {
	pub async fn rows(tx: &mut AtomicTransaction) -> Result<Vec<Self>> {
		Ok(Self::objects().all().all_with_executor(tx).await?)
	}
}

#[model(app_label = "identity", table_name = "credential_store_keys")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialStoreKeys {
	#[field(primary_key = true, field_type = "text")]
	pub key_id: String,
	#[field]
	pub check_nonce: Vec<u8>,
	#[field]
	pub check_ciphertext: Vec<u8>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(CredentialStoreKeys, key_id: field_key_id);
impl CredentialStoreKeys {
	pub async fn rows(tx: &mut AtomicTransaction) -> Result<Vec<Self>> {
		Ok(Self::objects().all().all_with_executor(tx).await?)
	}
}

#[model(app_label = "identity", table_name = "credential_store_resources")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialStoreResources {
	#[field(primary_key = true, field_type = "text")]
	pub resource: String,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub next_version: i64,
	#[field(null = true)]
	pub secret_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub name: Option<String>,
	#[field(null = true)]
	pub hosts: Option<Vec<String>>,
	#[field(field_type = "text", null = true)]
	pub fingerprint: Option<String>,
	#[field(field_type = "text", null = true)]
	pub last4: Option<String>,
	#[field(field_type = "text", null = true)]
	pub pinned_version: Option<String>,
	#[field]
	pub revision: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub retired_at: Option<DateTime<Utc>>,
}
write_row!(CredentialStoreResources, resource: field_resource);
workspace_rows!(CredentialStoreResources, field_workspace_id);

#[model(app_label = "identity", table_name = "credential_store_versions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialStoreVersions {
	#[field(primary_key = true, field_type = "text")]
	pub resource: String,
	#[field(primary_key = true)]
	pub version: i64,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub key_id: String,
	#[field(field_type = "text")]
	pub algorithm: String,
	#[field]
	pub nonce: Vec<u8>,
	#[field]
	pub ciphertext: Vec<u8>,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub disabled_at: Option<DateTime<Utc>>,
}
write_row!(CredentialStoreVersions, resource: field_resource, version: field_version);
workspace_rows!(CredentialStoreVersions, field_workspace_id);

#[model(app_label = "identity", table_name = "plan_connections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlanConnections {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub workspace_kind: String,
	#[field]
	pub owner_identity_id: Uuid,
	#[field(field_type = "text")]
	pub provider: String,
	#[field(field_type = "text")]
	pub account: String,
	#[field(field_type = "text")]
	pub client_id: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text")]
	pub secret_resource: String,
	#[field(field_type = "text", null = true)]
	pub pinned_version: Option<String>,
	#[field]
	pub access_expires_at: DateTime<Utc>,
	#[field]
	pub refresh_expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub earliest_refresh_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub refreshed_at: Option<DateTime<Utc>>,
	#[field]
	pub connected_at: DateTime<Utc>,
	#[field]
	pub revision: i64,
	#[field(field_type = "text")]
	pub refresh_state: String,
	#[field]
	pub refresh_generation: i64,
	#[field(null = true)]
	pub refresh_owner: Option<Uuid>,
	#[field(null = true)]
	pub refresh_lease_until: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub refresh_base_revision: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub refresh_intent_version: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(PlanConnections, id: field_id);
workspace_rows!(PlanConnections, field_workspace_id);

#[model(app_label = "identity", table_name = "workspace_connections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceConnections {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text", null = true)]
	pub account: Option<String>,
	#[field]
	pub allowed_destinations: Vec<String>,
	#[field]
	pub allowed_operations: Vec<String>,
	#[field(field_type = "text", null = true)]
	pub secret_resource: Option<String>,
	#[field(field_type = "text", null = true)]
	pub pinned_version: Option<String>,
	#[field]
	pub settings: serde_json::Value,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub revision: i64,
	#[field(null = true)]
	pub access_expires_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub refresh_expires_at: Option<DateTime<Utc>>,
	#[field(field_type = "text")]
	pub refresh_state: String,
	#[field]
	pub refresh_generation: i64,
	#[field(null = true)]
	pub refresh_owner: Option<Uuid>,
	#[field(null = true)]
	pub refresh_lease_until: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub refresh_base_revision: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub refresh_intent_version: Option<String>,
	#[field]
	pub created_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
}
write_row!(WorkspaceConnections, id: field_id);
workspace_rows!(WorkspaceConnections, field_workspace_id);
