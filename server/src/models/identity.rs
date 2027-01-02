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

#[model(app_label = "identity", table_name = "mcp_client_sessions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpClientSessions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub client_id: String,
	#[field(field_type = "text")]
	pub client_name: String,
	#[field(field_type = "text")]
	pub redirect_uri: String,
	#[field(field_type = "text", null = true)]
	pub state: Option<String>,
	#[field(field_type = "text")]
	pub code_challenge: String,
	#[field(field_type = "text")]
	pub origin: String,
	#[field(null = true)]
	pub browser_exchange_id: Option<Uuid>,
	#[field(null = true)]
	pub code_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub consumed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub identity_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub issuer: Option<String>,
	#[field(null = true)]
	pub auth_time: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub provider_session: Option<String>,
	#[field]
	pub selected_tenants: serde_json::Value,
	#[field(null = true)]
	pub access_token_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub access_expires_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub refresh_token_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub previous_refresh_hash: Option<Vec<u8>>,
	#[field(null = true)]
	pub successor_issued_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub successor_used_at: Option<DateTime<Utc>>,
	#[field]
	pub idle_seconds: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub last_used_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
}
write_row!(McpClientSessions, id: field_id);
impl McpClientSessions {
	pub async fn rows(tx: &mut AtomicTransaction) -> Result<Vec<Self>> {
		Ok(Self::objects().all().all_with_executor(tx).await?)
	}
}

#[model(app_label = "identity", table_name = "mcp_protocol_sessions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpProtocolSessions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub client_session_id: Uuid,
	#[field(field_type = "text")]
	pub protocol_version: String,
	#[field]
	pub elicitation_enabled: bool,
	#[field]
	pub tasks_enabled: bool,
	#[field]
	pub initialized: bool,
	#[field]
	pub state_json: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
}
write_row!(McpProtocolSessions, id: field_id);
impl McpProtocolSessions {
	pub async fn rows(tx: &mut AtomicTransaction) -> Result<Vec<Self>> {
		Ok(Self::objects().all().all_with_executor(tx).await?)
	}
}

#[model(app_label = "identity", table_name = "credential_store_resources")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialStoreResources {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub resource: String,
	#[field(null = true)]
	pub current_version: Option<i64>,
	#[field(null = true)]
	pub pinned_version: Option<i64>,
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
	#[field]
	pub revision: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub retired_at: Option<DateTime<Utc>>,
}
write_row!(CredentialStoreResources, tenant_id: field_tenant_id, resource: field_resource);
tenant_rows!(CredentialStoreResources, field_tenant_id);

#[model(app_label = "identity", table_name = "credential_store_versions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialStoreVersions {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub resource: String,
	#[field(primary_key = true)]
	pub version: i64,
	#[field(field_type = "text")]
	pub key_id: String,
	#[field]
	pub nonce: Vec<u8>,
	#[field]
	pub ciphertext: Vec<u8>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(CredentialStoreVersions, tenant_id: field_tenant_id, resource: field_resource, version: field_version);
tenant_rows!(CredentialStoreVersions, field_tenant_id);

#[model(app_label = "identity", table_name = "plan_connections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlanConnections {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub owner_identity_id: Uuid,
	#[field(field_type = "text")]
	pub provider: String,
	#[field(field_type = "text", null = true)]
	pub account_subject: Option<String>,
	#[field(field_type = "text", null = true)]
	pub account_email: Option<String>,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub revision: i64,
	#[field]
	pub claim_state: serde_json::Value,
	#[field(null = true)]
	pub access_expires_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(PlanConnections, id: field_id);
tenant_rows!(PlanConnections, field_tenant_id);

#[model(app_label = "identity", table_name = "external_agent_profiles")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalAgentProfiles {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub owner_identity_id: Uuid,
	#[field(field_type = "text")]
	pub harness: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub credential_generation: i64,
	#[field(field_type = "text", null = true)]
	pub bundle_blob_key: Option<String>,
	#[field(field_type = "text", null = true)]
	pub bundle_sha256: Option<String>,
	#[field(field_type = "text", null = true)]
	pub account_label: Option<String>,
	#[field]
	pub hold_state: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ExternalAgentProfiles, id: field_id);
tenant_rows!(ExternalAgentProfiles, field_tenant_id);

#[model(app_label = "identity", table_name = "tenant_connections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantConnections {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[field(field_type = "text", null = true)]
	pub account: Option<String>,
	#[field]
	pub destinations: serde_json::Value,
	#[field]
	pub operations: serde_json::Value,
	#[field]
	pub workspace_scope: serde_json::Value,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub credential_resource: Option<String>,
	#[field]
	pub settings: serde_json::Value,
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
	#[field(null = true)]
	pub refresh_intent_version: Option<i64>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub created_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TenantConnections, id: field_id);
tenant_rows!(TenantConnections, field_tenant_id);
