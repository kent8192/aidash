//! Append-only Deliverable lineage, Taint Dispute, confirmed Deliverable Taint,
//! and scoped Taint Waiver event log (ADR 0238 Sections 3 & 5.5, #1510).

use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(
	app_label = "workspaces",
	table_name = "workspace_deliverable_lineage_events"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliverableLineageEvent {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub root_task_id: Uuid,
	#[field]
	pub seq: i64,
	#[field(field_type = "text")]
	pub event_kind: String,
	#[field]
	pub source_event_id: Uuid,
	#[field(null = true)]
	pub deliverable_id: Option<Uuid>,
	#[field]
	pub payload: Json<Value>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}
