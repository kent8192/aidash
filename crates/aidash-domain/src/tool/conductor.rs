//! Operations available to the built-in Conductor of a conducted Thread.
pub const ID: &str = "aidash.conductor";
pub const VERSION: &str = "0.1.13";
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
pub const SUPPORTED_VERSIONS: [&str; 14] = [
	VERSION,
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
					VERSION | MIGRATION_VERSION | ASK_VERIFICATION_VERSION
				)
					|| operation != "queue_wave_read"))
				|| (is_intake_version(version)
					&& (crate::registry::bindings::EXPOSURE_TOOLS.contains(&operation)
						|| operation == crate::registry::bindings::SKILL_ASSET_READ)))
	} else {
		!TOOLS.contains(&operation)
			&& !LEGACY_TOOLS.contains(&operation)
			&& !TASK_PLAN_TOOLS.contains(&operation)
	}
}

/// Argument rules for one version of the Conductor's `goal_propose` tool (#1312).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalProposeMode {
	/// Legacy `saved_topology` (`1.0.0` unconstrained and `1.1.0` nullable schemas).
	LegacySavedTopology,
	/// Playbooks requiring an exact SemVer `version` (`1.2.0` / Conductor `0.1.7`).
	PlaybooksExactVersion,
	/// Playbooks allowing omitted `version`, `"latest"`, or exact SemVer (`1.3.0+`).
	PlaybooksOptionalVersion { allow_null_version: bool },
}

impl GoalProposeMode {
	/// Determine the `goal_propose` contract from a Conductor version.
	pub fn from_conductor_version(agent_version: &str) -> Self {
		if !uses_playbooks(agent_version) {
			Self::LegacySavedTopology
		} else if agent_version == PLAYBOOK_VERSION {
			Self::PlaybooksExactVersion
		} else {
			Self::PlaybooksOptionalVersion {
				allow_null_version: false,
			}
		}
	}

	/// Infer the `goal_propose` contract from its tool parameter schema,
	/// including nullable wrappers produced for strict providers.
	/// Returns `None` when the schema declares neither `playbooks` nor `saved_topology`.
	pub fn from_schema(schema: &serde_json::Value) -> Option<Self> {
		let properties = schema.get("properties")?.as_object()?;
		if let Some(playbooks) = properties.get("playbooks") {
			let array_schema = unwrap_non_null_branch(playbooks);
			let items_schema = array_schema.get("items").map(unwrap_non_null_branch);
			let requires_version = items_schema
				.and_then(|items| items.get("required"))
				.and_then(serde_json::Value::as_array)
				.is_some_and(|required| required.iter().any(|field| field == "version"));
			if requires_version {
				Some(Self::PlaybooksExactVersion)
			} else {
				let allow_null_version = items_schema
					.and_then(|items| items.get("properties"))
					.and_then(|props| props.get("version"))
					.is_some_and(schema_allows_null);
				Some(Self::PlaybooksOptionalVersion { allow_null_version })
			}
		} else if properties.contains_key("saved_topology") {
			Some(Self::LegacySavedTopology)
		} else {
			None
		}
	}
}

/// Validate `goal_propose` arguments against the tool schema the model was shown,
/// even when that schema omits field constraints (`1.0.0`) or fails to compile (#1312).
pub fn validate_goal_propose_arguments(
	schema: &serde_json::Value,
	input: &serde_json::Value,
) -> crate::Result<()> {
	let allow_null_playbooks = schema
		.get("properties")
		.and_then(|props| props.get("playbooks"))
		.is_some_and(schema_allows_null);
	validate_goal_propose_inner(
		GoalProposeMode::from_schema(schema),
		allow_null_playbooks,
		input,
	)
}

/// Validate `goal_propose` arguments against an explicit tool mode (#1312).
pub fn validate_goal_propose_with_mode(
	mode: GoalProposeMode,
	allow_null_playbooks: bool,
	input: &serde_json::Value,
) -> crate::Result<()> {
	validate_goal_propose_inner(Some(mode), allow_null_playbooks, input)
}

