//! Item executions in the state the Journal restores them to, for unit tests
//! that start from a running item instead of replaying its events.
use aidash_domain::topology::{
	Topology,
	work_queue::execution::{ItemExecution, PinnedRevision},
};
use serde_json::json;
use uuid::Uuid;

/// A pin on the first revision, without bindings or instructions.
pub(crate) fn pin(document: &Topology) -> PinnedRevision {
	PinnedRevision {
		item_task_id: Uuid::new_v4(),
		revision: 1,
		document: document.without_sources(),
		bindings: Default::default(),
		playbook_instructions: Default::default(),
		evidence_requirements: vec![],
	}
}

/// Start the execution's attempt. Production code has no such setter, because
/// only the Journal's `ItemDispatched` pins a revision. This goes through the
/// stored form, which is the other way an execution comes into being.
pub(crate) fn start(exec: &mut ItemExecution, pin: PinnedRevision) {
	let mut stored = serde_json::to_value(&*exec).unwrap();
	stored["attempt"] = json!({ "started": pin });
	*exec = serde_json::from_value(stored).unwrap();
}
