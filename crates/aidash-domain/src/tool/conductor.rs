//! Operations available to the built-in Conductor of a conducted Thread.
pub const ID: &str = "aidash.conductor";
pub const VERSION: &str = "0.1.15";
/// Typed page evidence and independent reading receipts, before Conductor
/// Requests (ADR 0240) added `request_reply` and `resolves`.
pub const READING_VERSION: &str = "0.1.14";
pub const SETTLEMENT_VERSION: &str = "0.1.13";
/// Topology Migration planning (ADR 0213), before held-work settlement
/// through Host Return and Orphaned Work (ADR 0216).
pub const MIGRATION_VERSION: &str = "0.1.12";
/// Post-delivery Ask verification (ADR 0212), before Topology Migration.
pub const ASK_VERIFICATION_VERSION: &str = "0.1.11";
/// Per-item Work Queue execution, before post-delivery Ask verification.
pub const WORK_QUEUE_ITEMS_VERSION: &str = "0.1.10";
/// Playbooks with Registry selection and cross-Node discovery, before per-item
/// Work Queue execution.
pub const DISCOVERY_VERSION: &str = "0.1.9";
/// The earlier Registry selection release using saved Topologies.
pub const REGISTRY_VERSION: &str = "0.1.8";
/// The pinned Playbooks release, before Registry selection and per-item Work
/// Queue execution.
pub const PLAYBOOK_VERSION: &str = "0.1.7";
/// The first Conductor using written Threads.
pub const THREADS_VERSION: &str = "0.1.6";
pub const QUEUE_SIZING_VERSION: &str = "0.1.5";
/// The first release with deferred page reading for request intake. Kept with
/// its own guide text so Runs and Registry rows pinned to it stay valid.
pub const INTAKE_VERSION: &str = "0.1.4";
pub const TOPOLOGY_VERSION: &str = "0.1.3";
pub const TASK_PLAN_TOOLS: &[&str] = &[
	"task_plan_read",
	"task_plan_apply",
	"task_plan_confirm",
	"task_plan_reject",
	"task_plan_observe",
	"team_stop",
];
pub const HANDOFF_VERSION: &str = "0.1.2";
pub const PLANNING_VERSION: &str = "0.1.1";
pub const PREVIOUS_VERSION: &str = "0.1.0";
pub const SUPPORTED_VERSIONS: [&str; 16] = [
	VERSION,
	READING_VERSION,
	SETTLEMENT_VERSION,
	MIGRATION_VERSION,
	ASK_VERIFICATION_VERSION,
	WORK_QUEUE_ITEMS_VERSION,
	DISCOVERY_VERSION,
	REGISTRY_VERSION,
	PLAYBOOK_VERSION,
	THREADS_VERSION,
	QUEUE_SIZING_VERSION,
	INTAKE_VERSION,
	TOPOLOGY_VERSION,
	HANDOFF_VERSION,
	PLANNING_VERSION,
	PREVIOUS_VERSION,
];

pub fn supports_version(version: &str) -> bool {
	SUPPORTED_VERSIONS.contains(&version)
}

/// Versions with Playbook tools (`playbook_search`, `playbook_read`, `playbook_draft`).
/// Registry selection (`0.1.8`) was developed alongside Playbooks; its earlier
/// guide still uses the saved Topology tools.
pub fn uses_playbooks(version: &str) -> bool {
	matches!(
		version,
		VERSION
			| READING_VERSION
			| SETTLEMENT_VERSION
			| MIGRATION_VERSION
			| ASK_VERIFICATION_VERSION
			| WORK_QUEUE_ITEMS_VERSION
			| DISCOVERY_VERSION
			| PLAYBOOK_VERSION
	)
}

/// Versions with deferred exposure, the Task Plan and request-intake tools.
pub fn is_intake_version(version: &str) -> bool {
	matches!(
		version,
		VERSION
			| READING_VERSION
			| SETTLEMENT_VERSION
			| MIGRATION_VERSION
			| ASK_VERIFICATION_VERSION
			| WORK_QUEUE_ITEMS_VERSION
			| DISCOVERY_VERSION
			| REGISTRY_VERSION
			| PLAYBOOK_VERSION
			| THREADS_VERSION
			| QUEUE_SIZING_VERSION
			| INTAKE_VERSION
	)
}

/// The Conductor Request tools (ADR 0240) only the current version binds.
pub const REQUEST_TOOLS: &[&str] = &["request_reply"];

/// Whether a Conductor of `version` takes part in Conductor Requests (ADR
/// 0240): it binds `request_reply`, so its Participants may ask with
/// `conductor_ask` and a request blocks its waits until it is decided. A Card
/// whose Conductor binding predates it keeps the earlier contract.
pub fn supports_conductor_requests(version: &str) -> bool {
	version == VERSION
}

