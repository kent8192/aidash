//! Host-issued credentials for a named Deployment Administrator.
use super::byte_key::ByteKey;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "identity", table_name = "deployment_administrator_tokens")]
#[derive(Serialize, Deserialize)]
pub(crate) struct DeploymentAdministratorToken {
	#[field(primary_key = true, field_type = "binary")]
	pub token_hash: ByteKey,
	#[field]
	pub identity_id: Uuid,
	#[field]
	pub grant_revision: i64,
	#[field]
	pub expires_at: DateTime<Utc>,
}

impl DeploymentAdministratorToken {}
