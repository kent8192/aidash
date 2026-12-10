//! Access-controlled ACP history stored separately from the Aidash execution context.

use chrono::{DateTime, Utc};
use reinhardt::{db::associations::ForeignKeyField, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "external_agent_exchanges")]
#[derive(Serialize, Deserialize)]
pub struct ExternalAgentExchange {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "external_agent_exchange_run_fk",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field]
	pub exchange_id: Uuid,
	#[field]
	pub captured_at: DateTime<Utc>,
	#[field]
	pub record_count: i32,
	// Opaque JSON preserves escaped NUL in tool output, which jsonb rejects.
	#[field(field_type = "text")]
	pub records: String,
}
