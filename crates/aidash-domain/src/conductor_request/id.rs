use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identifies one Conductor Request on its Card (ADR 0240 §1).
///
/// The ID space is separate from Keyed Asks (ADR 0239): a Keyed Ask is a
/// `req-…` string derived from the federation trace, while this is a UUID
/// derived from the local Card and the host admission key. The host mints it
/// once at admission, so retrying the same admission yields the same ID and
/// never opens a second request.
#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	schemars::JsonSchema,
)]
#[serde(transparent)]
pub struct ConductorRequestId(Uuid);

impl ConductorRequestId {
	/// Mint the ID for an admission of `card`. `admission_key` is the host
	/// command key (the Subnode Journal deduplication key, or the person's
	/// Graph View Message), so an idempotent retry reuses it.
	pub fn mint(card: Uuid, admission_key: &str) -> Self {
		Self(Uuid::new_v5(
			&card,
			format!("conductor-request:{admission_key}").as_bytes(),
		))
	}

	pub fn as_uuid(&self) -> Uuid {
		self.0
	}

	/// The RunInput that carries this request's resolution to `run`. A retried
	/// delivery to the same Run reuses it instead of adding a second input.
	pub fn resolution_input(&self, run: Uuid) -> Uuid {
		Uuid::new_v5(&self.0, format!("resolution:{run}").as_bytes())
	}

	/// The RunInput that wakes Conductor `run` for this request.
	pub fn conductor_wake_input(&self, run: Uuid) -> Uuid {
		Uuid::new_v5(&self.0, format!("conductor-wake:{run}").as_bytes())
	}
}

impl std::fmt::Display for ConductorRequestId {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(formatter, "creq-{}", self.0.simple())
	}
}

/// Parses the displayed `creq-…` form a tool result shows a model, and the
/// bare UUID the serialized form carries.
impl std::str::FromStr for ConductorRequestId {
	type Err = uuid::Error;

	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let text = text.trim();
		Uuid::parse_str(text.strip_prefix("creq-").unwrap_or(text)).map(Self)
	}
}
