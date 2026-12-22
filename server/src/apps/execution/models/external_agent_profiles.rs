//! Reinhardt ORM models for Profile Coordinator state, durable wait
//! subscriptions, and ACP AIMD signals (ADR 0252).

use chrono::{DateTime, Utc};
use reinhardt::{db::associations::ForeignKeyField, db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "external_agent_profiles")]
#[derive(Serialize, Deserialize)]
pub struct ExternalAgentProfile {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub scope_key: String,
	#[field(field_type = "text")]
	pub requester_subject: String,
	#[field(field_type = "text")]
	pub harness: String,
	#[field(default = 1)]
	pub credential_generation: i64,
	#[field]
	pub state: Json<Value>,
	/// When a hold in `state` must be looked at again; null without a hold.
	#[field(null = true)]
	pub due_at: Option<DateTime<Utc>>,
	#[field]
	pub updated_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "external_agent_profile_waits")]
#[derive(Serialize, Deserialize)]
pub struct ExternalAgentProfileWait {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub scope_key: String,
	#[field]
	pub hold_id: Uuid,
	#[field]
	pub hold_generation: i64,
	#[field(field_type = "text")]
	pub hold_kind: String,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub card_thread_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub queue_name: Option<String>,
	#[field(field_type = "text", null = true)]
	pub item_id: Option<String>,
	#[field(null = true)]
	pub attempt: Option<i32>,
	#[field(field_type = "text", null = true)]
	pub participant: Option<String>,
	/// The refused Operation of a Run that waits on its own.
	#[field(null = true)]
	pub operation_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub resolution: Option<Json<Value>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub resolved_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub delivered_at: Option<DateTime<Utc>>,
}

#[model(app_label = "execution", table_name = "external_agent_aimd_signals")]
#[derive(Serialize, Deserialize)]
pub struct ExternalAgentAimdSignal {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "external_agent_aimd_signals_run_fk",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(field_type = "text")]
	pub kind: String,
	/// Until when the harness asked to wait, when it said how long.
	#[field(null = true)]
	pub retry_after_until: Option<DateTime<Utc>>,
	#[field]
	pub observed_at: DateTime<Utc>,
}
