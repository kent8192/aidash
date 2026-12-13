//! Reinhardt records for resumable uploads (ADR 0168).
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One upload a person started: its final length, what it received so far,
/// and, once assembled and verified, the digest of the whole.
#[model(app_label = "execution", table_name = "core_tus_uploads")]
#[derive(Serialize, Deserialize)]
pub struct TusUploadsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub owner: String,
	#[field]
	pub length: i64,
	#[field]
	pub received: i64,
	#[field(field_type = "text")]
	pub filename: String,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field(field_type = "text", null = true)]
	pub digest: Option<String>,
	/// JSON a consumer recorded when it took the upload.
	#[field(field_type = "text", null = true)]
	pub claim: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
}

/// One received PATCH body, stored as a Tenant blob until assembly.
#[model(app_label = "execution", table_name = "core_tus_upload_parts")]
#[derive(Serialize, Deserialize)]
pub struct TusUploadPartsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "core_tus_upload_parts_upload_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub upload: ForeignKeyField<TusUploadsRow>,
	#[field]
	pub offset: i64,
	#[field]
	pub size: i64,
	#[field(field_type = "text")]
	pub digest: String,
}