/// The tools the current Conductor version binds. `playbook_search` and
/// `playbook_read` replace the former `topology_search` (contract section 3).
pub const TOOLS: &[&str] = &[
	"goal_propose",
	"playbook_search",
	"playbook_read",
	"playbook_draft",
	"topology_check",
	"topology_apply",
	"work_handoff",
];

/// The tools the pinned earlier Conductor versions bound. Their declarations
/// must keep their exact bytes, so they keep `topology_search`.
pub const LEGACY_TOOLS: &[&str] = &[
	"goal_propose",
	"topology_search",
	"topology_check",
	"topology_apply",
	"work_handoff",
];

/// The tools one Conductor version binds.
pub fn tools_for(version: &str) -> &'static [&'static str] {
	if uses_playbooks(version) {
		TOOLS
	} else {
		LEGACY_TOOLS
	}
}

/// Operations a peer must consent to for a receiving team.
pub const TEAM_TOOLS: &[&str] = &["topology_check", "topology_apply", "work_handoff"];

pub fn allows(operation: &str) -> bool {
	TOOLS.contains(&operation)
		|| LEGACY_TOOLS.contains(&operation)
		|| TASK_PLAN_TOOLS.contains(&operation)
		|| REQUEST_TOOLS.contains(&operation)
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
				| "queue_wave_read"
		)
}

/// Conductor operations unavailable to a receiving team with an agreed Goal.
pub fn remote_exclusion(operation: &str) -> Option<&'static str> {
	match operation {
		"goal_propose" => Some("The receiving Conductor keeps the agreed Goal."),
		"topology_search" | "playbook_search" | "playbook_read" => {
			Some("The receiving Conductor designs its own team.")
		}
		"playbook_draft" => Some("A draft belongs to the Thread's home Registry."),
		_ => None,
	}
}

