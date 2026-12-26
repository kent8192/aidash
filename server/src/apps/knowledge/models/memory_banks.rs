//! Memory bank and participant scope records (legacy Hindsight units retired under ADR 0241/0242).
use reinhardt::{db::associations::ForeignKeyField, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "knowledge", table_name = "memory_banks")]
#[derive(Serialize, Deserialize)]
pub struct MemoryBank {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub home: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_bank_thread",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_bank_participant",
		db_index = false,
		null = true
	)]
	pub participant:
		ForeignKeyField<crate::apps::knowledge::models::memory_banks::MemoryParticipant>,
	#[field]
	pub revision: i64,
}

#[model(app_label = "knowledge", table_name = "memory_participants")]
#[derive(Serialize, Deserialize)]
pub struct MemoryParticipant {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub home: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_participant_thread",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text")]
	pub principal: String,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field]
	pub revision: i64,
	#[field]
	pub deleted: bool,
}

#[model(app_label = "knowledge", table_name = "memory_run_bindings")]
#[derive(Serialize, Deserialize)]
pub struct MemoryRunBinding {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_binding_participant",
		db_index = false
	)]
	pub participant:
		ForeignKeyField<crate::apps::knowledge::models::memory_banks::MemoryParticipant>,
	#[field(field_type = "text")]
	pub provider_id: String,
	#[field(field_type = "text")]
	pub provider_version: String,
	#[field]
	pub participant_revision: i64,
}
