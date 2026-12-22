//! How the host starts each declared Entry Point (ADR 0249).
use super::{Participant, Topology};

/// Exactly one variant applies to each Entry Point of a valid document:
/// validation keeps Nodes out of Work Queues and queue member sets disjoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryPoint<'a> {
	/// A local Participant with one Task and Run for the whole Subnode.
	Persistent { id: &'a str },
	/// A Work Queue member. Each item creates its Task and Run on demand, so
	/// no team member exists under this ID.
	Queued { id: &'a str, queue: &'a str },
	/// A Participant hosted by another Node.
	Node { id: &'a str },
}

impl<'a> EntryPoint<'a> {
	pub fn id(self) -> &'a str {
		match self {
			Self::Persistent { id } | Self::Queued { id, .. } | Self::Node { id } => id,
		}
	}
}

impl Topology {
	/// The Entry Points in declared order. An undeclared ID, which validation
	/// refuses, reads as persistent and fails when its member is looked up.
	pub fn classified_entry_points(&self) -> Vec<EntryPoint<'_>> {
		self.entry_points
			.iter()
			.map(|id| {
				if let Some(slot) = self
					.load_balancing
					.iter()
					.find(|slot| slot.members.contains(id))
				{
					EntryPoint::Queued {
						id,
						queue: &slot.queue,
					}
				} else if self
					.participants
					.iter()
					.any(|seat| matches!(seat, Participant::Node { id: node, .. } if node == id))
				{
					EntryPoint::Node { id }
				} else {
					EntryPoint::Persistent { id }
				}
			})
			.collect()
	}

	pub fn is_entry_point(&self, id: &str) -> bool {
		self.entry_points.iter().any(|entry| entry == id)
	}

	/// This document as one Work Queue Item may see it. A `source` can hold
	/// the inputs of sibling items, and only the host needs the whole batch.
	pub fn without_sources(&self) -> Self {
		let mut document = self.clone();
		for queue in &mut document.load_balancing {
			queue.source = None;
		}
		document
	}
}
