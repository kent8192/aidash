//! What Aidash says about the Run's Memory where the change takes effect.

use super::super::{AgentNotice, Notify};
use crate::{agent_code, statement};

/// Rendered from a recorded Deletion Notice, which holds the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityNotice {
	MemoryDeleted,
}

impl Notify for CapabilityNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::MemoryDeleted => AgentNotice::new(
				agent_code!("memory_fact_deleted"),
				statement!(
					"A person deleted the quoted fact as wrong, so work that relied on it may be wrong. A marked fact holds only where it does not depend on the deleted fact."
				),
			),
		}
	}
}
