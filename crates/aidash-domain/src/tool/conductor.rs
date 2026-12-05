//! Operations available to the built-in Conductor of a conducted Thread.
pub const ID: &str = "aidash.conductor";
pub const VERSION: &str = "0.1.4";
pub const TOPOLOGY_VERSION: &str = "0.1.3";
pub const TASK_PLAN_TOOLS: &[&str] = &[
	"task_plan_read",
	"task_plan_apply",
	"task_plan_confirm",
	"task_plan_reject",
	"task_plan_observe",
];
pub const HANDOFF_VERSION: &str = "0.1.2";
pub const PLANNING_VERSION: &str = "0.1.1";
pub const PREVIOUS_VERSION: &str = "0.1.0";
pub const SUPPORTED_VERSIONS: [&str; 5] = [
	VERSION,
	TOPOLOGY_VERSION,
	HANDOFF_VERSION,
	PLANNING_VERSION,
	PREVIOUS_VERSION,
];

pub fn supports_version(version: &str) -> bool {
	SUPPORTED_VERSIONS.contains(&version)
}
pub const TOOLS: &[&str] = &[
	"goal_propose",
	"topology_search",
	"topology_check",
	"topology_apply",
	"work_handoff",
];

/// Operations a peer must consent to for a receiving team.
pub const TEAM_TOOLS: &[&str] = &["topology_check", "topology_apply", "work_handoff"];

pub fn allows(operation: &str) -> bool {
	TOOLS.contains(&operation)
		|| TASK_PLAN_TOOLS.contains(&operation)
		|| matches!(
			operation,
			"thread_read"
				| "human_request"
				| "task_outcome"
				| "thread_observe"
				| "thread_search"
				| "thread_message"
				| "skill_list"
				| "skill_load"
				| "skill_read"
				| "file_search"
				| "file_read"
				| "drive_search"
				| "agent_discover"
		)
}

/// Conductor operations unavailable to a receiving team with an agreed Goal.
pub fn remote_exclusion(operation: &str) -> Option<&'static str> {
	match operation {
		"goal_propose" => Some("The receiving Conductor keeps the agreed Goal."),
		"topology_search" => Some("The receiving Conductor designs its own team."),
		_ => None,
	}
}

/// A grant-free document can be applied without requesting an approval.
pub fn grants_nothing(document: &str) -> bool {
	crate::topology::decode(document).is_ok_and(|doc| {
		doc.participants
			.iter()
			.all(|p| !matches!(p, crate::topology::Participant::Node { .. }))
	})
}

fn planned_tasks(document: &str) -> impl Iterator<Item = crate::topology::task_plan::PlannedTask> {
	use crate::topology::task_plan::{Change, Operation};
	serde_json::from_str::<Change>(document)
		.into_iter()
		.flat_map(|change| change.operations)
		.filter_map(|operation| match operation {
			Operation::Append { task } | Operation::Edit { task } => Some(task),
			Operation::Replace { successor, .. } => successor,
			Operation::Stop { .. } => None,
		})
}

/// A planned Node seat uses the same exact-call approval as a Topology seat.
pub fn plan_names_nodes(document: &str) -> bool {
	planned_tasks(document)
		.filter_map(|task| task.topology)
		.any(|topology| {
			topology
				.participants
				.iter()
				.any(|seat| matches!(seat, crate::topology::Participant::Node { .. }))
		})
}

