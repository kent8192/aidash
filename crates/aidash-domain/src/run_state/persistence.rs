//! Persistence boundary for Run transitions driven solely by typed [`RunEventKind`]
//! and [`machine::next`] effects (ADR 0227 §1).
use super::{
	encode,
	machine::{self, RunEffects, RunEvent, RunEventKind, RunSlot},
};
use crate::{Result, Run};
use serde_json::Value;

pub struct WorkerSnapshot {
	pub pending: Value,
	pub causes: super::RunCauses,
	pub effects: RunEffects,
}

impl Run {
	/// Compute the persisted envelope, derived diagnostic causes, and explicit
	/// typed effects for `event` without inspecting any event-name string.
	pub fn worker_snapshot(&self, event: RunEventKind) -> Result<WorkerSnapshot> {
		let transition = machine::next(
			RunSlot::from_run(self),
			RunEvent::StepSaved { kind: event },
			self.updated_at,
		)?;
		let pending = encode(&transition.slot.state, &transition.slot.recovery)?;
		Ok(WorkerSnapshot {
			pending,
			causes: transition.slot.causes,
			effects: transition.effects,
		})
	}
}

#[cfg(test)]
mod tests;
