//! Publication retains a conflict proposal for inspection. Indexing has
//! separate cost consent and per-file staging. Neither owns Run control.
use crate::{Error, Result, retry};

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
pub enum PublicationState {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "awaiting_review")]
	AwaitingReview,
	/// A review asked for changes, so the Run's proposal was withdrawn.
	#[serde(rename = "superseded")]
	Superseded,
	#[serde(rename = "finished")]
	Finished,
	#[serde(rename = "failed")]
	Failed,
}
impl PublicationState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::AwaitingReview => "awaiting_review",
			Self::Superseded => "superseded",
			Self::Finished => "finished",
			Self::Failed => "failed",
		}
	}
}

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
pub enum StagingState {
	#[serde(rename = "reserved")]
	Reserved,
	#[serde(rename = "uploaded")]
	Uploaded,
}
impl StagingState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Reserved => "reserved",
			Self::Uploaded => "uploaded",
		}
	}
}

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
pub enum IndexState {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "confirmed")]
	Confirmed,
	#[serde(rename = "awaiting_confirmation")]
	AwaitingConfirmation,
	#[serde(rename = "ready")]
	Ready,
	#[serde(rename = "declined")]
	Declined,
	#[serde(rename = "access_lost")]
	AccessLost,
	#[serde(rename = "failed")]
	Failed,
}
impl IndexState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Confirmed => "confirmed",
			Self::AwaitingConfirmation => "awaiting_confirmation",
			Self::Ready => "ready",
			Self::Declined => "declined",
			Self::AccessLost => "access_lost",
			Self::Failed => "failed",
		}
	}
}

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
pub enum FileState {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "waiting")]
	Waiting,
	#[serde(rename = "indexed")]
	Indexed,
	#[serde(rename = "not_indexed")]
	NotIndexed,
}
impl FileState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Waiting => "waiting",
			Self::Indexed => "indexed",
			Self::NotIndexed => "not_indexed",
		}
	}
}

#[derive(Debug, Clone, Copy)]
pub enum PublicationOutcome {
	Published,
	Conflict,
	PermanentFailure,
	Contention,
	TransientFailure,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationStep {
	Retry,
	Yield,
	Finish {
		state: PublicationState,
		release_blobs: bool,
	},
}
/// Called after the Drive lock, read verification and file-kind merge
/// have produced a definitive publication result, or a fenced failure.
pub fn publication(outcome: PublicationOutcome, attempts: i64) -> PublicationStep {
	use PublicationOutcome::*;
	match outcome {
		Contention => PublicationStep::Yield,
		TransientFailure if !retry::exhausted(attempts.saturating_add(1)) => PublicationStep::Retry,
		TransientFailure | PermanentFailure => PublicationStep::Finish {
			state: PublicationState::Failed,
			release_blobs: true,
		},
		Published | Conflict => PublicationStep::Finish {
			state: PublicationState::Finished,
			release_blobs: matches!(outcome, Published),
		},
	}
}
#[derive(Debug, Clone, Copy)]
pub enum IndexEvent {
	EstimateTooHigh,
	Confirm,
	Publish,
	Decline,
	AccessLost,
	Failure(i64),
}
impl IndexState {
	pub fn transition(self, event: IndexEvent) -> Result<Self> {
		use IndexEvent::*;
		match (self, event) {
			(Self::Pending, EstimateTooHigh) => Ok(Self::AwaitingConfirmation),
			(Self::AwaitingConfirmation, Confirm) => Ok(Self::Confirmed),
			// A retry must recheck the price, never infer spending consent.
			(Self::Failed, Confirm) => Ok(Self::Pending),
			(Self::Pending | Self::Confirmed, Publish) => Ok(Self::Ready),
			(Self::Pending | Self::Confirmed, Decline) => Ok(Self::Declined),
			(Self::Pending | Self::Confirmed, AccessLost) => Ok(Self::AccessLost),
			(Self::Pending | Self::Confirmed, Failure(n)) => {
				Ok(if retry::exhausted(n.saturating_add(1)) {
					Self::Failed
				} else {
					self
				})
			}
			_ => Err(Error::Conflict("Drive indexing state changed".into())),
		}
	}
}
impl FileState {
	pub fn extracted(skipped: bool) -> Self {
		if skipped {
			Self::NotIndexed
		} else {
			Self::Indexed
		}
	}
	pub fn complete(self) -> bool {
		matches!(self, Self::Indexed | Self::NotIndexed)
	}
}
#[test]
fn conflicts_keep_the_proposal_and_contention_keeps_the_attempt() {
	use PublicationOutcome::*;
	assert_eq!(
		publication(Conflict, 5),
		PublicationStep::Finish {
			state: PublicationState::Finished,
			release_blobs: false
		}
	);
	assert_eq!(publication(Contention, 5), PublicationStep::Yield);
	assert_eq!(publication(TransientFailure, 4), PublicationStep::Retry);
	assert_eq!(
		publication(TransientFailure, 5),
		PublicationStep::Finish {
			state: PublicationState::Failed,
			release_blobs: true
		}
	);
}
#[test]
fn exhausted_indexing_requires_a_fresh_estimate_and_cannot_publish() {
	use IndexEvent::*;
	let failed = IndexState::Confirmed.transition(Failure(5)).unwrap();
	assert_eq!(failed, IndexState::Failed);
	assert!(failed.transition(Publish).is_err());
	let pending = failed.transition(Confirm).unwrap();
	assert_eq!(pending, IndexState::Pending);
	assert!(pending.transition(Confirm).is_err());
	assert!(
		pending
			.transition(EstimateTooHigh)
			.unwrap()
			.transition(Publish)
			.is_err()
	);
}
