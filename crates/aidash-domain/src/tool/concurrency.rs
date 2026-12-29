//! Concurrency safety and Resource Claims for Tool Batches. These are provider
//! declarations: independence is never inferred from a read-only effect, replay
//! safety or model-supplied arguments alone.
use super::{Continuation, ToolBehavior, ToolEffect};
use crate::capabilities::files::{FileRead, FileSearch, Representation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether a tool's calls may share a Tool Batch. Registry configuration can
/// only lower a provider's declaration, never raise it.
#[derive(
	Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
	/// Every call runs alone, in the model's order.
	#[default]
	Sequential,
	/// Read-only calls whose provider derives Resource Claims and an output bound.
	SharedRead,
}
impl Concurrency {
	pub fn is_sequential(&self) -> bool {
		*self == Self::Sequential
	}
	/// Apply a Registry restriction. An absent restriction keeps the provider fact.
	pub fn narrowed(self, restriction: Option<Self>) -> Self {
		restriction.map_or(self, |restriction| self.min(restriction))
	}
}

/// Resources are scoped to the calling Run; calls of different Runs never share a batch.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Resource {
	/// The Run's current Workspace files, including its manifest revision.
	WorkspaceFiles,
	/// The Run's pinned Skill record, including its per-Skill loaded markers.
	PinnedSkills,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum ResourceAccess {
	Shared,
	Exclusive,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResourceClaim {
	pub resource: Resource,
	pub access: ResourceAccess,
}
impl ResourceClaim {
	pub fn shared(resource: Resource) -> Self {
		Self {
			resource,
			access: ResourceAccess::Shared,
		}
	}
	pub fn exclusive(resource: Resource) -> Self {
		Self {
			resource,
			access: ResourceAccess::Exclusive,
		}
	}
	pub fn conflicts(&self, other: &Self) -> bool {
		self.resource == other.resource
			&& (self.access == ResourceAccess::Exclusive
				|| other.access == ResourceAccess::Exclusive)
	}
}

/// How the bounded result reaches the model: free text or a JSON value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputKind {
	/// Free text; the planner reserves the worst JSON escaping of its bytes.
	#[default]
	Text,
	/// A structured JSON value; its bytes are already the encoded result.
	Json,
}

/// What trusted provider code derived for one call that may join a Tool Batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcurrentCall {
	pub claims: Vec<ResourceClaim>,
	/// Upper bound on result content bytes, excluding the fixed result envelope.
	pub output_bytes: usize,
	/// Whether `output_bytes` is free text or an already encoded JSON value.
	pub output: OutputKind,
}
impl ConcurrentCall {
	pub fn conflicts(&self, other: &Self) -> bool {
		self.claims
			.iter()
			.any(|claim| other.claims.iter().any(|held| claim.conflicts(held)))
	}
}

/// A fixed allowance for result bytes outside bounded content: identifiers,
/// status and revisions. File metadata can exceed it. The planner uses it only
/// to choose concurrency; adopted results are charged at their actual size.
pub const RESULT_ENVELOPE_BYTES: usize = 2048;

/// Configured content ceilings for core read results.
#[derive(Clone, Copy, Debug)]
pub struct ReadCeilings {
	pub read_bytes: usize,
	pub search_bytes: usize,
}

/// Only provider-declared reads can share a batch.
pub fn batchable(behavior: &ToolBehavior) -> bool {
	matches!(
		(behavior.concurrency, behavior.effect),
		(Concurrency::SharedRead, ToolEffect::ReadOnly)
	) && behavior.fitting.is_none()
		&& behavior.continuation == Continuation::Ordinary
}

/// Whether a file read or search selects Scratch Space paths.
pub fn scratch_file_read(operation: &str, input: &Value) -> bool {
	let given = |field: &str| input.get(field).is_some_and(|value| !value.is_null());
	match operation {
		"file_read" => given("path") && !given("file_id"),
		"file_search" => input["scope"] == "scratch",
		_ => false,
	}
}

/// File and process tools that may wait on Runner I/O. Each caller releases the
/// Run's authority around the Runner call, so a tool missing here never reaches
/// the Execution Pod.
pub fn pod_file_call(operation: &str, input: &Value) -> bool {
	scratch_file_read(operation, input)
		|| matches!(
			operation,
			"apply_patch"
				| "file_import"
				| "file_save"
				| "file_remove"
				| "file_copy"
				| "process_list"
				| "process_log"
				| "process_stop"
		)
}

/// Derive claims and output bounds for core operations from validated
/// arguments. Anything that cannot be derived runs alone on the sequential path.
pub fn core_call(operation: &str, input: &Value, ceilings: ReadCeilings) -> Option<ConcurrentCall> {
	if scratch_file_read(operation, input) {
		return None;
	}
	match operation {
		"memory_lookup" => {
			let query = crate::memory::lookup::Lookup::deserialize(input).ok()?;
			query.validate().ok()?;
			Some(ConcurrentCall {
				claims: vec![],
				output_bytes: crate::memory::lookup::MAX_RESULT_BYTES,
				output: OutputKind::Json,
			})
		}
		"file_read" => {
			let read = FileRead::deserialize(input).ok()?;
			let output_bytes = match read.representation {
				Representation::Text => read
					.max_bytes
					.unwrap_or(ceilings.read_bytes)
					.min(ceilings.read_bytes),
				Representation::Metadata => 0,
				// Model media selection changes the next request and stays sequential.
				Representation::ModelInput | Representation::PageImage => return None,
			};
			Some(ConcurrentCall {
				claims: vec![ResourceClaim::shared(Resource::WorkspaceFiles)],
				output_bytes,
				output: OutputKind::Text,
			})
		}
		"file_search" => {
			FileSearch::deserialize(input).ok()?;
			Some(ConcurrentCall {
				claims: vec![ResourceClaim::shared(Resource::WorkspaceFiles)],
				output_bytes: ceilings.search_bytes,
				output: OutputKind::Json,
			})
		}
		_ => None,
	}
}

/// Whether a core read only shares the resources it touches, so its
/// transaction may take shared row locks.
pub fn shares_every_resource(operation: &str, input: &Value) -> bool {
	let ceilings = ReadCeilings {
		read_bytes: 0,
		search_bytes: 0,
	};
	core_call(operation, input, ceilings).is_some_and(|call| {
		call.claims
			.iter()
			.all(|claim| claim.access == ResourceAccess::Shared)
	})
}

#[cfg(test)]
mod tests;
