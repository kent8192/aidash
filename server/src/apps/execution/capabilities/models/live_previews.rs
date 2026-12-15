//! A Live preview's persisted facts and a Tenant's lowered limits (ADR 0070).
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One Run's Live preview. `state` carries `starting`, `running`, `stale` or
/// `stopped`; `stop_reason` explains a stop and stays `NULL` while it serves.
#[model(app_label = "execution", table_name = "core_live_previews")]
#[derive(Serialize, Deserialize)]
pub struct CoreLivePreviews {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "core_live_previews_run_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field]
	pub port: i32,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub stop_reason: Option<String>,
	#[field]
	pub idle_seconds: i64,
	#[field]
	pub absolute_seconds: i64,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field]
	pub last_request_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	/// The Pod address the Preview gateway proxies to; never shown to a model.
	#[field(field_type = "text", null = true)]
	pub pod_host: Option<String>,
	#[field(default = true)]
	pub termination_confirmed: bool,
	/// Set while a Node on the Run's chain does not answer its Read Recheck;
	/// the gateway then answers `503` instead of serving (ADR 0129).
	#[field(null = true)]
	pub unconfirmed_since: Option<DateTime<Utc>>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(auto_now_add = true)]
	pub updated_at: DateTime<Utc>,
}

/// A Tenant's lowered Live preview limits; absent means the ceilings apply.
#[model(app_label = "execution", table_name = "core_preview_limits")]
#[derive(Serialize, Deserialize)]
pub struct CorePreviewLimits {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(null = true)]
	pub background_maximum_seconds: Option<i64>,
	#[field]
	pub idle_seconds: i64,
	#[field]
	pub absolute_seconds: i64,
	#[field]
	pub revision: i64,
	#[field(auto_now_add = true)]
	pub updated_at: DateTime<Utc>,
}
