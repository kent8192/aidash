//! Persistent authorization_publications records.

use crate::apps::identity::services::states::AuthorizationRunReadResourceKind;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "identity", table_name = "authorization_publications")]
#[derive(Serialize, Deserialize)]
pub struct AuthorizationPublication {
	#[field(primary_key = true, field_type = "text", max_length = 64)]
	pub resource_kind: AuthorizationRunReadResourceKind,
	#[field(primary_key = true, field_type = "uuid")]
	pub resource_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub thread_id: uuid::Uuid,
	#[field(null = true)]
	pub producer_run_id: Option<uuid::Uuid>,
	#[field(null = true)]
	pub relay_runs: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(field_type = "text")]
	pub audience_scope: String,
	#[field]
	pub audience_id: uuid::Uuid,
	#[field]
	pub subnode_handoff: bool,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

impl AuthorizationPublication {}
