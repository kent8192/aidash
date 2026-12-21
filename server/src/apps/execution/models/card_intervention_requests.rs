//! ADR 0227. Workers append only. The Card Writer owns obsolescence and receipts.
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "card_intervention_requests")]
#[derive(Serialize, Deserialize)]
pub struct CardInterventionRequest {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub intervention_id: Uuid,
	#[field]
	pub generation: i64,
	#[field(field_type = "text")]
	pub change_kind: String,
	#[field(null = true)]
	pub card_id: Option<Uuid>,
	#[field]
	pub obsolete: bool,
	#[field(null = true)]
	pub delivered_to: Option<Uuid>,
}
