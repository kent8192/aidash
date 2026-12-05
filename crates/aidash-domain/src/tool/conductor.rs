//! Operations available to the built-in Conductor of a conducted Thread.
pub const ID: &str = "aidash.conductor";
pub const VERSION: &str = "0.1.3";
pub const HANDOFF_VERSION: &str = "0.1.2";
pub const PLANNING_VERSION: &str = "0.1.1";
pub const PREVIOUS_VERSION: &str = "0.1.0";
pub const SUPPORTED_VERSIONS: [&str; 4] =
	[VERSION, HANDOFF_VERSION, PLANNING_VERSION, PREVIOUS_VERSION];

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
	crate::topology::decode(document).is_ok_and(|doc| doc.participants.iter().all(|p| matches!(p,
		crate::topology::Participant::Agent { tools, secrets, .. } | crate::topology::Participant::Person { tools, secrets, .. } | crate::topology::Participant::Draft { tools, secrets, .. } if tools.is_empty() && secrets.is_empty())))
}

/// The requester approves the exact call. Private roles, instructions, and discussions
/// of the receiving Card are never copied into that approval.
pub fn approval_summary(arguments: &serde_json::Value) -> String {
	use crate::topology::Participant;
	let mut nodes = std::collections::BTreeSet::new();
	let mut tools = std::collections::BTreeSet::new();
	let mut secrets = std::collections::BTreeSet::new();
	if let Some(doc) = arguments["document"]
		.as_str()
		.and_then(|d| crate::topology::decode(d).ok())
	{
		for p in doc.participants {
			let (t, s) = match p {
				Participant::Node {
					node,
					tools,
					secrets,
					..
				} => {
					nodes.insert(node);
					(tools, secrets)
				}
				Participant::Agent { tools, secrets, .. }
				| Participant::Person { tools, secrets, .. }
				| Participant::Draft { tools, secrets, .. } => (tools, secrets),
			};
			tools.extend(t);
			secrets.extend(s);
		}
	}
	format!(
		"Approve this receiving team's grants once? {}",
		serde_json::json!({"nodes":nodes,"tools":tools,"secrets":secrets,"call_digest":crate::registry::rules::digest(arguments)})
	)
}

/// Check the resolved operation, independent of the name advertised to a model.
pub fn permits(agent: &str, version: &str, operation: &str) -> bool {
	if agent == ID {
		supports_version(version) && allows(operation)
	} else {
		!TOOLS.contains(&operation)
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
