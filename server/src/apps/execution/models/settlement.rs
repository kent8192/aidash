//! Persistent Task Settlement records and append-only external-effect
//! acknowledgements (ADR 0253, #1195, #1621).

use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "execution_task_settlements")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSettlement {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub subject_kind: String,
	/// The Task the attempt belongs to; for a Queue Item, its Item Task.
	#[field]
	pub task_id: Uuid,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub attempt_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub queue_name: Option<String>,
	#[field(field_type = "text", null = true)]
	pub queue_item_id: Option<String>,
	#[field(field_type = "text")]
	pub disposition_kind: String,
	#[field(field_type = "text")]
	pub retry_class: String,
	#[field(field_type = "text", null = true)]
	pub failure_public_code: Option<String>,
	#[field(null = true)]
	pub completion_message_id: Option<Uuid>,
	#[field]
	pub payload: Json<Value>,
	#[field]
	pub settled_at: DateTime<Utc>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

#[model(
	app_label = "execution",
	table_name = "execution_external_effect_acknowledgements"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalEffectAcknowledgementRecord {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub invocation_id: Uuid,
	#[field]
	pub settlement_id: Uuid,
	/// Copied from the settlement, so that Node purge finds the row.
	#[field]
	pub task_id: Uuid,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub acknowledged_by: String,
	#[field(field_type = "text")]
	pub note: String,
	#[field]
	pub acknowledged_at: DateTime<Utc>,
}
