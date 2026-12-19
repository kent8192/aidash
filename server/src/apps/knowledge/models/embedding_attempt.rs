//! Dispatch evidence survives a cancelled build. Only the private vector follows
//! source retention. The indexed digest and identities never contain source text.
use chrono::{DateTime, Utc};
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "knowledge", table_name = "embedding_attempts")]
#[derive(Serialize, Deserialize)]
pub struct EmbeddingAttempt {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	// Reinhardt reserves build() and hydrates rows by Rust field name.
	#[field(field_type = "text", db_column = "build")]
	#[serde(rename = "build", alias = "build_key")]
	pub build_key: String,
	#[field(field_type = "text")]
	pub portion: String,
	#[field(field_type = "text")]
	pub source: String,
	#[field]
	pub source_id: Uuid,
	#[field]
	pub source_revision: i64,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub ordinal: i64,
	#[field(field_type = "text")]
	pub target: String,
	#[field]
	pub origin: Uuid,
	#[field]
	pub head: bool,
	#[field(null = true)]
	pub approval: Option<Uuid>,
	#[field(field_type = "text", max_length = 64)]
	pub state: super::states::EmbeddingState,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field(field_type = "text", null = true)]
	pub decision: Option<String>,
	#[field(field_type = "text", null = true)]
	pub decided_by: Option<String>,
	#[field(null = true)]
	pub decided_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub vector: Option<Json<serde_json::Value>>,
}
