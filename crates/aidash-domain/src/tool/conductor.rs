//! Operations available to the built-in Conductor of a conducted Thread.
pub const ID: &str = "aidash.conductor";
/// The calls that leave a call record in the transaction of their change, so that a
/// stopped worker reads there whether anything was committed (ADR 0258).
pub const RECORDED_CALLS: [&str; 2] = ["goal_propose", "topology_apply"];
pub const VERSION: &str = "0.1.19";
/// Fold Verification (ADR 0271) and the modular Conducting guide with deferred
/// rare schemas (ADR 0268), before a Topology could hold Duties (#1659, ADR 0266)
/// and before retiring mandatory evidence gates (ADR 0274).
pub const MODULAR_GUIDE_VERSION: &str = "0.1.18";
/// Conductor Requests (ADR 0240), before Fold Verification (ADR 0271) and the
/// modular Conducting guide with deferred rare schemas (ADR 0268).
pub const REQUESTS_VERSION: &str = "0.1.17";
/// Decisions about Deliverable Taints and Pilot Gates (ADR 0253), before
/// Conductor Requests (ADR 0240) added `request_reply` and `resolves`.
pub const DECISIONS_VERSION: &str = "0.1.16";
/// The Item Output Folder and the Breaker Hold resume (ADR 0244), before the
/// Conductor decided about Deliverable Taints and Pilot Gates (ADR 0253).
pub const BREAKER_HOLD_VERSION: &str = "0.1.15";
/// Structured media evidence, Queue inputs, and Keyed Asks (ADR 0232, ADR 0239),
/// before the Item Output Folder and the Breaker Hold resume (#1846, #1849).
pub const MEDIA_EVIDENCE_VERSION: &str = "0.1.14";
/// Settlement through Host Return and Orphaned Work (ADR 0216).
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
pub const SUPPORTED_VERSIONS: [&str; 20] = [
	VERSION,
	MODULAR_GUIDE_VERSION,
	REQUESTS_VERSION,
	DECISIONS_VERSION,
	BREAKER_HOLD_VERSION,
	MEDIA_EVIDENCE_VERSION,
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
			| MODULAR_GUIDE_VERSION
			| REQUESTS_VERSION
			| DECISIONS_VERSION
			| BREAKER_HOLD_VERSION
			| MEDIA_EVIDENCE_VERSION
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
			| MODULAR_GUIDE_VERSION
			| REQUESTS_VERSION
			| DECISIONS_VERSION
			| BREAKER_HOLD_VERSION
			| MEDIA_EVIDENCE_VERSION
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

/// The Conductor Request tools (ADR 0240) introduced in 0.1.17.
pub const REQUEST_TOOLS: &[&str] = &["request_reply"];

/// The `human_request` a Conductor with Conductor Requests binds. It adds
/// `uncertain_call`, which asks a person what became of one lost tool call.
/// Every other Agent keeps 1.1.0, the version all Agents require.
pub const LOST_CALL_HUMAN_REQUEST: &str = "1.2.0";

/// Whether a Conductor of `version` uses the modular Conducting guide and
/// deferred rare tools (ADR 0268, ADR 0271).
pub fn uses_modular_guide(version: &str) -> bool {
	matches!(version, VERSION | MODULAR_GUIDE_VERSION)
}

/// Whether a Conductor of `version` takes part in Conductor Requests (ADR
/// 0240): it binds `request_reply`, so its Participants may ask with
/// `conductor_ask` and a request blocks its waits until it is decided. A Card
/// whose Conductor binding predates it keeps the earlier contract.
pub fn supports_conductor_requests(version: &str) -> bool {
	matches!(version, VERSION | MODULAR_GUIDE_VERSION | REQUESTS_VERSION)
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

/// The operations with which a Conductor leads its Card. One that received its
/// work from another Node has only [`TEAM_TOOLS`] of them.
fn leads_card(operation: &str) -> bool {
	TOOLS.contains(&operation)
		|| LEGACY_TOOLS.contains(&operation)
		|| TASK_PLAN_TOOLS.contains(&operation)
		|| REQUEST_TOOLS.contains(&operation)
		|| DECISION_TOOLS.contains(&operation)
		|| matches!(operation, "queue_wave_read" | BREAKER_RESUME)
}

pub fn allows(operation: &str) -> bool {
	leads_card(operation)
		|| matches!(
			operation,
			"thread_read"
				| "human_request"
				| "task_outcome"
				| "thread_observe"
				| "thread_search"
				| "thread_message"
				| "file_search"
				| "file_read"
				| "drive_search"
				| "agent_discover"
		)
}

/// The Conductor resumes its own Work Queue's Breaker Hold. Versions before
/// [`BREAKER_HOLD_VERSION`] do not bind it, and no other agent may resume a hold.
pub const BREAKER_RESUME: &str = "queue_resume";

/// Confirm a reported invalid input as a Deliverable Taint.
pub const TAINT_CONFIRM: &str = "taint_confirm";
/// Accept a Deliverable Taint for named uses.
pub const TAINT_WAIVE: &str = "taint_waive";
/// Take an exit of a Pilot Gate that is open to the Conductor.
pub const PILOT_DECIDE: &str = "pilot_decide";

/// What the Conductor of the Root alone decides (ADR 0253 Sections 3 and 4).
/// Versions before [`DECISIONS_VERSION`] do not bind these tools.
pub const DECISION_TOOLS: &[&str] = &[TAINT_CONFIRM, TAINT_WAIVE, PILOT_DECIDE];

/// Whether `version` can resume a Breaker Hold.
pub fn resumes_breaker(version: &str) -> bool {
	decides_on_results(version) || version == BREAKER_HOLD_VERSION
}

/// Whether `version` decides about Deliverable Taints and Pilot Gates.
pub fn decides_on_results(version: &str) -> bool {
	matches!(
		version,
		VERSION | MODULAR_GUIDE_VERSION | REQUESTS_VERSION | DECISIONS_VERSION
	)
}

/// Conductor operations unavailable to a receiving team with an agreed Goal.
pub fn remote_exclusion(operation: &str) -> Option<&'static str> {
	match operation {
		_ if TEAM_TOOLS.contains(&operation) || !leads_card(operation) => None,
		"goal_propose" => Some("The receiving Conductor keeps the agreed Goal."),
		"topology_search" | "playbook_search" | "playbook_read" => {
			Some("The receiving Conductor designs its own team.")
		}
		"playbook_draft" => Some("A draft belongs to the Thread's home Registry."),
		_ => Some("The receiving Conductor leads its team with topology_apply and work_handoff."),
	}
}

/// A document that names no external Node, External Agent or Duty can be applied
/// without requesting an additional grant approval. A Duty acts as the person the
/// Thread works for, so it needs what `duty_create` needs (#1659). Agent tools and Secrets
/// belong exclusively to Registry definitions (ADR 0193).
///
/// A document that does not pass `decode` grants nothing either: `topology_apply`
/// refuses it with the violated rule, so asking a person to approve it first
/// would only park the Conductor in front of a call that cannot succeed (#1439).
pub fn grants_nothing(document: &str) -> bool {
	crate::topology::decode(document).map_or(true, |doc| {
		doc.duties.is_empty()
			&& doc.participants.iter().all(|p| {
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

/// A planned Node or External Agent seat, or a planned Duty, uses the same
/// exact-call approval as in a Topology (ADR 0193, #1659).
pub fn plan_names_grants(document: &str) -> bool {
	planned_tasks(document)
		.filter_map(|task| task.topology)
		.any(|topology| {
			!topology.duties.is_empty()
				|| topology.participants.iter().any(|seat| {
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
	let mut duties = Vec::new();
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
			// A Duty acts as the requester on its own, so they see all of it.
			duties.extend(topology.duties);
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
		"Approve this receiving team's grants, writing rights and Duties once? {}",
		serde_json::json!({"people":people,"nodes":nodes,"external_agents":external_agents,"writers":writers,"duties":duties,"confirmed_messages":inputs,"call_digest":crate::registry::rules::digest(arguments)})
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
						| MODULAR_GUIDE_VERSION
						| REQUESTS_VERSION
						| DECISIONS_VERSION
						| BREAKER_HOLD_VERSION
						| MEDIA_EVIDENCE_VERSION
						| SETTLEMENT_VERSION
						| MIGRATION_VERSION
						| ASK_VERIFICATION_VERSION
				)
					|| operation != "queue_wave_read")
				&& (resumes_breaker(version) || operation != BREAKER_RESUME)
				&& (decides_on_results(version) || !DECISION_TOOLS.contains(&operation))
				&& (supports_conductor_requests(version) || !REQUEST_TOOLS.contains(&operation)))
				|| (is_intake_version(version)
					&& (crate::registry::bindings::EXPOSURE_TOOLS.contains(&operation)
						|| operation == crate::registry::bindings::SKILL_ASSET_READ)))
	} else {
		!TOOLS.contains(&operation)
			&& !LEGACY_TOOLS.contains(&operation)
			&& !TASK_PLAN_TOOLS.contains(&operation)
			&& !REQUEST_TOOLS.contains(&operation)
			&& operation != BREAKER_RESUME
			&& !DECISION_TOOLS.contains(&operation)
	}
}

/// Apply to every lookup, including explicitly aliased bindings. A narrower
/// Agent scope stays narrower. Admission and snapshot validation share this rule.
pub fn restrict_memory(
	agent: &str,
	operation: &str,
	narrow: &mut crate::registry::bindings::Narrowing,
) -> crate::Result<()> {
	if agent == ID && super::preinstalled::MEMORY_LOOKUP.contains(&operation) {
		let mut permitted = crate::registry::bindings::Narrowing::default();
		permitted
			.scope
			.insert("scope".into(), ["tenant".into(), "node".into()].into());
		*narrow = narrow.intersect(&permitted)?;
	}
	Ok(())
}

/// Argument rules for one version of the Conductor's `goal_propose` tool (#1312).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalProposeMode {
	SavedTopology { allow_latest: bool },
	PlaybooksExactVersion,
	PlaybooksOptionalVersion,
}

impl GoalProposeMode {
	fn pinned(agent_version: &str, tool_version: Option<&str>) -> Self {
		if !uses_playbooks(agent_version) {
			// Only the original 1.0.0 declaration allowed a non-exact selector.
			Self::SavedTopology {
				allow_latest: tool_version == Some("1.0.0"),
			}
		} else if agent_version == PLAYBOOK_VERSION {
			Self::PlaybooksExactVersion
		} else {
			Self::PlaybooksOptionalVersion
		}
	}
}

/// The Run pins the selection contract even if the provider schema cannot compile.
pub fn validate_goal_propose_arguments(
	run: &crate::Run,
	input: &serde_json::Value,
) -> crate::Result<()> {
	let tool_version = run
		.context
		.binding_snapshot
		.as_ref()
		.and_then(|snapshot| {
			snapshot.bindings.iter().find(|binding| {
				binding.excluded_reason.is_none()
					&& binding.identity.id == "aidash.goal_propose"
					&& binding.definition.config["operation"] == "goal_propose"
			})
		})
		.map(|binding| binding.identity.version.as_str());
	validate_goal_propose_with_mode(
		GoalProposeMode::pinned(&run.agent_version, tool_version),
		input,
	)
}

fn validate_goal_propose_with_mode(
	mode: GoalProposeMode,
	input: &serde_json::Value,
) -> crate::Result<()> {
	use crate::Error;
	let object = input
		.as_object()
		.ok_or_else(|| Error::Invalid("invalid arguments: /: expected object".into()))?;
	let (allowed, unexpected) = match mode {
		GoalProposeMode::SavedTopology { .. } => ("saved_topology", "playbooks"),
		GoalProposeMode::PlaybooksExactVersion | GoalProposeMode::PlaybooksOptionalVersion => {
			("playbooks", "saved_topology")
		}
	};
	if object.contains_key(unexpected) {
		return Err(Error::Invalid(format!(
			"invalid arguments: /{unexpected}: unexpected property; use {allowed} or omit it"
		)));
	}
	reject_unexpected_properties(object, "/", &["goal", allowed])?;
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
	let Some(selector) = object.get(allowed).filter(|v| !v.is_null()) else {
		return Ok(());
	};
	match mode {
		GoalProposeMode::SavedTopology { allow_latest } => {
			validate_saved_topology(selector, allow_latest)
		}
		GoalProposeMode::PlaybooksExactVersion => validate_playbooks(selector, true),
		GoalProposeMode::PlaybooksOptionalVersion => validate_playbooks(selector, false),
	}
}

fn validate_saved_topology(value: &serde_json::Value, allow_latest: bool) -> crate::Result<()> {
	use crate::Error;
	let object = value.as_object().ok_or_else(|| {
		Error::Invalid("invalid arguments: /saved_topology: expected object or null".into())
	})?;
	reject_unexpected_properties(object, "/saved_topology", &["id", "version"])?;
	validate_entity_id(object.get("id"), "/saved_topology", "id")?;
	if allow_latest
		&& object
			.get("version")
			.is_some_and(|v| v == crate::registry::LATEST)
	{
		return Ok(());
	}
	validate_exact_semver(
		object.get("version"),
		"/saved_topology",
		"expected an exact semantic version such as 1.2.3 (or omit saved_topology / set it to null when no saved Topology is selected)",
	)
}

fn validate_playbooks(value: &serde_json::Value, exact: bool) -> crate::Result<()> {
	use crate::Error;
	let items = value.as_array().ok_or_else(|| {
		Error::Invalid("invalid arguments: /playbooks: expected array or null".into())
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
		let version = object.get("version");
		if !exact && version.is_none_or(|v| v.is_null() || v == crate::registry::LATEST) {
			continue;
		}
		validate_exact_semver(
			version,
			&path,
			if exact {
				"expected an exact semantic version such as 1.2.3"
			} else {
				"expected latest or an exact semantic version such as 1.2.3"
			},
		)?;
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
	if let Some(super::preinstalled::Preinstalled::Internal(group)) = descriptor.preinstalled() {
		return is_intake_version(version)
			&& group == super::preinstalled::MemoryGroup::Lookup
			&& contract.behavior.effect == super::ToolEffect::ReadOnly;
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
	fn a_written_duty_requires_the_exact_call_to_be_approved() {
		let topology = |duties: serde_json::Value| {
			serde_json::json!({
				"participants":[{"id":"seat","agent":"audit@1.0.0","why":"It audits."}],
				"threads":[],"entry_points":["seat"],"exit_points":["seat"],
				"why_entry_exit":"Own the audit","duties":duties
			})
		};
		let change = |topology: serde_json::Value| {
			serde_json::json!({"revision":0,"operations":[{"operation":"append","task":{
				"id":"audit","deliverable":"The audit","completion_criteria":"Signed result",
				"topology":topology
			}}]})
			.to_string()
		};
		let seat = serde_json::json!([{
			"kind":"seat","id":"watch","why":"The archive appears later.",
			"duty":{"title":"Archive watch","mission":"Report the archive.","conductor":true,"goal":"The archive is filed."}
		}]);
		let standing = serde_json::json!([{
			"kind":"standing","id":"ledger","why":"It files results.",
			"duty":uuid::Uuid::from_u128(7),"send_result":true
		}]);
		let none = topology(serde_json::json!([]));
		assert!(grants_nothing(&none.to_string()));
		assert!(!plan_names_grants(&change(none)));
		for duties in [seat, standing] {
			let document = topology(duties);
			assert!(!grants_nothing(&document.to_string()));
			assert!(plan_names_grants(&change(document.clone())));
			let summary = approval_summary(&serde_json::json!({"document":change(document)}));
			assert!(
				summary.contains("The archive appears later.")
					|| summary.contains(&uuid::Uuid::from_u128(7).to_string()),
				"{summary}"
			);
		}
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
		contract.behavior.effect = ToolEffect::Unsafe(crate::tool::Settles::Person);
		assert!(!permits_tool(ID, VERSION, &descriptor, &contract));
	}

	#[test]
	fn conductor_cannot_create_work_outside_the_topology_or_access_memory() {
		for op in [
			"task_create",
			"task_delegate",
			"subnode_create",
			"task_wait",
			"memory_list",
			"memory_grep",
			"memory_read",
			"memory_amend",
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
	fn a_receiving_conductor_leads_its_team_with_the_tools_a_peer_consents_to() {
		for operation in TOOLS
			.iter()
			.chain(LEGACY_TOOLS)
			.chain(TASK_PLAN_TOOLS)
			.chain(REQUEST_TOOLS)
			.chain(DECISION_TOOLS)
			.chain(&["queue_wave_read", BREAKER_RESUME])
		{
			assert_eq!(
				remote_exclusion(operation).is_none(),
				TEAM_TOOLS.contains(operation),
				"{operation}"
			);
		}
		for operation in ["thread_read", "human_request", "file_read"] {
			assert_eq!(remote_exclusion(operation), None, "{operation}");
		}
	}

	#[test]
	fn work_queue_items_version_keeps_pinned_playbooks_and_threads_versions_supported() {
		assert_eq!(VERSION, "0.1.19");
		assert_eq!(MODULAR_GUIDE_VERSION, "0.1.18");
		assert_eq!(REQUESTS_VERSION, "0.1.17");
		assert_eq!(DECISIONS_VERSION, "0.1.16");
		assert_eq!(BREAKER_HOLD_VERSION, "0.1.15");
		assert_eq!(MEDIA_EVIDENCE_VERSION, "0.1.14");
		assert_eq!(SETTLEMENT_VERSION, "0.1.13");
		assert_eq!(MIGRATION_VERSION, "0.1.12");
		assert_eq!(ASK_VERIFICATION_VERSION, "0.1.11");
		assert_eq!(WORK_QUEUE_ITEMS_VERSION, "0.1.10");
		assert_eq!(DISCOVERY_VERSION, "0.1.9");
		assert_eq!(REGISTRY_VERSION, "0.1.8");
		assert_eq!(PLAYBOOK_VERSION, "0.1.7");
		assert_eq!(THREADS_VERSION, "0.1.6");
		for version in [
			VERSION,
			MODULAR_GUIDE_VERSION,
			REQUESTS_VERSION,
			DECISIONS_VERSION,
			BREAKER_HOLD_VERSION,
			MEDIA_EVIDENCE_VERSION,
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
			MODULAR_GUIDE_VERSION,
			REQUESTS_VERSION,
			DECISIONS_VERSION,
			BREAKER_HOLD_VERSION,
			MEDIA_EVIDENCE_VERSION,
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
						| MODULAR_GUIDE_VERSION
						| REQUESTS_VERSION | DECISIONS_VERSION
						| BREAKER_HOLD_VERSION
						| MEDIA_EVIDENCE_VERSION
						| SETTLEMENT_VERSION
						| MIGRATION_VERSION
						| ASK_VERIFICATION_VERSION
				)
			);
			// Conductors from 0.1.17 answer Conductor Requests (ADR 0240).
			assert_eq!(
				permits(ID, version, "request_reply"),
				supports_conductor_requests(version),
				"{version}"
			);
			assert_eq!(
				supports_conductor_requests(version),
				matches!(version, VERSION | MODULAR_GUIDE_VERSION | REQUESTS_VERSION)
			);
			assert_eq!(
				permits(ID, version, BREAKER_RESUME),
				matches!(
					version,
					VERSION
						| MODULAR_GUIDE_VERSION
						| REQUESTS_VERSION | DECISIONS_VERSION
						| BREAKER_HOLD_VERSION
				)
			);
			for op in DECISION_TOOLS {
				assert_eq!(
					permits(ID, version, op),
					matches!(
						version,
						VERSION | MODULAR_GUIDE_VERSION | REQUESTS_VERSION | DECISIONS_VERSION
					),
					"{version}: {op}"
				);
				assert!(!permits("worker", version, op), "{op}");
			}
		}
		assert!(!permits("worker", VERSION, "request_reply"));
		for op in [
			"queue_delivery_read",
			"queue_delivery_ask",
			"queue_delivery_decide",
			"report_invalid_input",
		] {
			assert!(!permits(ID, VERSION, op), "{op}");
			assert!(permits("worker", VERSION, op), "{op}");
		}
		assert!(permits("worker", VERSION, "queue_wave_read"));
		assert!(!permits("worker", VERSION, BREAKER_RESUME));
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

		let legacy = GoalProposeMode::pinned(REGISTRY_VERSION, Some("1.0.0"));
		let nullable = GoalProposeMode::pinned(REGISTRY_VERSION, Some("1.1.0"));
		let exact = GoalProposeMode::pinned(PLAYBOOK_VERSION, Some("1.2.0"));
		let current = GoalProposeMode::pinned(VERSION, Some("1.3.0"));
		let latest = json!({"goal":"Check.", "saved_topology":{"id":"review","version":"latest"}});
		assert!(validate_goal_propose_with_mode(legacy, &latest).is_ok());
		assert!(validate_goal_propose_with_mode(nullable, &latest).is_err());
		assert!(
			validate_goal_propose_with_mode(
				GoalProposeMode::pinned(REGISTRY_VERSION, None),
				&latest
			)
			.is_err()
		);
		for mode in [legacy, nullable] {
			for valid in [
				json!({"goal": "Check the report."}),
				json!({"goal": "界".repeat(crate::goal::MAX_GOAL_CHARACTERS)}),
				json!({"goal": "Check the report.", "saved_topology": null}),
				json!({"goal": "Check the report.", "saved_topology": {"id": "review_1.0-a", "version": "1.2.3"}}),
				json!({"goal": "Check the report.", "saved_topology": {"id": "review", "version": "2.0.0-rc.1+build.7"}}),
			] {
				assert!(
					validate_goal_propose_with_mode(mode, &valid).is_ok(),
					"{mode:?} rejected {valid}"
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
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3foo"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review"}}),
				json!({"goal": "Check.", "saved_topology": {"version": "1.2.3"}}),
				json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3", "extra": 1}}),
			] {
				assert!(
					validate_goal_propose_with_mode(mode, &invalid).is_err(),
					"{mode:?} accepted {invalid}"
				);
			}
		}

		// An optional selection may be null, but each 1.2.0 reference must be exact.
		for valid in [
			json!({"goal": "Check."}),
			json!({"goal": "Check.", "playbooks": null}),
			json!({"goal": "Check.", "playbooks": []}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "1.2.3"}]}),
		] {
			assert!(
				validate_goal_propose_with_mode(exact, &valid).is_ok(),
				"{valid}"
			);
		}
		for invalid in [
			json!({"goal": "   "}),
			json!({"goal": "Check.", "saved_topology": null}),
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
				validate_goal_propose_with_mode(exact, &invalid).is_err(),
				"{invalid}"
			);
		}

		// Strict provider placeholders are allowed for optional fields.
		for valid in [
			json!({"goal": "Check."}),
			json!({"goal": "Check.", "playbooks": []}),
			json!({"goal": "Check.", "playbooks": [{"id": "review"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "latest"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "2.0.0-rc.1+build.7"}]}),
			json!({"goal": "Check.", "playbooks": null}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": null}]}),
		] {
			assert!(validate_goal_propose_with_mode(current, &valid).is_ok());
		}
		for invalid in [
			json!({"goal": "Check.", "saved_topology": {"id": "review", "version": "1.2.3"}}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": ""}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "   "}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "2.x"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "review", "version": "1.2.3foo"}]}),
			json!({"goal": "Check.", "playbooks": [{"id": "", "version": "latest"}]}),
		] {
			assert!(
				validate_goal_propose_with_mode(current, &invalid).is_err(),
				"{invalid}"
			);
		}
	}
}
