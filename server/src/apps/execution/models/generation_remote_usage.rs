//! Durable generation_remote_usage rows.
use crate::apps::execution::generation::models::states::ReservationState;
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "execution", table_name = "generation_remote_usage")]
#[derive(Serialize, Deserialize)]
pub struct GenerationRemoteUsage {
	#[field(primary_key = true, field_type = "uuid")]
	pub request_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "uuid")]
	pub attempt_id: uuid::Uuid,
	#[field]
	pub operation_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub dispatcher_node: String,
	#[field]
	pub grant_id: uuid::Uuid,
	#[field]
	pub admission_id: uuid::Uuid,
	#[field(field_type = "text")]
	pub purpose: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub reported_tokens: Option<i64>,
	#[field(field_type = "text", max_length = 64)]
	pub state: ReservationState,
	#[field]
	pub created_at: chrono::DateTime<chrono::Utc>,
}
