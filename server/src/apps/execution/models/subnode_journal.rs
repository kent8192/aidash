//! The ordered events and searchable projections of a Subnode.
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "subnode_journal_events")]
#[derive(Serialize, Deserialize)]
pub struct JournalEvent {
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true)]
	pub sequence: i64,
	#[field(field_type = "text")]
	pub dedup_key: String,
	#[field]
	pub event: Json<Value>,
}

#[model(app_label = "execution", table_name = "subnode_journal_items")]
#[derive(Serialize, Deserialize)]
pub struct JournalItem {
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub queue: String,
	#[field(primary_key = true, field_type = "text")]
	pub item: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub record: Json<Value>,
}

#[model(app_label = "execution", table_name = "subnode_journal_participants")]
#[derive(Serialize, Deserialize)]
pub struct JournalParticipant {
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub participant: String,
	#[field]
	pub record: Json<Value>,
}
