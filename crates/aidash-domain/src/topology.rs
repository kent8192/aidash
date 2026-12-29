//! The Conductor's Topology document and its pure checks (#1271, decision 32).
mod document;
mod duties;
mod entry_points;
pub mod evidence;
mod form;
pub mod journal;
pub mod migration;
mod relations;
pub mod task_plan;
pub mod team;
mod validation;
pub mod work_queue;

pub use document::*;
pub use duties::{DocumentDuty, DutyWait};
pub use entry_points::EntryPoint;
pub use evidence::{EvidenceRequirement, EvidenceSource, HandoffOperation, QueueItemInputValue};

/// The JSON Schema a Topology document is checked against, derived from [`Topology`].
pub fn schema() -> &'static serde_json::Value {
	form::TOPOLOGY.schema()
}
pub use validation::*;

#[cfg(test)]
mod tests;