fn validate_goal_propose_inner(
	mode: Option<GoalProposeMode>,
	allow_null_playbooks: bool,
	input: &serde_json::Value,
) -> crate::Result<()> {
	use crate::Error;
	let object = input
		.as_object()
		.ok_or_else(|| Error::Invalid("invalid arguments: /: expected object".into()))?;
	match mode {
		Some(GoalProposeMode::LegacySavedTopology) => {
			if object.contains_key("playbooks") {
				return Err(Error::Invalid(
					"invalid arguments: /playbooks: unexpected property; use saved_topology or omit it".into(),
				));
			}
			reject_unexpected_properties(object, "/", &["goal", "saved_topology"])?;
		}
		Some(
			GoalProposeMode::PlaybooksExactVersion
			| GoalProposeMode::PlaybooksOptionalVersion { .. },
		) => {
			if object.contains_key("saved_topology") {
				return Err(Error::Invalid(
					"invalid arguments: /saved_topology: unexpected property; use playbooks or omit it".into(),
				));
			}
			reject_unexpected_properties(object, "/", &["goal", "playbooks"])?;
		}
		None => {
			if object.contains_key("saved_topology") && object.contains_key("playbooks") {
				return Err(Error::Invalid(
					"invalid arguments: /: saved_topology and playbooks cannot be combined".into(),
				));
			}
			reject_unexpected_properties(object, "/", &["goal", "saved_topology", "playbooks"])?;
		}
	}
	match object.get("goal") {
		Some(serde_json::Value::String(goal)) => {
			if crate::goal::validate_goal(Some(goal)).is_err() {
				return Err(Error::Invalid(
					"invalid arguments: /goal: expected non-empty text".into(),
				));
			}
			if goal.chars().count() > crate::goal::MAX_GOAL_CHARACTERS {
				return Err(Error::Invalid(format!(
					"invalid arguments: /goal: expected at most {} characters",
					crate::goal::MAX_GOAL_CHARACTERS
				)));
			}
		}
		Some(_) => {
			return Err(Error::Invalid(
				"invalid arguments: /goal: expected string".into(),
			));
		}
		None => {
			return Err(Error::Invalid(
				"invalid arguments: /: missing required property \"goal\"".into(),
			));
		}
	}
	if let Some(saved_topology) = object.get("saved_topology") {
		validate_saved_topology(saved_topology)?;
	}
	if let Some(playbooks) = object.get("playbooks") {
		let playbook_mode = match mode {
			Some(
				exact_or_optional @ (GoalProposeMode::PlaybooksExactVersion
				| GoalProposeMode::PlaybooksOptionalVersion { .. }),
			) => exact_or_optional,
			None => GoalProposeMode::PlaybooksOptionalVersion {
				allow_null_version: false,
			},
			Some(GoalProposeMode::LegacySavedTopology) => unreachable!("rejected above"),
		};
		validate_playbooks(playbooks, playbook_mode, allow_null_playbooks)?;
	}
	Ok(())
}

fn validate_saved_topology(value: &serde_json::Value) -> crate::Result<()> {
	use crate::Error;
	if value.is_null() {
		return Ok(());
	}
	let object = value.as_object().ok_or_else(|| {
		Error::Invalid("invalid arguments: /saved_topology: expected object or null".into())
	})?;
	reject_unexpected_properties(object, "/saved_topology", &["id", "version"])?;
	validate_entity_id(object.get("id"), "/saved_topology", "id")?;
	validate_exact_semver(
		object.get("version"),
		"/saved_topology",
		"expected an exact semantic version such as 1.2.3 (or omit saved_topology / set it to null when no saved Topology is selected)",
	)
}

