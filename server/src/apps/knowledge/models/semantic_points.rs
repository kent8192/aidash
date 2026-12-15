//! Persistent semantic_points records.

use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "knowledge", table_name = "semantic_points")]
#[derive(Serialize, Deserialize)]
pub struct SemanticPoint {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "semantic_points_entry_id_fkey",
		db_index = false
	)]
	pub entry: ForeignKeyField<crate::apps::knowledge::models::SemanticEntry>,
	#[field(field_type = "text", null = true)]
	pub content_digest: Option<String>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_column = "collection",
		db_constraint = "semantic_points_collection_fkey",
		db_index = false
	)]
	pub collection: ForeignKeyField<crate::apps::knowledge::models::SemanticCollection>,
	#[field(default = false)]
	pub retired: bool,
	#[field(field_type = "text", null = true)]
	pub last_error: Option<String>,
	#[field(null = true)]
	pub cleaned_at: Option<DateTime<Utc>>,
	#[field(auto_now_add = true)]
	pub next_attempt: DateTime<Utc>,
}

impl SemanticPoint {
	pub fn collection_record_id(&self) -> String {
		self.collection_id.clone()
	}
}
