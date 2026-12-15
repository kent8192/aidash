//! Host-issued credentials for a named Deployment Administrator.
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "identity", table_name = "deployment_administrator_tokens")]
#[derive(Serialize, Deserialize)]
pub(crate) struct DeploymentAdministratorToken {
	#[field(primary_key = true)]
	pub token_hash: super::byte_key::ByteKey,
	#[field]
	pub identity_id: Uuid,
	#[field]
	pub grant_revision: i64,
	#[field]
	pub expires_at: DateTime<Utc>,
}

impl DeploymentAdministratorToken {}
