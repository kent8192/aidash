//! Persistent Preview records, one-time tickets and viewing sessions (ADR 0068).
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One random subdomain per viewable File version or Live preview.
#[model(app_label = "execution", table_name = "core_previews")]
#[derive(Serialize, Deserialize)]
pub struct CorePreviews {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// `file`, `live` or `handover`; the nullable ids carry the viewable thing.
	#[field(field_type = "text")]
	pub kind: String,
	#[field(null = true)]
	pub area_id: Option<Uuid>,
	#[field(null = true)]
	pub file_id: Option<Uuid>,
	#[field(null = true)]
	pub live_preview_id: Option<Uuid>,
	#[field(null = true)]
	pub placement_id: Option<Uuid>,
	/// A Browser Handover screen (`handover`): its human request, the Pod port
	/// the gateway forwards to and the Pod address the server last resolved.
	#[field(null = true)]
	pub handover_request_id: Option<Uuid>,
	#[field(null = true)]
	pub target_port: Option<i32>,
	#[field(field_type = "text", null = true)]
	pub pod_host: Option<String>,
	#[field(field_type = "text")]
	pub label: String,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

/// A one-time ticket digest; the secret itself never reaches the database.
#[model(app_label = "execution", table_name = "core_preview_tickets")]
#[derive(Serialize, Deserialize)]
pub struct CorePreviewTickets {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "core_preview_tickets_preview_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub preview: ForeignKeyField<CorePreviews>,
	#[field(field_type = "text")]
	pub subject: String,
	#[field]
	pub credential_id: Uuid,
	#[field(field_type = "text", null = true)]
	pub peer_sender: Option<String>,
	#[field(field_type = "text", null = true)]
	pub peer_receiver: Option<String>,
	#[field(field_type = "text", null = true)]
	pub peer_subject: Option<String>,
	#[field(null = true)]
	pub peer_run_id: Option<Uuid>,
	/// The dashboard origin the ticket's `frame-ancestors` names.
	#[field(field_type = "text")]
	pub origin: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub used_at: Option<DateTime<Utc>>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

/// One viewing session: who viewed which Preview for how many bytes.
#[model(app_label = "execution", table_name = "core_preview_sessions")]
#[derive(Serialize, Deserialize)]
pub struct CorePreviewSessions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "core_preview_sessions_preview_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub preview: ForeignKeyField<CorePreviews>,
	#[field(field_type = "text")]
	pub subject: String,
	#[field]
	pub credential_id: Uuid,
	#[field(field_type = "text", null = true)]
	pub peer_sender: Option<String>,
	#[field(field_type = "text", null = true)]
	pub peer_receiver: Option<String>,
	#[field(field_type = "text", null = true)]
	pub peer_subject: Option<String>,
	#[field(null = true)]
	pub peer_run_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub origin: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(default = 0)]
	pub served_bytes: i64,
	/// The cookie's `Max-Age`; a stolen value is useless after this instant.
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(auto_now_add = true)]
	pub last_seen_at: DateTime<Utc>,
}
