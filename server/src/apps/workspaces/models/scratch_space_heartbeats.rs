//! When a Scratch Space was last used (#1847, ADR 0222).
//!
//! A Tool used to record its use on the Space row, inside its own
//! transaction, which held the Space until the Tool finished. The use is
//! recorded here instead; readers take the later of this row and the
//! Space's own `last_used_at`.
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "scratch_space_heartbeats")]
#[derive(Serialize, Deserialize)]
pub struct ScratchSpaceHeartbeat {
	#[field(primary_key = true)]
	pub space_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub last_used_at: DateTime<Utc>,
}
