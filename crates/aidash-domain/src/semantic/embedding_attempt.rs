//! An uncertain paid call can be sent again only after one explicit approval.

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum EmbeddingState {
	#[serde(rename = "sending")]
	Sending,
	#[serde(rename = "uncertain")]
	Uncertain,
	#[serde(rename = "approved")]
	Approved,
	#[serde(rename = "consumed")]
	Consumed,
	#[serde(rename = "declined")]
	Declined,
	#[serde(rename = "saved")]
	Saved,
	#[serde(rename = "reconciled")]
	Reconciled,
}
impl EmbeddingState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Sending => "sending",
			Self::Uncertain => "uncertain",
			Self::Approved => "approved",
			Self::Consumed => "consumed",
			Self::Declined => "declined",
			Self::Saved => "saved",
			Self::Reconciled => "reconciled",
		}
	}
}

impl EmbeddingState {
	pub fn dispatched(physical: bool) -> Self {
		if physical {
			Self::Sending
		} else {
			Self::Uncertain
		}
	}
	pub fn lost_response(saved: bool) -> Self {
		if saved {
			Self::Reconciled
		} else {
			Self::Uncertain
		}
	}
	pub fn needs_consent(self) -> bool {
		!matches!(self, Self::Saved | Self::Reconciled)
	}
	pub fn decision(approve: bool) -> Self {
		if approve {
			Self::Approved
		} else {
			Self::Declined
		}
	}
}
#[test]
fn only_a_durable_result_can_clear_an_uncertain_charge() {
	assert!(EmbeddingState::lost_response(false).needs_consent());
	assert!(EmbeddingState::Consumed.needs_consent());
	assert!(!EmbeddingState::lost_response(true).needs_consent());
}