fn validate_playbooks(
	value: &serde_json::Value,
	mode: GoalProposeMode,
	allow_null_playbooks: bool,
) -> crate::Result<()> {
	use crate::Error;
	if value.is_null() {
		if allow_null_playbooks {
			return Ok(());
		}
		return Err(Error::Invalid(
			"invalid arguments: /playbooks: expected array".into(),
		));
	}
	let items = value.as_array().ok_or_else(|| {
		Error::Invalid(if allow_null_playbooks {
			"invalid arguments: /playbooks: expected array or null".into()
		} else {
			"invalid arguments: /playbooks: expected array".into()
		})
	})?;
	if items.len() > crate::threads::playbooks::MAX_ITEMS {
		return Err(Error::Invalid(format!(
			"invalid arguments: /playbooks: expected at most {} items",
			crate::threads::playbooks::MAX_ITEMS
		)));
	}
	for (index, item) in items.iter().enumerate() {
		let path = format!("/playbooks/{index}");
		let object = item
			.as_object()
			.ok_or_else(|| Error::Invalid(format!("invalid arguments: {path}: expected object")))?;
		reject_unexpected_properties(object, &path, &["id", "version"])?;
		validate_entity_id(object.get("id"), &path, "id")?;
		match (mode, object.get("version")) {
			(GoalProposeMode::PlaybooksExactVersion, version) => {
				validate_exact_semver(
					version,
					&path,
					"expected an exact semantic version such as 1.2.3",
				)?;
			}
			(GoalProposeMode::PlaybooksOptionalVersion { .. }, None) => {}
			(
				GoalProposeMode::PlaybooksOptionalVersion {
					allow_null_version: true,
				},
				Some(serde_json::Value::Null),
			) => {}
			(
				GoalProposeMode::PlaybooksOptionalVersion { .. },
				Some(serde_json::Value::String(v)),
			) if v == crate::registry::LATEST || semver::Version::parse(v).is_ok() => {}
			(
				GoalProposeMode::PlaybooksOptionalVersion { .. },
				Some(serde_json::Value::String(_)),
			) => {
				return Err(Error::Invalid(format!(
					"invalid arguments: {path}/version: expected latest or an exact semantic version such as 1.2.3"
				)));
			}
			(GoalProposeMode::PlaybooksOptionalVersion { allow_null_version }, Some(_)) => {
				let expected = if allow_null_version {
					"string or null"
				} else {
					"string"
				};
				return Err(Error::Invalid(format!(
					"invalid arguments: {path}/version: expected {expected}"
				)));
			}
			(GoalProposeMode::LegacySavedTopology, _) => unreachable!("playbooks mode only"),
		}
	}
	Ok(())
}

fn validate_entity_id(
	value: Option<&serde_json::Value>,
	parent_path: &str,
	field: &str,
) -> crate::Result<()> {
	use crate::Error;
	match value {
		Some(serde_json::Value::String(id)) if is_valid_entity_id(id) => Ok(()),
		Some(serde_json::Value::String(_)) => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}/{field}: expected a non-empty identifier matching ^[A-Za-z0-9][A-Za-z0-9._-]*$"
		))),
		Some(_) => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}/{field}: expected string"
		))),
		None => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}: missing required property \"{field}\""
		))),
	}
}

fn validate_exact_semver(
	value: Option<&serde_json::Value>,
	parent_path: &str,
	hint: &str,
) -> crate::Result<()> {
	use crate::Error;
	match value {
		Some(serde_json::Value::String(version)) if semver::Version::parse(version).is_ok() => {
			Ok(())
		}
		Some(serde_json::Value::String(_)) => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}/version: {hint}"
		))),
		Some(_) => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}/version: expected string"
		))),
		None => Err(Error::Invalid(format!(
			"invalid arguments: {parent_path}: missing required property \"version\""
		))),
	}
}