/// The requester approves the exact call. Private roles, instructions, and discussions
/// of the receiving Card are never copied into that approval.
pub fn approval_summary(arguments: &serde_json::Value) -> String {
	use crate::topology::Participant;
	let mut nodes = std::collections::BTreeSet::new();
	let mut tools = std::collections::BTreeSet::new();
	let mut secrets = std::collections::BTreeSet::new();
	let mut inputs = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
	if let Some(document) = arguments["document"].as_str() {
		let plans =
			planned_tasks(document).filter_map(|task| Some((task.topology?, task.dependencies)));
		let ordinary = crate::topology::decode(document)
			.ok()
			.map(|doc| (doc, Vec::new()));
		for (topology, dependencies) in ordinary.into_iter().chain(plans) {
			for participant in topology.participants {
				let (allowed_tools, allowed_secrets) = match participant {
					Participant::Node {
						id,
						node,
						tools,
						secrets,
						..
					} => {
						if topology.entry_points.contains(&id) {
							let versions = dependencies
								.iter()
								.filter_map(|dependency| dependency.version);
							inputs.entry(node.clone()).or_default().extend(versions);
						}
						nodes.insert(node);
						(tools, secrets)
					}
					Participant::Agent { tools, secrets, .. }
					| Participant::Person { tools, secrets, .. }
					| Participant::Draft { tools, secrets, .. } => (tools, secrets),
				};
				tools.extend(allowed_tools);
				secrets.extend(allowed_secrets);
			}
		}
	}
	inputs.retain(|_, versions| !versions.is_empty());
	format!(
		"Approve this receiving team's grants once? {}",
		serde_json::json!({"nodes":nodes,"tools":tools,"secrets":secrets,"confirmed_messages":inputs,"call_digest":crate::registry::rules::digest(arguments)})
	)
}

/// Check the resolved operation, independent of the name advertised to a model.
pub fn permits(agent: &str, version: &str, operation: &str) -> bool {
	if agent == ID {
		supports_version(version) && allows(operation)
	} else {
		!TOOLS.contains(&operation) && !TASK_PLAN_TOOLS.contains(&operation)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_receiving_approval_names_the_onward_node_without_copying_private_instructions() {
		let node = "aidash://receiver/peer";
		let document = serde_json::json!({"participants":[{"id":"exit","node":node,"role":"Unreleased figures","why":"supplier"}],"shape":{"one":"exit","why":"supplier"},"threads":[],"entry_points":["exit"],"exit_points":["exit"],"why_entry_exit":"supplier"});
		let args = serde_json::json!({"document":document.to_string()});
		let summary = approval_summary(&args);
		assert!(summary.contains(node));
		assert!(summary.contains(&crate::registry::rules::digest(&args)));
		assert!(!summary.contains("Unreleased figures"));
	}

	#[test]
	fn a_planned_node_seat_requires_the_exact_call_to_be_approved() {
		let mut task = serde_json::json!({
			"id":"audit", "deliverable":"The audit", "completion_criteria":"Signed result",
			"topology":{
				"participants":[{"id":"seat","node":"aidash://receiver/audit","role":"Audit the entries","why":"Local evidence"}],
				"shape":{"one":"seat","why":"One owner"},"threads":[],"entry_points":["seat"],"exit_points":["seat"],"why_entry_exit":"Own the audit"
			}
		});
		let change = |task| {
			serde_json::json!({
				"revision":0, "operations":[{"operation":"append","task":task}]
			})
			.to_string()
		};
		let version = uuid::Uuid::from_u128(1);
		task["dependencies"] = serde_json::json!([{
			"producer":"ledger","result":"receipt","confirmed_by":"conductor","version":version
		}]);
		let document = change(task.clone());
		assert!(plan_names_nodes(&document));
		let summary = approval_summary(&serde_json::json!({"document":document}));
		assert!(summary.contains("aidash://receiver/audit"));
		assert!(summary.contains(&version.to_string()));
		assert!(!summary.contains("Audit the entries"));
		task["topology"]["participants"][0]
			.as_object_mut()
			.unwrap()
			.remove("node");
		task["topology"]["participants"][0]["agent"] = "audit@1.0.0".into();
		assert!(!plan_names_nodes(&change(task)));
		assert!(!plan_names_nodes(
			r#"{"revision":1,"operations":[{"operation":"stop","id":"audit","reason":"No longer needed"}]}"#
		));
	}

	#[test]
	fn conductor_cannot_create_work_outside_the_topology_or_access_memory() {
		for op in [
			"task_create",
			"task_delegate",
			"subnode_create",
			"task_wait",
			"memory_recall",
			"memory_reflect",
			"memory_mutate",
			"deliverable_note",
			"connection_request",
			"duty_list",
		] {
			assert!(!permits(ID, VERSION, op), "{op}");
		}
		for op in TOOLS {
			assert!(permits(ID, VERSION, op));
			assert!(!permits("worker", VERSION, op));
		}
	}
}
