//! Stop evidence is local to a single locked preflight. A retry starts
//! with no evidence. Neither time nor a prior failure advances a gate.
use crate::{Error, Result};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
	Cancellation,
	Policy,
	Coordinator,
	Participant,
	RunDrain,
	Quota,
	RemoteUsage,
	Dispatch,
	Finalization,
	SemanticLease,
	SemanticAttempt,
	Preview,
	Runner,
	Writers,
}
const REQUIRED: &[Gate] = &[
	Gate::Cancellation,
	Gate::Policy,
	Gate::Coordinator,
	Gate::Participant,
	Gate::RunDrain,
	Gate::Quota,
	Gate::RemoteUsage,
	Gate::Dispatch,
	Gate::Finalization,
	Gate::SemanticLease,
	Gate::SemanticAttempt,
	Gate::Preview,
	Gate::Runner,
	Gate::Writers,
];
impl Gate {
	fn reason(self) -> &'static str {
		match self {
			Self::Cancellation => "awaits durable cancellation settlement",
			Self::Policy => {
				"blocked by surviving policy delegation; repair the delegating Subject before retrying"
			}
			Self::Coordinator => "awaits incomplete atomic recovery",
			Self::Participant => "awaits nonterminal atomic participant recovery",
			Self::RunDrain => "awaits Run cancellation and worker lease drain",
			Self::Quota => "awaits generation quota settlement",
			Self::RemoteUsage => "awaits remote generation settlement",
			Self::Dispatch => "awaits peer generation finalization",
			Self::Finalization => "awaits durable generation finalization",
			Self::SemanticLease => "awaits the semantic journal worker lease drain",
			Self::SemanticAttempt => "awaits semantic attempt settlement",
			Self::Preview => "awaits Live preview termination proof",
			Self::Runner => {
				"awaits confirmed command termination, output drain and runner acknowledgement"
			}
			Self::Writers => {
				"awaits Python/extractor/outbound writer shutdown or transfer settlement"
			}
		}
	}
}
#[derive(Default)]
pub struct Preflight(usize);
impl Preflight {
	pub fn observe(&mut self, gate: Gate, clear: bool) -> Result<()> {
		if REQUIRED.get(self.0) != Some(&gate) {
			return Err(Error::Conflict("Node purge missing stop proof".into()));
		}
		if !clear {
			return Err(Error::Conflict(format!("Node purge {}", gate.reason())));
		}
		self.0 += 1;
		Ok(())
	}
	pub fn finish(self) -> Result<()> {
		if self.0 != REQUIRED.len() {
			return Err(Error::Conflict("Node purge incomplete stop proofs".into()));
		}
		Ok(())
	}
}
#[test]
fn no_missing_or_negative_proof_can_be_skipped() {
	for &blocked in REQUIRED {
		let mut check = Preflight::default();
		for &gate in REQUIRED {
			if gate == blocked {
				assert!(check.observe(gate, false).is_err());
			} else if check.observe(gate, true).is_err() {
				break;
			}
		}
		assert!(check.finish().is_err());
	}
	let mut check = Preflight::default();
	for &gate in REQUIRED {
		check.observe(gate, true).unwrap();
	}
	check.finish().unwrap();
}
