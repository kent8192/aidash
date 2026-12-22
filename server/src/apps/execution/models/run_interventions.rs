//! ADR 0227. Only a Run transition writes this history.
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "run_interventions")]
#[derive(Serialize, Deserialize)]
pub struct RunIntervention {
	#[field(primary_key = true)]
	pub intervention_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub generation: i64,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text")]
	pub origin: String,
	#[field(field_type = "text")]
	pub protection: String,
	#[field]
	pub resolvers: Json<serde_json::Value>,
	#[field(field_type = "text")]
	pub detail: String,
}