/// A document that names no external Node or External Agent can be applied
/// without requesting an additional grant approval. Agent tools and Secrets
/// belong exclusively to Registry definitions (ADR 0193).
///
/// A document that does not pass `decode` grants nothing either: `topology_apply`
/// refuses it with the violated rule, so asking a person to approve it first
/// would only park the Conductor in front of a call that cannot succeed (#1439).
pub fn grants_nothing(document: &str) -> bool {
	crate::topology::decode(document).map_or(true, |doc| {
		doc.participants.iter().all(|p| {
			matches!(
				p,
				crate::topology::Participant::Agent { .. }
					| crate::topology::Participant::Person { .. }
			)
		})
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

#[derive(Debug, PartialEq, Eq)]
pub struct PersonAssignment {
	pub task: Option<String>,
	pub seat: String,
	pub person: String,
}

/// Extract the actual people named by an apply call, including replacements.
pub fn person_assignments(document: &str, planned: bool) -> Vec<PersonAssignment> {
	let mut people = Vec::new();
	let mut collect = |task: Option<String>, team: crate::topology::Topology| {
		for participant in team.participants {
			if let crate::topology::Participant::Person { id, person, .. } = participant {
				people.push(PersonAssignment {
					task: task.clone(),
					seat: id,
					person,
				});
			}
		}
	};
	if planned {
		for task in planned_tasks(document) {
			if let Some(team) = task.topology {
				collect(Some(task.id), team);
			}
		}
	} else if let Ok(team) = crate::topology::decode(document) {
		collect(None, team);
	}
	people
}

/// A planned Node or External Agent seat uses the same exact-call approval as
/// a Topology seat (ADR 0193).
pub fn plan_names_grants(document: &str) -> bool {
	planned_tasks(document)
		.filter_map(|task| task.topology)
		.any(|topology| {
			topology.participants.iter().any(|seat| {
				matches!(
					seat,
					crate::topology::Participant::Node { .. }
						| crate::topology::Participant::ExternalAgent { .. }
				)
			})
		})
}

/// The requester approves the exact call. Private instructions and discussions
/// of the receiving Card are never copied into that approval.
pub fn approval_summary(arguments: &serde_json::Value) -> String {
	use crate::topology::Participant;
	let mut people = std::collections::BTreeSet::new();
	let mut nodes = std::collections::BTreeSet::new();
	let mut external_agents = std::collections::BTreeSet::new();
	let mut writers = std::collections::BTreeMap::new();
	let mut inputs = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
	if let Some(document) = arguments["document"].as_str() {
		let plans =
			planned_tasks(document).filter_map(|task| Some((task.topology?, task.dependencies)));
		let ordinary = crate::topology::decode(document)
			.ok()
			.map(|doc| (doc, Vec::new()));
		for (topology, dependencies) in ordinary.into_iter().chain(plans) {
			// Writing rights are part of what the requester approves: whose notes
			// each Thread accepts. Adding a writer needs this approval (ADR 0193).
			for thread in &topology.threads {
				writers.insert(thread.id.clone(), thread.writers.clone());
			}
			for participant in topology.participants {
				match participant {
					Participant::Node { id, node, .. } => {
						if topology.entry_points.contains(&id) {
							let versions = dependencies
								.iter()
								.filter_map(|dependency| dependency.version);
							inputs.entry(node.clone()).or_default().extend(versions);
						}
						nodes.insert(node);
					}
					Participant::ExternalAgent { external_agent, .. } => {
						external_agents.insert(external_agent);
					}
					Participant::Person { person, .. } => {
						people.insert(person);
					}
					Participant::Agent { .. } => {}
				}
			}
		}
	}
	inputs.retain(|_, versions| !versions.is_empty());
	format!(
		"Approve this receiving team's grants and writing rights once? {}",
		serde_json::json!({"people":people,"nodes":nodes,"external_agents":external_agents,"writers":writers,"confirmed_messages":inputs,"call_digest":crate::registry::rules::digest(arguments)})
	)
}

/// Check the resolved operation, independent of the name advertised to a model.
pub fn permits(agent: &str, version: &str, operation: &str) -> bool {
	if agent == ID {
		supports_version(version)
			&& ((allows(operation)
				// Each version keeps the tool set it was declared with.
				&& if uses_playbooks(version) {
					operation != "topology_search"
				} else {
					!matches!(operation, "playbook_search" | "playbook_read" | "playbook_draft")
				}
				&& (matches!(
					version,
					VERSION
						| READING_VERSION
						| SETTLEMENT_VERSION
						| MIGRATION_VERSION
						| ASK_VERIFICATION_VERSION
				)
					|| operation != "queue_wave_read")
				&& (supports_conductor_requests(version) || !REQUEST_TOOLS.contains(&operation)))
				|| (is_intake_version(version)
					&& (crate::registry::bindings::EXPOSURE_TOOLS.contains(&operation)
						|| operation == crate::registry::bindings::SKILL_ASSET_READ)))
	} else {
		!TOOLS.contains(&operation)
			&& !LEGACY_TOOLS.contains(&operation)
			&& !TASK_PLAN_TOOLS.contains(&operation)
			&& !REQUEST_TOOLS.contains(&operation)
	}
}

/// A Preinstalled binding must be read-only for every call the descriptor
/// permits. Argument-dependent effects, such as Web request, fail closed.
pub fn permits_tool(
	agent: &str,
	version: &str,
	descriptor: &super::providers::ToolDescriptor,
	contract: &super::ToolContract,
) -> bool {
	if agent != ID {
		return permits(agent, version, &descriptor.operation);
	}
	match descriptor.preinstalled_effect() {
		Some(effect) => {
			is_intake_version(version)
				&& descriptor.tier != super::providers::ToolTier::Provider
				&& effect == super::ToolEffect::ReadOnly
				&& contract.behavior.effect == super::ToolEffect::ReadOnly
		}
		None => {
			super::providers::core_provider(&descriptor.operation)
				== Some(descriptor.provider.as_str())
				&& permits(agent, version, &descriptor.operation)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_receiving_approval_names_the_onward_node_without_copying_private_instructions() {
		let node = "aidash://receiver/peer";
		let document = serde_json::json!({"participants":[{"id":"exit","node":node,"why":"supplier"}],"threads":[],"entry_points":["exit"],"exit_points":["exit"],"why_entry_exit":"supplier"});
		let args = serde_json::json!({"document":document.to_string()});
		let summary = approval_summary(&args);
		assert!(summary.contains(node));
		assert!(summary.contains(&crate::registry::rules::digest(&args)));
	}

	#[test]
	fn a_document_that_will_be_refused_asks_no_person_first() {
		// A Node seat needs an approval; the same seat in a document the
		// validation refuses does not, because the refusal grants nothing.
		let node = "aidash://receiver/peer";
		let valid = serde_json::json!({"participants":[{"id":"exit","node":node,"why":"supplier"}],"threads":[],"entry_points":["exit"],"exit_points":["exit"],"why_entry_exit":"supplier"});
		assert!(!grants_nothing(&valid.to_string()));
		let mut refused = valid.clone();
		refused["unknown_field"] = serde_json::json!(true);
		assert!(crate::topology::decode(&refused.to_string()).is_err());
		assert!(grants_nothing(&refused.to_string()));
		assert!(grants_nothing("not json"));
	}

	#[test]
	fn a_planned_node_seat_requires_the_exact_call_to_be_approved() {
		let mut task = serde_json::json!({
			"id":"audit", "deliverable":"The audit", "completion_criteria":"Signed result",
			"topology":{
				"participants":[{"id":"seat","node":"aidash://receiver/audit","why":"Local evidence"}],
				"threads":[],"entry_points":["seat"],"exit_points":["seat"],"why_entry_exit":"Own the audit"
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
		assert!(plan_names_grants(&document));
		let summary = approval_summary(&serde_json::json!({"document":document}));
		assert!(summary.contains("aidash://receiver/audit"));
		assert!(summary.contains(&version.to_string()));
		assert!(!summary.contains("Signed result"));
		task["topology"]["participants"][0]
			.as_object_mut()
			.unwrap()
			.remove("node");
		task["topology"]["participants"][0]["agent"] = "audit@1.0.0".into();
		assert!(!plan_names_grants(&change(task)));
		assert!(!plan_names_grants(
			r#"{"revision":1,"operations":[{"operation":"stop","id":"audit","reason":"No longer needed"}]}"#
		));
	}

	#[test]
	fn only_read_only_preinstalled_tools_can_be_bound_to_the_new_conductor() {
		use crate::tool::{
			ToolEffect,
			providers::{research_contract, research_descriptor},
		};
		let descriptor = research_descriptor("aidash://test", "research.page@1", "fetch").unwrap();
		let mut contract = research_contract(crate::research::Operation::Fetch);
		assert!(permits_tool(ID, VERSION, &descriptor, &contract));
		assert!(!permits_tool(ID, TOPOLOGY_VERSION, &descriptor, &contract));
		contract.behavior.effect = ToolEffect::Unsafe;
		assert!(!permits_tool(ID, VERSION, &descriptor, &contract));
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

	#[test]
	fn work_queue_items_version_keeps_pinned_playbooks_and_threads_versions_supported() {
		assert_eq!(VERSION, "0.1.15");
		assert_eq!(READING_VERSION, "0.1.14");
		assert_eq!(MIGRATION_VERSION, "0.1.12");
		assert_eq!(ASK_VERIFICATION_VERSION, "0.1.11");
		assert_eq!(WORK_QUEUE_ITEMS_VERSION, "0.1.10");
		assert_eq!(DISCOVERY_VERSION, "0.1.9");
		assert_eq!(REGISTRY_VERSION, "0.1.8");
		assert_eq!(PLAYBOOK_VERSION, "0.1.7");
		assert_eq!(THREADS_VERSION, "0.1.6");
		for version in [
			VERSION,
			READING_VERSION,
			SETTLEMENT_VERSION,
			MIGRATION_VERSION,
			ASK_VERIFICATION_VERSION,
			WORK_QUEUE_ITEMS_VERSION,
			DISCOVERY_VERSION,
			REGISTRY_VERSION,
			PLAYBOOK_VERSION,
			THREADS_VERSION,
		] {
			assert!(supports_version(version), "{version}");
			assert!(is_intake_version(version), "{version}");
		}
		for version in [
			VERSION,
			READING_VERSION,
			SETTLEMENT_VERSION,
			MIGRATION_VERSION,
			ASK_VERIFICATION_VERSION,
			WORK_QUEUE_ITEMS_VERSION,
			DISCOVERY_VERSION,
			PLAYBOOK_VERSION,
		] {
			assert!(uses_playbooks(version), "{version}");
			assert_eq!(tools_for(version), TOOLS, "{version}");
			for op in TOOLS.iter().chain(TASK_PLAN_TOOLS) {
				assert!(permits(ID, version, op), "{version}: {op}");
			}
			assert!(!permits(ID, version, "topology_search"), "{version}");
			assert_eq!(
				permits(ID, version, "queue_wave_read"),
				matches!(
					version,
					VERSION
						| READING_VERSION | SETTLEMENT_VERSION
						| MIGRATION_VERSION
						| ASK_VERIFICATION_VERSION
				)
			);
			// Only the current Conductor answers Conductor Requests (ADR 0240).
			assert_eq!(
				permits(ID, version, "request_reply"),
				version == VERSION,
				"{version}"
			);
			assert_eq!(supports_conductor_requests(version), version == VERSION);
		}
		assert!(!permits("worker", VERSION, "request_reply"));
		for op in ["queue_delivery_read", "queue_delivery_decide"] {
			assert!(!permits(ID, VERSION, op), "{op}");
			assert!(permits("worker", VERSION, op), "{op}");
		}
		assert!(permits("worker", VERSION, "queue_wave_read"));
		for version in [REGISTRY_VERSION, THREADS_VERSION] {
			assert!(!uses_playbooks(version), "{version}");
			assert_eq!(tools_for(version), LEGACY_TOOLS, "{version}");
			for op in LEGACY_TOOLS.iter().chain(TASK_PLAN_TOOLS) {
				assert!(permits(ID, version, op), "{version}: {op}");
			}
			for op in ["playbook_search", "playbook_read", "playbook_draft"] {
				assert!(!permits(ID, version, op), "{version}: {op}");
			}
		}
	}
}
