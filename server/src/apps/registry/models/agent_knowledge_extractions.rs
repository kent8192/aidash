//! What a Reference Document sent as an upload became: its stored original
//! and the state of its extraction on the Runner (#1168 decisions 7, 16).
//!
//! The pinned document record names only the original; everything the
//! extraction learns lives here, so the Agent version's identity never
//! changes while its documents are extracted. The row also keeps the original
//! object alive: object reclamation removes a `reference_document` object no
//! row names.
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "registry", table_name = "agent_knowledge_extractions")]
#[derive(Serialize, Deserialize)]
pub struct AgentKnowledgeExtraction {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text", db_column = "agent_id")]
	pub agent_key: String,
	#[field(primary_key = true, field_type = "text")]
	pub agent_version: String,
	#[field(primary_key = true, auto_increment = false)]
	pub document_index: i32,
	/// The `reference_document` object holding the original.
	#[field]
	pub object_id: Uuid,
	#[field(field_type = "text")]
	pub original_sha256: String,
	#[field]
	pub original_size: i64,
	#[field(field_type = "text")]
	pub media_type: String,
	/// `extracting`, `ready`, `failed` or `cancelled`.
	#[field(field_type = "text")]
	pub state: String,
	/// Why the extraction waits or failed.
	#[field(null = true, field_type = "text")]
	pub reason: Option<String>,
	/// Pages, pages without text, skipped pages and bookmarks once extracted.
	#[field]
	pub details: Json<Value>,
	#[field(null = true)]
	pub text_size: Option<i64>,
	#[field(null = true, field_type = "text")]
	pub text_sha256: Option<String>,
	/// Until when a worker holds the extraction.
	#[field(null = true)]
	pub claimed_until: Option<DateTime<Utc>>,
	/// The last claim. It outlives a lapse, so the worker that made it can still
	/// save its result; a new claim, a cancellation or a result replaces it.
	#[field(null = true)]
	pub claim_id: Option<Uuid>,
	/// How many times in a row the extraction waited on something outside
	/// the document; its next wait doubles, to at most an hour.
	#[field]
	pub waits: i32,
	/// When a waiting extraction is tried again.
	#[field(null = true)]
	pub retry_at: Option<DateTime<Utc>>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
