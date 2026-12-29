//! A queued effect of a team-wide stop (#1847, ADR 0222).
//!
//! A stop of a whole team used to take every member's Task and Run in one
//! transaction, where any busy member failed the stop. The stop now queues
//! its effects, one per row, applies each at once when its member is free,
//! and leaves the rest to the Card Writer, which applies them one per
//! transaction in the order the Journal emitted them.
use chrono::{DateTime, Utc};
use reinhardt::db::{associations::ForeignKeyField, orm::Json};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "card_effects")]
#[derive(Serialize, Deserialize)]
pub struct CardEffect {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Card whose writer applies the effect.
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "card_effects_threads_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub card: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	/// The effect's place among those its stop emitted.
	#[field]
	pub position: i32,
	/// A Subnode Journal `Effect`.
	#[field]
	pub effect: Json<Value>,
	/// Tries that met a temporary failure.
	#[field(default = 0)]
	pub attempts: i32,
	/// Tries that failed for a reason retrying cannot fix.
	#[field(default = 0)]
	pub failures: i32,
	#[field(null = true, field_type = "text")]
	pub last_error: Option<String>,
	/// Set when the Card Writer gave up; the effect stays for diagnosis.
	#[field(null = true)]
	pub failed_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}