fn reject_unexpected_properties(
	object: &serde_json::Map<String, serde_json::Value>,
	path: &str,
	allowed: &[&str],
) -> crate::Result<()> {
	let unexpected = object
		.keys()
		.filter(|key| !allowed.contains(&key.as_str()))
		.cloned()
		.collect::<Vec<_>>();
	if unexpected.is_empty() {
		return Ok(());
	}
	Err(crate::Error::Invalid(format!(
		"invalid arguments: {path}: unexpected properties {}",
		unexpected.join(", ")
	)))
}

fn is_valid_entity_id(id: &str) -> bool {
	let mut bytes = id.bytes();
	bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
		&& bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn schema_allows_null(schema: &serde_json::Value) -> bool {
	schema.get("type") == Some(&serde_json::Value::String("null".into()))
		|| schema
			.get("type")
			.and_then(serde_json::Value::as_array)
			.is_some_and(|types| types.iter().any(|kind| kind == "null"))
		|| schema
			.get("anyOf")
			.and_then(serde_json::Value::as_array)
			.is_some_and(|branches| branches.iter().any(schema_allows_null))
		|| schema
			.get("oneOf")
			.and_then(serde_json::Value::as_array)
			.is_some_and(|branches| branches.iter().any(schema_allows_null))
}

fn unwrap_non_null_branch(schema: &serde_json::Value) -> &serde_json::Value {
	for keyword in ["anyOf", "oneOf"] {
		if let Some(branches) = schema.get(keyword).and_then(serde_json::Value::as_array)
			&& let Some(branch) = branches.iter().find(|branch| {
				branch.get("type") != Some(&serde_json::Value::String("null".into()))
			}) {
			return branch;
		}
	}
	schema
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
		assert_eq!(VERSION, "0.1.13");
		assert_eq!(MIGRATION_VERSION, "0.1.12");
		assert_eq!(ASK_VERIFICATION_VERSION, "0.1.11");
		assert_eq!(WORK_QUEUE_ITEMS_VERSION, "0.1.10");
		assert_eq!(DISCOVERY_VERSION, "0.1.9");
		assert_eq!(REGISTRY_VERSION, "0.1.8");
		assert_eq!(PLAYBOOK_VERSION, "0.1.7");
		assert_eq!(THREADS_VERSION, "0.1.6");
		for version in [
			VERSION,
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
					VERSION | MIGRATION_VERSION | ASK_VERIFICATION_VERSION
				)
			);
		}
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

	#[test]
	fn goal_propose_validator_enforces_version_aware_semantic_rules() {
		use serde_json::json;

		let legacy_1_0_0 = json!({
			"type": "object",
			"properties": {
				"goal": {"type": "string", "minLength": 1, "maxLength": 4000},
				"saved_topology": {
					"type": "object",
					"properties": {"id": {"type": "string"}, "version": {"type": "string"}},
					"required": ["id", "version"],
					"additionalProperties": false
				}
			},
			"required": ["goal"],
			"additionalProperties": false
		});
		let legacy_1_1_0 = json!({
			"type": "object",
			"properties": {
				"goal": {"type": "string", "minLength": 1, "maxLength": 4000},
				"saved_topology": {
					"anyOf": [
						{
							"type": "object",
							"properties": {
								"id": {"type": "string", "minLength": 1, "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]*$"},
								"version": {"type": "string", "minLength": 1, "pattern": "^[0-9]+[.][0-9]+[.][0-9]+"}
							},
							"required": ["id", "version"],
							"additionalProperties": false
						},
						{"type": "null"}
					]
				}
			},
			"required": ["goal"],
			"additionalProperties": false
		});
		let playbooks_1_2_0 = json!({
			"type": "object",
			"properties": {
				"goal": {"type": "string", "minLength": 1, "maxLength": 4000},
				"playbooks": {
					"type": "array",
					"maxItems": 3,
					"items": {
						"type": "object",
						"properties": {
							"id": {"type": "string", "minLength": 1, "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]*$"},
							"version": {"type": "string", "minLength": 1, "pattern": "^[0-9]+[.][0-9]+[.][0-9]+"}
						},
						"required": ["id", "version"],
						"additionalProperties": false
					}
				}
			},
			"required": ["goal"],
			"additionalProperties": false
		});
		let playbooks_1_3_0_decl = json!({
			"type": "object",
			"properties": {
				"goal": {"type": "string", "minLength": 1, "maxLength": 4000},
				"playbooks": {
					"type": "array",
					"maxItems": 3,
					"items": {
						"type": "object",
						"properties": {
							"id": {"type": "string", "minLength": 1},
							"version": {"type": "string", "minLength": 1}
						},
						"required": ["id"],
						"additionalProperties": false
					}
				}
			},
			"required": ["goal"],
			"additionalProperties": false
		});
		let playbooks_1_3_0_spec = json!({
			"type": "object",
			"properties": {
				"goal": {"type": "string", "minLength": 1, "maxLength": 4000},
				"playbooks": {
					"anyOf": [
						{
							"type": "array",
							"maxItems": 3,
							"items": {
								"type": "object",
								"properties": {
									"id": {"type": "string", "minLength": 1},
									"version": {"anyOf": [{"type": "string", "minLength": 1}, {"type": "null"}]}
								},
								"required": ["id"],
								"additionalProperties": false
							}
						},
						{"type": "null"}
					]
				}
			},
			"required": ["goal"],
			"additionalProperties": false
		});
		let uncompilable_legacy = json!({
			"type": "no-such-type",
			"properties": {"goal": {"type": "string"}, "saved_topology": {"type": "object"}}
		});
		let uncompilable_bare = json!({"type": "no-such-type"});

		// Legacy 1.0.0, 1.1.0, and uncompilable legacy schemas.
		for schema in [&legacy_1_0_0, &legacy_1_1_0, &uncompilable_legacy] {
			for valid in [
				json!({"goal": "Check the report."}),
				json!({"goal": "界".repeat(crate::goal::MAX_GOAL_CHARACTERS)}),
				json!({"goal": "Check the report.", "saved_topology": null}),
				json!({"goal": "Check the report.", "saved_topology": {"id": "review_1.0-a", "version": "1.2.3"}}),
				json!({"goal": "Check the report.", "saved_topology": {"id": "review", "version": "2.0.0-rc.1+build.7"}}),
			] {
				assert!(
					validate_goal_propose_arguments(schema, &valid).is_ok(),
					"{schema} rejected {valid}"
				);
			}
			for invalid in [
				json!("not an object"),
				json!({}),
				json!({"goal": ""}),
				json!({"goal": "   \n\t"}),
				json!({"goal": "界".repeat(crate::goal::MAX_GOAL_CHARACTERS + 1)}),
				json!({"goal": "Check.", "extra": true}),
				json!({"goal": "Check.", "playbooks": []}),
				json!({"goal": "Check.", "playbooks": null}),
				json!({"goal": "Check.", "saved_topology": ""}),
				json!({"goal": "Check.", "saved_topology": {"id": "", "version": ""}}),
				json!({"goal": "Check.", "saved_topology": {"id": "   ", "version": "1.2.3"}}),
				json!({"goal": "Check.", "saved_topology": {"id": ".hidden", "version": "1.2.3"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "   "}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "latest"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3foo"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review"}}),
				json!({"goal": "Check.", "saved_topology": {"version": "1.2.3"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3", "extra": 1}}),
			] {
				assert!(
					validate_goal_propose_arguments(schema, &invalid).is_err(),
					"{schema} accepted {invalid}"
				);
			}
		}

		// Playbooks 1.2.0 requires exact SemVer version and rejects null playbooks.
		for valid in [
			json!({"goal": "Check."}),
			json!({"goal": "Check.", "playbooks": []}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "1.2.3"}]}),
		] {
			assert!(
				validate_goal_propose_arguments(&playbooks_1_2_0, &valid).is_ok(),
				"{valid}"
			);
		}
		for invalid in [
			json!({"goal": "   "}),
			json!({"goal": "Check.", "saved_topology": null}),
			json!({"goal": "Check.", "playbooks": null}),
			json!({"goal": "Check.", "playbooks": [{"id": "review"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": null}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": ""}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "latest"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "2.x"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "", "version": "1.2.3"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "1.2.3", "extra": 1}]}),
			json!({"goal": "Check.", "playbooks": [
				{"id": "a", "version": "1.0.0"},
				{"id": "b", "version": "1.0.0"},
				{"id": "c", "version": "1.0.0"},
				{"id": "d", "version": "1.0.0"}
			]}),
		] {
			assert!(
				validate_goal_propose_arguments(&playbooks_1_2_0, &invalid).is_err(),
				"{invalid}"
			);
		}

		// Playbooks 1.3.0+ allows omitted, latest, exact SemVer, and null only when schema permits it.
		for valid in [
			json!({"goal": "Check."}),
			json!({"goal": "Check.", "playbooks": []}),
			json!({"goal": "Check.", "playbooks": [{"id": "review"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "latest"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "2.0.0-rc.1+build.7"}]}),
		] {
			assert!(validate_goal_propose_arguments(&playbooks_1_3_0_decl, &valid).is_ok());
			assert!(validate_goal_propose_arguments(&playbooks_1_3_0_spec, &valid).is_ok());
		}
		assert!(
			validate_goal_propose_arguments(
				&playbooks_1_3_0_decl,
				&json!({"goal": "Check.", "playbooks": null})
			)
			.is_err()
		);
		assert!(
			validate_goal_propose_arguments(
				&playbooks_1_3_0_spec,
				&json!({"goal": "Check.", "playbooks": null})
			)
			.is_ok()
		);
		assert!(
			validate_goal_propose_arguments(
				&playbooks_1_3_0_decl,
				&json!({"goal": "Check.", "playbooks": [{"id": "review", "version": null}]})
			)
			.is_err()
		);
		assert!(
			validate_goal_propose_arguments(
				&playbooks_1_3_0_spec,
				&json!({"goal": "Check.", "playbooks": [{"id": "review", "version": null}]})
			)
			.is_ok()
		);
		for invalid in [
			json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3"}}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": ""}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "   "}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "2.x"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "1.2.3foo"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "", "version": "latest"}]}),
		] {
			assert!(
				validate_goal_propose_arguments(&playbooks_1_3_0_spec, &invalid).is_err(),
				"{invalid}"
			);
		}

		// Bare uncompilable schema still rejects blank goals, combined keys, and malformed refs.
		assert!(
			validate_goal_propose_arguments(&uncompilable_bare, &json!({"goal": "Check."})).is_ok()
		);
		for invalid in [
			json!({"goal": "   "}),
			json!({"goal": "Check.", "saved_topology": {"id": "", "version": ""}}),
			json!({"goal": "Check.", "playbooks": [{"id": "", "version": ""}]}),
			json!({"goal": "Check.", "saved_topology": null, "playbooks": []}),
		] {
			assert!(
				validate_goal_propose_arguments(&uncompilable_bare, &invalid).is_err(),
				"{invalid}"
			);
		}

		// Mode resolution from Conductor versions.
		assert_eq!(
			GoalProposeMode::from_conductor_version(REGISTRY_VERSION),
			GoalProposeMode::LegacySavedTopology
		);
		assert_eq!(
			GoalProposeMode::from_conductor_version(PLAYBOOK_VERSION),
			GoalProposeMode::PlaybooksExactVersion
		);
		assert_eq!(
			GoalProposeMode::from_conductor_version(VERSION),
			GoalProposeMode::PlaybooksOptionalVersion {
				allow_null_version: false
			}
		);
		assert!(
			validate_goal_propose_with_mode(
				GoalProposeMode::PlaybooksOptionalVersion {
					allow_null_version: false
				},
				true,
				&json!({"goal": "Check.", "playbooks": null})
			)
			.is_ok()
		);
	}
}
