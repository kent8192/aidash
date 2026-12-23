//! Live control metadata is deliberately excluded from memory-only archives.
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "knowledge", table_name = "memory_unit_origins")]
#[derive(Serialize, Deserialize)]
pub struct MemoryUnitOrigin {
	#[field(primary_key = true)]
	pub unit_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub revision: i64,
	#[field]
	pub authority: Json<super::super::serializers::service::SavedAuthority>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_column = "origin_run",
		db_constraint = "memory_origin_run",
		db_index = false,
		null = true,
		on_delete = Restrict,
		on_update = Restrict
	)]
	pub origin_run: ForeignKeyField<crate::apps::execution::models::Run>,
}

#[model(app_label = "knowledge", table_name = "memory_unit_run_origins")]
#[derive(Serialize, Deserialize)]
pub struct MemoryUnitRunOrigin {
	#[field(primary_key = true)]
	pub unit_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub run_id: Uuid,
}
