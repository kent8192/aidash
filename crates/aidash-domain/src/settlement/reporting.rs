//! Viewer-scoped pure status rollups shared by Conductor, Kanban, and
//! the App API / Reports of ADR 0247 and 0248 (#1868, #1902, ADR 0253).

use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Authorization context enforced by `server`/`aidash-application` before
/// calling [`build_rollup`]. Keeping viewer, placement, and policy revision
/// explicit prevents silently merging rows across authorization scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewerProjectionScope {
	pub viewer_id: String,
	pub placement_scope: String,
	pub policy_revision: i64,
	/// Unreachable Nodes omitted from visibility under ADR 0133.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub silent_nodes: BTreeMap<String, u64>,
}

/// Current state of one logical Task or Work Queue Item, kept separate from
/// historical failed attempts so retried successes are never double-counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CurrentWorkState {
	Running,
	WaitingOnPerson,
	WaitingOnSystem,
	Completed,
	Failed,
	Cancelled,
	Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkItemRollupInput {
	pub current_state: CurrentWorkState,
	pub tainted: bool,
	pub historical_failed_attempts: u64,
}

/// Viewer-scoped collection of already-authorized display inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedWorkProjection {
	scope: ViewerProjectionScope,
	items: Vec<WorkItemRollupInput>,
}

impl ScopedWorkProjection {
	pub fn new(scope: ViewerProjectionScope, items: Vec<WorkItemRollupInput>) -> Result<Self> {
		if scope.viewer_id.trim().is_empty() || scope.placement_scope.trim().is_empty() {
			return Err(Error::Invalid(
				"ViewerProjectionScope requires non-empty viewer_id and placement_scope".into(),
			));
		}
		Ok(Self { scope, items })
	}

	pub fn scope(&self) -> &ViewerProjectionScope {
		&self.scope
	}

	pub fn items(&self) -> &[WorkItemRollupInput] {
		&self.items
	}
}

/// Authoritative deterministic status rollup shared across Conductor, Kanban,
/// and the built-in Reports App API (#1868, #1902).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkRollupSnapshot {
	pub total: u64,
	pub running: u64,
	pub waiting_on_person: u64,
	pub waiting_on_system: u64,
	pub completed: u64,
	pub failed: u64,
	pub cancelled: u64,
	pub abandoned: u64,
	pub tainted: u64,
	/// Historical failed attempts across all items, separate from current `failed`.
	pub historical_failed_attempts: u64,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub silent_nodes: BTreeMap<String, u64>,
}

/// Pure, model-free rollup over viewer-scoped authorized inputs.
pub fn build_rollup(projection: &ScopedWorkProjection) -> WorkRollupSnapshot {
	let mut snapshot = WorkRollupSnapshot {
		silent_nodes: projection.scope.silent_nodes.clone(),
		..Default::default()
	};
	for item in &projection.items {
		snapshot.total += 1;
		match item.current_state {
			CurrentWorkState::Running => snapshot.running += 1,
			CurrentWorkState::WaitingOnPerson => snapshot.waiting_on_person += 1,
			CurrentWorkState::WaitingOnSystem => snapshot.waiting_on_system += 1,
			CurrentWorkState::Completed => snapshot.completed += 1,
			CurrentWorkState::Failed => snapshot.failed += 1,
			CurrentWorkState::Cancelled => snapshot.cancelled += 1,
			CurrentWorkState::Abandoned => snapshot.abandoned += 1,
		}
		if item.tainted {
			snapshot.tainted += 1;
		}
		snapshot.historical_failed_attempts += item.historical_failed_attempts;
	}
	snapshot
}
