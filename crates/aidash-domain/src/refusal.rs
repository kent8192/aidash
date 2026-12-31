//! The refusals of the shared-Task rules as one type, so every caller handles them alike.
use crate::Error;
use crate::agent_result::{Explain, Explanation};
use crate::tool::ReceiptRefusal;
use std::fmt;

macro_rules! work_refusals {
	($($variant:ident($type:ty)),+ $(,)?) => {
		/// A rule about shared work said no. Nothing changed.
		#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
		#[serde(rename_all = "snake_case")]
		pub enum WorkRefusal { $($variant($type)),+ }

		impl Explain for WorkRefusal {
			fn explain(&self) -> Explanation {
				match self { $(Self::$variant(refusal) => refusal.explain()),+ }
			}
		}

		impl fmt::Display for WorkRefusal {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				match self { $(Self::$variant(refusal) => refusal.fmt(f)),+ }
			}
		}

		$(
			impl From<$type> for WorkRefusal {
				fn from(refusal: $type) -> Self {
					Self::$variant(refusal)
				}
			}

			impl From<$type> for Error {
				fn from(refusal: $type) -> Self {
					Self::ToolRefused(Box::new(ReceiptRefusal::Work(refusal.into())))
				}
			}
		)+
	};
}

work_refusals! {
	Task(crate::task::TaskRefusal),
	Run(crate::task::RunRefusal),
	Help(crate::task::help::HelpRefusal),
	Specialist(crate::task::specialist::SpecialistRefusal),
	Artifact(crate::artifact::ArtifactRefusal),
	Message(crate::message::MessageRefusal),
	PeerWait(crate::peer_wait::PeerWaitRefusal),
	Claim(crate::work_claims::ClaimRefusal),
	Consent(crate::consent::ConsentRefusal),
	Operation(crate::external_operations::OperationRefusal),
	Attempt(crate::budgets::AttemptRefusal),
	Candidate(crate::candidate::CandidateRefusal),
	Judgment(crate::judgment::JudgmentRefusal),
	Note(crate::memory::NoteRefusal),
	Plugin(crate::agent_plugin::PluginRefusal),
	Duty(crate::duties::DutyRefusal),
}

impl Error {
	/// The rule about shared work that said no, if that is what this error is.
	pub fn work_refusal(&self) -> Option<&WorkRefusal> {
		match self {
			Self::ToolRefused(refusal) => match refusal.as_ref() {
				ReceiptRefusal::Work(refusal) => Some(refusal),
				_ => None,
			},
			_ => None,
		}
	}
}
