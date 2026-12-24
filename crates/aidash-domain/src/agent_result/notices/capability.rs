//! What Aidash says about the Run's capabilities and Memory where the change takes effect.

use super::super::{AgentNotice, Notify, named};
use crate::{agent_code, statement};
use serde_json::json;

/// Rendered from the recorded Exposure Entry or Deletion Notice, which holds the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityNotice<'a> {
	Withdrawn { names: &'a [String] },
	AvailableAgain { names: &'a [String] },
	MemoryDeleted,
}

impl Notify for CapabilityNotice<'_> {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Withdrawn { names } => AgentNotice::new(
				agent_code!("capabilities_withdrawn"),
				statement!(
					"The capabilities named here are no longer available; calls to them are refused until they are loaded again."
				),
			)
			.quoting(named(json!({"capabilities": names}))),
			Self::AvailableAgain { names } => AgentNotice::new(
				agent_code!("capabilities_available_again"),
				statement!(
					"The capabilities named here are available again with the definitions shown earlier."
				),
			)
			.quoting(named(json!({"capabilities": names}))),
			Self::MemoryDeleted => AgentNotice::new(
				agent_code!("memory_fact_deleted"),
				statement!(
					"A person deleted the quoted fact as wrong, so work that relied on it may be wrong. A marked fact holds only where it does not depend on the deleted fact."
				),
			),
		}
	}
}
