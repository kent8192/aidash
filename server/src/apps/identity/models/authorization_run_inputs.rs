//! Persistent authorization_run_inputs records.

use crate::apps::identity::services::states::AuthorizationRunReadResourceKind;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "identity", table_name = "authorization_run_inputs")]
#[derive(Serialize, Deserialize)]
pub struct AuthorizationRunInput {
	#[field(primary_key = true, field_type = "uuid")]
	pub run_id: uuid::Uuid,
	#[field(primary_key = true, field_type = "text", max_length = 64)]
	pub resource_kind: AuthorizationRunReadResourceKind,
	#[field(primary_key = true, field_type = "uuid")]
	pub resource_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub thread_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub walk: String,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

impl AuthorizationRunInput {}
