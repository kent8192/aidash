//! Release-pinned Conductor and the Skill it reads on its first turn.
use aidash_domain::registry::{
	Entry,
	bindings::{QualifiedRef, builtin_agents},
};
pub use aidash_domain::tool::conductor::{
	ASK_VERIFICATION_VERSION, BREAKER_HOLD_VERSION, DECISIONS_VERSION, DISCOVERY_VERSION, ID,
	INTAKE_VERSION, MEDIA_EVIDENCE_VERSION, MIGRATION_VERSION, MODULAR_GUIDE_VERSION,
	PLAYBOOK_VERSION, QUEUE_SIZING_VERSION, REGISTRY_VERSION, REQUESTS_VERSION, SETTLEMENT_VERSION,
	THREADS_VERSION, TOPOLOGY_VERSION, VERSION, WORK_QUEUE_ITEMS_VERSION,
};
use aidash_domain::{
	exposure::ExposurePolicy,
	tool::conductor::{
		BREAKER_RESUME, DECISION_TOOLS, HANDOFF_VERSION, LOST_CALL_HUMAN_REQUEST, PLANNING_VERSION,
		REQUEST_TOOLS, TASK_PLAN_TOOLS, decides_on_results, resumes_breaker,
		supports_conductor_requests, tools_for, uses_modular_guide,
	},
};
use serde_json::json;
pub const GUIDE: &str = "aidash.conducting-guide";

/// Rare Conductor tools kept Discoverable (`"exposure": "deferred"`) on the
/// modular Conductor (`VERSION`) and loaded via `capability_load` on demand.
pub const DEFERRED_TOOLS: &[&str] = &[
	"task_plan_reject",
	"task_plan_confirm",
	"task_plan_observe",
	"queue_wave_read",
	BREAKER_RESUME,
	"team_stop",
	"playbook_draft",
];

/// Historical default tools eligible for removal in pre-`deferred@1` releases (`0.1.3`), kept only so
/// `conductor@0.1.3` keeps its published `remove_default` and SHA-256 bytes.
const LEGACY_DEFAULT_TOOLS: &[&str] = &[
	"connection_request",
	"thread_observe",
	"thread_search",
	"task_wait",
	"file_search",
	"drive_search",
	"drive_copy",
	"file_read",
	"task_create",
	"task_delegate",
	"agent_discover",
	"deliverable_note",
	"thread_message",
	"attachment_copy",
	"duty_create",
	"duty_list",
	"duty_update",
	"duty_delete",
];

/// Every pinned Conductor this release declares, newest first. Registry
/// reads, startup seeding and Run-only subjects all use this list.
pub(super) const INSTALLED: [&str; 16] = [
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
];

pub(super) fn installed_definitions(node: &str) -> crate::Result<Vec<Entry>> {
	let mut entries = Vec::with_capacity(2 * INSTALLED.len());
	for version in INSTALLED {
		entries.extend(definitions_for_version(node, version)?);
	}
	Ok(entries)
}

/// These versions can still be named by an upgraded Registry. Keep them
/// out of fresh installations, discovery defaults and Run-only subjects.
pub(super) fn historical_definitions(node: &str) -> crate::Result<Vec<Entry>> {
	let mut entries = Vec::new();
	for version in aidash_domain::tool::conductor::SUPPORTED_VERSIONS {
		if !INSTALLED.contains(&version) {
			entries.extend(definitions_for_version(node, version)?);
		}
	}
	Ok(entries)
}

pub fn definitions(node: &str) -> crate::Result<[Entry; 2]> {
	definitions_for_version(node, VERSION)
}

/// The current guide's replacements for the 0.1.10 text (#1846, #1849).
/// Item output now lives in the Item Output Folder inside the Item Task's
/// Thread, and a Breaker Hold replaces the cancelling circuit breaker.
const ITEM_OUTPUT_REPLACEMENTS: [(&str, &str); 2] = [
	(
		"under its own Item Task and `/work/queues/<queue>/<item_id>/`, with Participant Tasks started on demand and reused within the item.",
		"under its own Item Task, with Participant Tasks started on demand and reused within the item. The item instruction names its Item Output Folder. Results written there Fold with the item, so whoever reads them next finds them there.",
	),
	(
		"you wake when the circuit breaker trips,",
		"you wake when a Breaker Hold starts,",
	),
];

const SETTLEMENT_ANCHOR: &str = "When work returns, compare the exact confirmed results with the current Goal. If the Goal is met, give your final answer with the result and checks. If more work is ready, commit its next group. If a decision requires the person, ask them. Report unresolved conditions as unresolved. When an environment fails, inspect the outcome and the conditions for a safe retry before requesting more work.\n";

pub(super) fn definitions_for_version(node: &str, version: &str) -> crate::Result<[Entry; 2]> {
	let guide = if uses_modular_guide(version) {
		let instructions = if version == VERSION {
			format!(
				"{}\n{}",
				include_str!("conducting-guide-core.md"),
				include_str!("conducting-duties.md")
			)
		} else {
			include_str!("conducting-guide-core.md").to_owned()
		};
		let work_queue_ref = if version == MODULAR_GUIDE_VERSION {
			include_str!("conducting-ref-work-queue-acceptance-0.1.18.md")
		} else {
			include_str!("conducting-ref-work-queue-acceptance.md")
		};
		json!({
			"id": GUIDE,
			"kind": "skill",
			"version": version,
			"name": {"en": "Conducting guide"},
			"description": {"en": "Settle a request, choose its team and judge the result."},
			"tags": ["system"],
			"languages": [],
			"capabilities": [],
			"schema": {},
			"config": {
				"instructions": instructions,
				"files": [
					{
						"path": "references/topology-migration.md",
						"content": include_str!("conducting-ref-topology-migration.md")
					},
					{
						"path": "references/breaker-hold.md",
						"content": include_str!("conducting-ref-breaker-hold.md")
					},
					{
						"path": "references/work-queue-acceptance.md",
						"content": work_queue_ref
					},
					{
						"path": "references/graph-view-edits.md",
						"content": include_str!("conducting-ref-graph-view-edits.md")
					},
					{
						"path": "references/back-pass-examples.md",
						"content": include_str!("conducting-ref-back-pass-examples.md")
					}
				]
			}
		})
	} else {
		let guide_text = include_str!("conducting-guide.md");
		let mut instructions = if matches!(
			version,
			REQUESTS_VERSION
				| DECISIONS_VERSION
				| BREAKER_HOLD_VERSION
				| MEDIA_EVIDENCE_VERSION
				| SETTLEMENT_VERSION
				| MIGRATION_VERSION
				| ASK_VERIFICATION_VERSION
				| WORK_QUEUE_ITEMS_VERSION
		) {
			let guide = include_str!("conducting-guide-0.1.10.txt");
			if matches!(
				version,
				REQUESTS_VERSION
					| DECISIONS_VERSION
					| BREAKER_HOLD_VERSION
					| MEDIA_EVIDENCE_VERSION
					| SETTLEMENT_VERSION
			) {
				// Held-work settlement follows the paragraph on returned work (ADR 0216).
				let (before, after) = guide
					.split_once(SETTLEMENT_ANCHOR)
					.expect("the Conducting guide explains returned work");
				let mut guide = format!(
					"{before}{SETTLEMENT_ANCHOR}\n{}{after}",
					include_str!("conducting-settlement.md")
				);
				if resumes_breaker(version) {
					for (old, new) in ITEM_OUTPUT_REPLACEMENTS {
						guide = guide.replacen(old, new, 1);
					}
				}
				guide
			} else {
				guide.to_owned()
			}
		} else if matches!(version, DISCOVERY_VERSION | REGISTRY_VERSION) {
			// Only the current Registry guide uses written Threads. Preserve
			// the earlier Registry guide and all pre-Registry releases.
			let guide = if version == DISCOVERY_VERSION {
				include_str!("conducting-guide-0.1.7.txt")
			} else {
				include_str!("conducting-guide-0.1.4.txt")
			};
			guide
				.replace("include up to three exact Playbook references in `goal_propose`.", "include up to three Playbook references in `goal_propose`. Use the versions you read. Omit a version in `playbook_read` or `goal_propose` to select the newest approved stable version.")
				.replace("version written `id@version`", "by its Registry name")
				.replace("`id@version`", "`id`")
				.replace("exactly one reference field: `agent`, `external_agent`, `person`, or `node`.", "one reference: `agent`, `external_agent`, `person`, or `node`. A Node seat may also name a visible `agent` on that Node.")
				.replace("Its Conductor chooses its model and team.", "With `node` alone, its Conductor chooses its model and team. Add `agent` beside `node` to name one Agent that Node shows as visible.")
				.replace("## Check before you create", include_str!("conducting-registry-selection.md").trim_end())
		} else if version == PLAYBOOK_VERSION {
			include_str!("conducting-guide-0.1.7.txt").to_owned()
		} else if version == THREADS_VERSION {
			include_str!("conducting-guide-0.1.6.txt").to_owned()
		} else if version == QUEUE_SIZING_VERSION {
			include_str!("conducting-guide-0.1.5.txt").to_owned()
		} else if version == INTAKE_VERSION {
			include_str!("conducting-guide-0.1.4.txt").to_owned()
		} else if matches!(
			version,
			TOPOLOGY_VERSION | HANDOFF_VERSION | PLANNING_VERSION
		) {
			let (intro, choices) = guide_text
				.split_once("## Choose the structure\n")
				.expect("the Conducting guide has a selection section");
			let (_, remainder) = choices
				.split_once("## Write the Topology document\n")
				.expect("the Conducting guide has a Topology format section");
			let mut plan = include_str!("conducting-plan.txt").to_owned();
			if version == TOPOLOGY_VERSION {
				let (_, examples) = plan
					.split_once("## Recommended Topologies for concrete tasks")
					.expect("the planning guide has Topology examples");
				plan = format!(
					"{}\n## Recommended Topologies for concrete tasks{examples}",
					include_str!("conducting-task-planning.md"),
				);
			}
			if matches!(version, TOPOLOGY_VERSION | HANDOFF_VERSION) {
				let (format_intro, format_rest) = remainder
					.split_once("## People, External Agents and other Nodes")
					.expect("the Conducting guide explains addressed questions");
				format!(
					"{intro}{plan}\n{}\n## Write the Topology document\n{format_intro}{}\n## People, External Agents and other Nodes{format_rest}",
					include_str!("conducting-handoffs.md"),
					include_str!("conducting-thread-example.md"),
				)
			} else {
				format!("{intro}{plan}\n## Write the Topology document\n{remainder}")
			}
		} else {
			guide_text.to_owned()
		};
		if matches!(version, DISCOVERY_VERSION | REGISTRY_VERSION) {
			instructions = instructions.replace(
				"Give it a Node address when you want to look on another Node.",
				"Leave the Node out to search every Node you can reach. Give a full Node address to search only there. You can narrow a search by capability, bound Skill, tag, language or model.",
			);
		}
		if matches!(
			version,
			REGISTRY_VERSION | QUEUE_SIZING_VERSION | INTAKE_VERSION
		) {
			instructions.push_str(include_str!("conducting-request-research.md"));
		}
		if matches!(
			version,
			REQUESTS_VERSION
				| DECISIONS_VERSION
				| BREAKER_HOLD_VERSION
				| MEDIA_EVIDENCE_VERSION
				| SETTLEMENT_VERSION
				| MIGRATION_VERSION
				| ASK_VERIFICATION_VERSION
		) {
			instructions.push_str("\n## Check downstream acceptance\nUse queue_wave_read with the queue and the host-assigned wave ID. A completed item can have undecided, held or rejected deliveries. If a later Goal needs specific recipients to accept, declare load_balancing[].acceptance with recipients and optional require_evidence. Never put that condition in the sending item's completion criteria. Only the recipient can use queue_delivery_read and queue_delivery_decide. An answered Ask establishes routing, not correctness. Act on a blocked requirement by revising the plan.\n");
		}
		if matches!(
			version,
			REQUESTS_VERSION
				| DECISIONS_VERSION
				| BREAKER_HOLD_VERSION
				| MEDIA_EVIDENCE_VERSION
				| SETTLEMENT_VERSION
				| MIGRATION_VERSION
		) {
			instructions.push_str(r#"
## Plan work migration across Topologies
Reconsider the team on a material change, blocked work or repeated failure. Weigh handoff cost, time and quality. Let Work Queues scale first.
Use topology_check to inspect work_pieces. Supply migration with a unique id, reason, new evidence and mappings. Repeat an id only for an identical retry. Map changed work only. Resolve select_holder with empty sources before applying explicit source IDs. Cover all units on splits, explain duplicates with overlap_reason, and give a retire_reason for empty destinations. Retirement never satisfies a Goal.
Honor Graph View mappings and migration_mode. In automatic mode obtain approval for new rights, disclosures or irreversible loss. In approval_required mode obtain it for each change. Keep a fixed team until the requester permits a change. Only the requester can set approve_migration. Keep private material out of handoffs.
"#);
		}
		if matches!(
			version,
			REQUESTS_VERSION | DECISIONS_VERSION | BREAKER_HOLD_VERSION | MEDIA_EVIDENCE_VERSION
		) {
			instructions.push_str("\nUse one structured media input per item for $input. Independent reading needs a drive source with node and path. Readers submit the same structured source and page privately.\n");
		}
		if resumes_breaker(version) {
			instructions.push('\n');
			instructions.push_str(include_str!("conducting-breaker-hold.md"));
		}
		if decides_on_results(version) {
			instructions.push('\n');
			instructions.push_str(include_str!("conducting-invalid-inputs.md"));
		}
		if supports_conductor_requests(version) {
			instructions.push_str(include_str!("conducting-requests.md"));
		}
		json!({"id":GUIDE,"kind":"skill","version":version,
			"name":{"en":"Conducting guide"},"description":{"en":"Settle a request, choose its team and judge the result."},
			"tags":["system"],"languages":[],"capabilities":[],"schema":{},
			"config":{"instructions":instructions}})
	};
	let mut bindings = vec![
		json!({"kind":"skill","target":{"registry_deployment":node,"id":GUIDE,"version":version}}),
	];
	let mut exposure: Option<ExposurePolicy> = None;
	let mut plan_tools: &[&str] = &[];
	if aidash_domain::tool::conductor::is_intake_version(version) {
		exposure = Some(ExposurePolicy::Deferred);
		plan_tools = TASK_PLAN_TOOLS;
		bindings[0]["exposure"] = json!("eager");
		bindings.push(json!({"kind":"tool","target":builtin_agents::page_target(node)}));
		bindings.extend(
			builtin_agents::connector_targets(&QualifiedRef {
				registry_deployment: node.into(),
				id: ID.into(),
				version: version.into(),
			})
			.map(|target| json!({"kind":"tool","target":target})),
		);
	}
	let wave_read: &[&str] = if matches!(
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
	) {
		&["queue_wave_read"]
	} else {
		&[]
	};
	let breaker: &[&str] = if resumes_breaker(version) {
		&[BREAKER_RESUME]
	} else {
		&[]
	};
	let decisions: &[&str] = if decides_on_results(version) {
		DECISION_TOOLS
	} else {
		&[]
	};
	// Conductors from 0.1.17 answer Conductor Requests (ADR 0240).
	// It also asks people about lost calls, so it pins that `human_request`.
	let request_tools = supports_conductor_requests(version)
		.then(|| REQUEST_TOOLS.iter().chain(&["human_request"]))
		.into_iter()
		.flatten();
	for &name in tools_for(version)
		.iter()
		.chain(plan_tools)
		.chain(wave_read)
		.chain(breaker)
		.chain(decisions)
		.chain(request_tools)
	{
		let mut target = QualifiedRef::builtin(node, name);
		if name == "human_request" {
			target.version = LOST_CALL_HUMAN_REQUEST.into();
		}
		// Every earlier Conductor keeps the documents before Duties (1.5.0), one
		// before Fold Verification and the modular guide keeps 1.4.0, and one
		// before Conductor Requests keeps those declarations; the pins below
		// restore older ones still.
		if version != VERSION
			&& let Some(prior) = crate::tools::conductor::version_before_duties(name)
		{
			target.version = prior.into();
		}
		if !uses_modular_guide(version) && matches!(name, "topology_check" | "task_plan_apply") {
			target.version = "1.4.0".into();
		}
		if !supports_conductor_requests(version)
			&& let Some(prior) = crate::tools::conductor::version_before_requests(name)
		{
			target.version = prior.into();
		}
		if name == "task_plan_apply"
			&& matches!(
				version,
				SETTLEMENT_VERSION
					| MIGRATION_VERSION
					| ASK_VERIFICATION_VERSION
					| WORK_QUEUE_ITEMS_VERSION
					| DISCOVERY_VERSION
			) {
			target.version = "1.2.0".into();
		}
		if matches!(version, SETTLEMENT_VERSION | MIGRATION_VERSION) {
			if matches!(name, "topology_check" | "topology_apply") {
				target.version = "1.3.0".into();
			}
		} else if matches!(
			version,
			ASK_VERIFICATION_VERSION | WORK_QUEUE_ITEMS_VERSION | DISCOVERY_VERSION
		) {
			if matches!(name, "topology_check" | "topology_apply") {
				target.version = "1.2.0".into();
			}
		} else if version == PLAYBOOK_VERSION {
			match name {
				"goal_propose" => target.version = "1.2.0".into(),
				"playbook_read" => target.version = "1.0.0".into(),
				"topology_check" | "topology_apply" | "task_plan_apply" => {
					target.version = "1.1.0".into()
				}
				_ => {}
			}
		} else if !matches!(
			version,
			VERSION
				| MODULAR_GUIDE_VERSION
				| REQUESTS_VERSION
				| DECISIONS_VERSION
				| BREAKER_HOLD_VERSION
				| MEDIA_EVIDENCE_VERSION
		) {
			match name {
				"goal_propose" => target.version = "1.1.0".into(),
				"topology_check" | "topology_apply" | "task_plan_apply" => {
					target.version = "1.0.0".into()
				}
				_ => {}
			}
		}
		let mut binding = json!({"kind":"tool","target":target,"alias":name});
		if exposure.is_some() {
			binding["exposure"] = json!(if uses_modular_guide(version)
				&& DEFERRED_TOOLS.contains(&name)
			{
				"deferred"
			} else {
				"eager"
			});
		}
		bindings.push(binding);
	}
	let defaults: Vec<&str> = match exposure.as_ref() {
		Some(policy) => policy.default_tools(),
		None => LEGACY_DEFAULT_TOOLS.to_vec(),
	};
	let removed: Vec<_> = defaults
		.into_iter()
		.filter(|op| !aidash_domain::tool::conductor::permits(ID, version, op))
		.collect();
	let mut agent = json!({"id":ID,"kind":"agent","version":version,
		"name":{"en":"Conductor","ja":"コンダクター"},"description":{"en":"Settle a request and judge the work done for its requester."},
		"tags":["system"],"languages":[],"capabilities":[],"schema":{},
		"config":{"instructions":"Respond in the person's language from your first message. Follow the conducting guide. Never do the work yourself: settle the request, choose who does it, hand the work over, and judge what comes back.",
			"bindings":bindings,"remove_default":removed}});
	if let Some(exposure) = exposure {
		agent["config"]["exposure"] = serde_json::to_value(exposure)?;
	}
	Ok([
		serde_json::from_value(guide)?,
		super::agent_definition(agent)?,
	])
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{registry::bindings::BindingOrigin, tool::conductor::PREVIOUS_VERSION};

	#[test]
	fn the_guide_examples_parse_as_the_documents_they_show() {
		let [guide, _] = definitions("aidash://test").unwrap();
		let instructions = guide.config["instructions"].as_str().unwrap();
		fn guide_example<'a>(text: &'a str, marker: &str) -> &'a str {
			let (_, rest) = text
				.split_once(marker)
				.expect("the guide shows this example");
			rest.split_once('`')
				.expect("the example ends with a backtick")
				.0
		}
		let change = guide_example(instructions, "in an `operation` field: `");
		serde_json::from_str::<aidash_domain::topology::task_plan::Change>(change).unwrap();
		let work_queue_ref = guide.config["files"]
			.as_array()
			.unwrap()
			.iter()
			.find(|file| file["path"] == "references/work-queue-acceptance.md")
			.unwrap()["content"]
			.as_str()
			.unwrap();
		let source = guide_example(work_queue_ref, "For example: `\"source\": ");
		serde_json::from_str::<aidash_domain::topology::QueueSource>(source).unwrap();
	}

	#[test]
	fn the_intake_version_keeps_its_own_guide_and_the_same_tools() {
		let [current_guide, current] =
			definitions_for_version("aidash://test", QUEUE_SIZING_VERSION).unwrap();
		let [intake_guide, mut intake] =
			definitions_for_version("aidash://test", INTAKE_VERSION).unwrap();
		assert_eq!(
			aidash_domain::registry::rules::digest(&json!(intake_guide)),
			"sha256:404ed78cba4cf164a694e48c26c190a4cd05c54119661ad15a2a4cc0e3f41b06"
		);
		assert_ne!(
			intake_guide.config["instructions"],
			current_guide.config["instructions"]
		);
		let guide = &mut intake.config["bindings"][0]["target"];
		assert_eq!(guide["id"], GUIDE);
		assert_eq!(guide["version"], intake_guide.version);
		guide["version"] = json!(current_guide.version);
		assert_eq!(intake.config, current.config);
	}

	#[test]
	fn discovering_across_nodes_does_not_change_published_conductor_pins() {
		let node = "aidash://test";
		for (version, discovery, goal) in [
			(THREADS_VERSION, "1.2.0", "1.1.0"),
			(PLAYBOOK_VERSION, "1.2.0", "1.2.0"),
			(REGISTRY_VERSION, "1.3.0", "1.1.0"),
			(DISCOVERY_VERSION, "1.3.0", "1.3.0"),
			(WORK_QUEUE_ITEMS_VERSION, "1.3.0", "1.3.0"),
			(ASK_VERIFICATION_VERSION, "1.3.0", "1.3.0"),
			(MIGRATION_VERSION, "1.3.0", "1.3.0"),
			(SETTLEMENT_VERSION, "1.3.0", "1.3.0"),
			(BREAKER_HOLD_VERSION, "1.3.0", "1.3.0"),
			(DECISIONS_VERSION, "1.3.0", "1.3.0"),
			(REQUESTS_VERSION, "1.3.0", "1.3.0"),
			(MODULAR_GUIDE_VERSION, "1.3.0", "1.3.0"),
			(VERSION, "1.3.0", "1.3.0"),
		] {
			let [_, mut agent] = definitions_for_version(node, version).unwrap();
			let bindings = agent.normalized_bindings(node).unwrap();
			for (id, expected) in [
				("aidash.agent_discover", discovery),
				("aidash.goal_propose", goal),
			] {
				let versions: Vec<_> = bindings
					.iter()
					.filter(|b| b.binding.target.id == id)
					.map(|b| b.binding.target.version.as_str())
					.collect();
				assert_eq!(versions, [expected], "{version} {id}");
			}
			agent.normalize_agent(node).unwrap();
			assert_eq!(agent.normalized_bindings(node).unwrap(), bindings);
		}
	}

	#[test]
	fn page_reading_is_deferred_and_the_existing_guide_stays_resident() {
		let [guide, agent] =
			definitions_for_version("aidash://test", BREAKER_HOLD_VERSION).unwrap();
		let text = guide.config["instructions"].as_str().unwrap();
		let [old, _] = definitions_for_version("aidash://test", WORK_QUEUE_ITEMS_VERSION).unwrap();
		assert_eq!(
			old.config["instructions"],
			include_str!("conducting-guide-0.1.10.txt")
		);
		let [ask_verification, _] =
			definitions_for_version("aidash://test", ASK_VERIFICATION_VERSION).unwrap();
		let ask_text = ask_verification.config["instructions"].as_str().unwrap();
		assert!(ask_text.starts_with(include_str!("conducting-guide-0.1.10.txt")));
		assert!(ask_text.contains("## Check downstream acceptance"));
		assert!(!ask_text.contains("## Plan work migration across Topologies"));
		let [migration, _] = definitions_for_version("aidash://test", MIGRATION_VERSION).unwrap();
		let migration_text = migration.config["instructions"].as_str().unwrap();
		assert!(migration_text.starts_with(ask_text));
		assert!(!migration_text.contains("## Follow a Participant’s final message"));
		// The held-work settlement release only inserts its section (ADR 0216).
		let [settlement, _] = definitions_for_version("aidash://test", SETTLEMENT_VERSION).unwrap();
		let settlement_text = settlement.config["instructions"].as_str().unwrap();
		assert_eq!(
			settlement_text,
			migration_text.replacen(
				SETTLEMENT_ANCHOR,
				&format!(
					"{SETTLEMENT_ANCHOR}\n{}",
					include_str!("conducting-settlement.md")
				),
				1
			)
		);
		// 0.1.15 names the Item Output Folder and explains the Breaker Hold,
		// after the media input of 0.1.14. Each replaced sentence occurs once in the pinned text.
		let mut expected = settlement_text.to_owned();
		for (old, new) in ITEM_OUTPUT_REPLACEMENTS {
			assert_eq!(expected.matches(old).count(), 1, "{old}");
			expected = expected.replacen(old, new, 1);
		}
		let [media, _] = definitions_for_version("aidash://test", MEDIA_EVIDENCE_VERSION).unwrap();
		let media_input = media.config["instructions"]
			.as_str()
			.unwrap()
			.strip_prefix(settlement_text)
			.unwrap();
		assert!(media_input.contains("structured media input"));
		expected.push_str(media_input);
		expected.push('\n');
		expected.push_str(include_str!("conducting-breaker-hold.md"));
		assert_eq!(text, expected);
		assert!(!text.contains("/work/queues/"));
		assert!(!text.contains("circuit breaker"));
		assert!(text.contains("Item Output Folder"));
		assert!(text.contains("queue_resume"));
		assert!(text.contains("`completion_message_id`"));
		assert!(text.contains("Orphaned Work"));
		assert!(text.contains("## Plan work migration across Topologies"));
		assert!(text.contains("work_pieces"));
		assert!(text.contains("migration_mode"));
		assert!(text.contains("approve_migration"));
		assert!(text.contains("select_holder"));
		assert!(text.contains("overlap_reason"));
		assert!(text.contains("retire_reason"));
		assert!(text.contains("queue_wave_read"));
		assert!(text.contains("Leave the Node out to search every Node you can reach."));
		assert!(text.contains("A Node seat may also name a visible `agent` on that Node."));
		assert!(text.contains("Omit a version in `playbook_read` or `goal_propose`"));
		assert!(text.contains("`playbook_draft`"));
		assert!(!text.contains("saved_topology"));
		assert!(text.contains("### How to write each example with Threads"));
		assert_eq!(
			text.matches("| Task | Example structure and Participant count | Why it fits |")
				.count(),
			2
		);
		let [discovery_guide, _] =
			definitions_for_version("aidash://test", DISCOVERY_VERSION).unwrap();
		let discovery_text = discovery_guide.config["instructions"].as_str().unwrap();
		assert!(discovery_text.contains("Leave the Node out to search every Node you can reach."));
		assert!(
			discovery_text.contains("A Node seat may also name a visible `agent` on that Node.")
		);
		assert!(discovery_text.contains("Omit a version in `playbook_read` or `goal_propose`"));
		assert!(discovery_text.contains("`playbook_draft`"));
		assert!(!discovery_text.contains("saved_topology"));
		assert!(!discovery_text.contains("`final: true`"));
		let [playbooks_guide, _] =
			definitions_for_version("aidash://test", PLAYBOOK_VERSION).unwrap();
		assert_eq!(
			playbooks_guide.config["instructions"].as_str().unwrap(),
			include_str!("conducting-guide-0.1.7.txt")
		);
		let [threads_guide, _] = definitions_for_version("aidash://test", THREADS_VERSION).unwrap();
		assert_eq!(
			threads_guide.config["instructions"].as_str().unwrap(),
			include_str!("conducting-guide-0.1.6.txt")
		);
		assert_eq!(agent.config["exposure"]["version"], "deferred@1");
		assert_eq!(agent.config["bindings"][0]["exposure"], "eager");
		assert_eq!(
			agent.config["bindings"][1]["target"]["id"],
			"aidash.research.page.fetch"
		);
		assert!(agent.config["bindings"][1].get("exposure").is_none());
	}

	#[test]
	fn seeded_connector_bindings_are_deferred_and_allow_only_confirmed_reads() {
		use aidash_domain::tool::providers::ToolDescriptor;

		let node = "aidash://test";
		let [_, conductor] = definitions(node).unwrap();
		let seeded = super::super::preinstalled::entries(node).unwrap();
		let normalized = conductor.normalized_bindings(node).unwrap();
		let mut aliases = Vec::new();
		for normalized in normalized {
			let binding = normalized.binding;
			if !binding.target.id.starts_with("aidash.preinstalled.") {
				continue;
			}
			let entry = seeded
				.iter()
				.find(|entry| {
					entry.id == binding.target.id && entry.version == binding.target.version
				})
				.expect("an exact seeded connector operation");
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
			let contract = descriptor.declared_contract(binding.target).unwrap();
			assert!(
				aidash_domain::tool::conductor::permits_tool(ID, VERSION, &descriptor, &contract,),
				"{}",
				entry.id
			);
			assert_ne!(
				binding.exposure,
				Some(aidash_domain::exposure::BindingExposure::Eager)
			);
			aliases.push(descriptor.default_alias);
		}
		assert!(aliases.iter().any(|alias| alias == "parallel_search"));
		assert!(
			aliases
				.iter()
				.any(|alias| alias == "google_drive_read_file")
		);
	}

	#[test]
	fn a_get_does_not_make_the_mixed_effect_web_request_bindable() {
		use aidash_domain::tool::{ToolEffect, providers::ToolDescriptor};

		let node = "aidash://test";
		let entry = crate::web_request::definition(node).unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config).unwrap();
		let contract = descriptor
			.declared_contract(QualifiedRef {
				registry_deployment: node.into(),
				id: entry.id,
				version: entry.version,
			})
			.unwrap();
		let get = contract.for_call(&json!({"method":"GET"}));
		assert_eq!(get.behavior.effect, ToolEffect::ReadOnly);
		assert!(!aidash_domain::tool::conductor::permits_tool(
			ID,
			VERSION,
			&descriptor,
			&get
		));
	}

	#[test]
	fn the_conducting_guide_thread_example_validates() {
		let [discovery, _] = definitions_for_version("aidash://test", DISCOVERY_VERSION).unwrap();
		let [requests, _] = definitions_for_version("aidash://test", REQUESTS_VERSION).unwrap();
		let [current, _] = definitions("aidash://test").unwrap();
		let current_combined = format!(
			"{}\n{}",
			current.config["instructions"].as_str().unwrap(),
			current.config["files"]
				.as_array()
				.unwrap()
				.iter()
				.find(|file| file["path"] == "references/back-pass-examples.md")
				.unwrap()["content"]
				.as_str()
				.unwrap()
		);
		for (guide_text, expected_count) in [
			(include_str!("conducting-guide-0.1.6.txt"), 4),
			(include_str!("conducting-guide-0.1.7.txt"), 4),
			(discovery.config["instructions"].as_str().unwrap(), 4),
			(requests.config["instructions"].as_str().unwrap(), 5),
			(include_str!("conducting-guide-0.1.10.txt"), 5),
			(current_combined.as_str(), 5),
		] {
			let examples: Vec<_> = guide_text
				.split("```json\n")
				.skip(1)
				.map(|block| block.split_once("\n```").unwrap().0)
				.collect();
			assert_eq!(examples.len(), expected_count);
			for example in examples {
				let team = aidash_domain::topology::parse(
					example,
					&aidash_domain::topology::ALL_PARTICIPANTS,
				)
				.unwrap_or_else(|errors| panic!("{example}: {errors:?}"));
				for seat in team.participants {
					assert_eq!(seat.model(), Some("approved-model@1.0.0"));
				}
			}
		}
	}

	#[test]
	fn revised_conductor_replaces_selection_section_and_pins_the_matching_guide() {
		let node = "aidash://test";
		let [previous, previous_agent] = definitions_for_version(node, PREVIOUS_VERSION).unwrap();
		let [planning, planning_agent] = definitions_for_version(node, PLANNING_VERSION).unwrap();
		let [handoff, handoff_agent] = definitions_for_version(node, HANDOFF_VERSION).unwrap();
		let [revised, revised_agent] = definitions_for_version(node, TOPOLOGY_VERSION).unwrap();
		let [research, research_agent] = definitions_for_version(node, INTAKE_VERSION).unwrap();
		let [sizing, sizing_agent] = definitions_for_version(node, QUEUE_SIZING_VERSION).unwrap();
		let [threads, threads_agent] = definitions_for_version(node, THREADS_VERSION).unwrap();
		assert_eq!(threads.version, "0.1.6");
		assert_eq!(
			threads.config["instructions"],
			include_str!("conducting-guide-0.1.6.txt")
		);
		assert_eq!(
			&threads_agent.config["bindings"].as_array().unwrap()[1..],
			&sizing_agent.config["bindings"].as_array().unwrap()[1..]
		);
		let [playbook, playbook_agent] = definitions_for_version(node, PLAYBOOK_VERSION).unwrap();
		assert_eq!(
			playbook.config["instructions"],
			include_str!("conducting-guide-0.1.7.txt")
		);
		let [registry, registry_agent] = definitions_for_version(node, REGISTRY_VERSION).unwrap();
		let [discovery, discovery_agent] =
			definitions_for_version(node, DISCOVERY_VERSION).unwrap();
		let [work_queue_items, work_queue_items_agent] =
			definitions_for_version(node, WORK_QUEUE_ITEMS_VERSION).unwrap();
		let [ask_verification, ask_verification_agent] =
			definitions_for_version(node, ASK_VERIFICATION_VERSION).unwrap();
		let [migration, migration_agent] =
			definitions_for_version(node, MIGRATION_VERSION).unwrap();
		let [settlement, settlement_agent] =
			definitions_for_version(node, SETTLEMENT_VERSION).unwrap();
		let mut expected = migration_agent.config.clone();
		expected["bindings"][0]["target"]["version"] = json!(SETTLEMENT_VERSION);
		assert_eq!(settlement_agent.config, expected);
		let [media_evidence, media_evidence_agent] =
			definitions_for_version(node, MEDIA_EVIDENCE_VERSION).unwrap();
		assert_eq!(media_evidence.version, "0.1.14");
		let [decisions, decisions_agent] =
			definitions_for_version(node, DECISIONS_VERSION).unwrap();
		assert_eq!(decisions.version, "0.1.16");
		let [requests, requests_agent] = definitions_for_version(node, REQUESTS_VERSION).unwrap();
		assert_eq!(requests.version, "0.1.17");
		let [modular, modular_agent] =
			definitions_for_version(node, MODULAR_GUIDE_VERSION).unwrap();
		assert_eq!(modular.version, "0.1.18");
		let [current, current_agent] = definitions(node).unwrap();
		assert_eq!(current.version, "0.1.19");
		let current_wq_ref = current.config["files"]
			.as_array()
			.unwrap()
			.iter()
			.find(|file| file["path"] == "references/work-queue-acceptance.md")
			.unwrap()["content"]
			.as_str()
			.unwrap();
		assert!(current_wq_ref.contains("queue_delivery_ask"));
		assert!(!current_wq_ref.contains("optional `require_evidence`"));
		let modular_wq_ref = modular.config["files"]
			.as_array()
			.unwrap()
			.iter()
			.find(|file| file["path"] == "references/work-queue-acceptance.md")
			.unwrap()["content"]
			.as_str()
			.unwrap();
		assert!(modular_wq_ref.contains("optional `require_evidence`"));
		assert_eq!(modular_agent.version, "0.1.18");
		let [breaker_hold, breaker_hold_agent] =
			definitions_for_version(node, BREAKER_HOLD_VERSION).unwrap();
		assert_eq!(breaker_hold.version, "0.1.15");
		// 0.1.15 adds the Breaker Hold resume on top of 0.1.14.
		let mut expected = media_evidence_agent.config.clone();
		expected["bindings"][0]["target"]["version"] = json!(BREAKER_HOLD_VERSION);
		expected["bindings"].as_array_mut().unwrap().push(json!({
			"kind":"tool","target":QualifiedRef::builtin(node, BREAKER_RESUME),
			"alias":BREAKER_RESUME,"exposure":"eager"
		}));
		assert_eq!(breaker_hold_agent.config, expected);
		// 0.1.16 adds the decisions about taints and Pilot Gates.
		let mut expected = breaker_hold_agent.config.clone();
		expected["bindings"][0]["target"]["version"] = json!(DECISIONS_VERSION);
		for name in DECISION_TOOLS {
			expected["bindings"].as_array_mut().unwrap().push(json!({
				"kind":"tool","target":QualifiedRef::builtin(node, name),
				"alias":name,"exposure":"eager"
			}));
		}
		assert_eq!(decisions_agent.config, expected);
		assert_eq!(
			decisions.config["instructions"].as_str().unwrap(),
			format!(
				"{}\n{}",
				breaker_hold.config["instructions"].as_str().unwrap(),
				include_str!("conducting-invalid-inputs.md")
			)
		);
		// 0.1.17 answers Conductor Requests (ADR 0240): the change
		// tools take `resolves`, a rejection takes its reason, and its
		// human_request can name a lost call.
		let mut expected = decisions_agent.config.clone();
		expected["bindings"][0]["target"]["version"] = json!(REQUESTS_VERSION);
		for binding in expected["bindings"].as_array_mut().unwrap() {
			let changed = match binding["alias"].as_str() {
				Some("topology_apply") => "1.5.0",
				Some("task_plan_apply") => "1.4.0",
				Some("task_plan_reject") => "1.1.0",
				_ => continue,
			};
			assert_ne!(binding["target"]["version"], changed);
			binding["target"]["version"] = json!(changed);
		}
		for (name, version) in [
			("request_reply", "1.0.0"),
			("human_request", LOST_CALL_HUMAN_REQUEST),
		] {
			let mut target = QualifiedRef::builtin(node, name);
			target.version = version.into();
			expected["bindings"].as_array_mut().unwrap().push(json!({
				"kind":"tool","target":target,"alias":name,"exposure":"eager"
			}));
		}
		assert_eq!(requests_agent.config, expected);
		assert_eq!(
			requests.config["instructions"].as_str().unwrap(),
			format!(
				"{}{}",
				decisions.config["instructions"].as_str().unwrap(),
				include_str!("conducting-requests.md")
			)
		);
		// 0.1.18 combines the modular Conducting guide and deferred rare tools
		// (ADR 0268) with Fold Verification tool upgrades (ADR 0271).
		let mut expected_modular = requests_agent.config.clone();
		for operation in [
			"task_plan_reject",
			"task_plan_confirm",
			"task_plan_observe",
			"queue_wave_read",
			"queue_resume",
			"team_stop",
			"playbook_draft",
		] {
			assert!(
				modular_agent.config["bindings"]
					.as_array()
					.unwrap()
					.iter()
					.any(|binding| binding["alias"] == operation
						&& binding["exposure"] == "deferred"),
				"{operation}"
			);
		}
		expected_modular["bindings"][0]["target"]["version"] = json!(MODULAR_GUIDE_VERSION);
		for binding in expected_modular["bindings"].as_array_mut().unwrap() {
			if matches!(
				binding["alias"].as_str(),
				Some("task_plan_apply" | "topology_check")
			) {
				binding["target"]["version"] = json!("1.5.0");
			}
			if let Some(alias) = binding["alias"].as_str()
				&& DEFERRED_TOOLS.contains(&alias)
			{
				binding["exposure"] = json!("deferred");
			}
		}
		assert_eq!(modular_agent.config, expected_modular);
		assert_eq!(
			modular.config["instructions"],
			include_str!("conducting-guide-core.md")
		);
		// 0.1.19 lets a Topology hold Duties (ADR 0266).
		let mut expected_current = modular_agent.config.clone();
		expected_current["bindings"][0]["target"]["version"] = json!(VERSION);
		for binding in expected_current["bindings"].as_array_mut().unwrap() {
			if matches!(
				binding["alias"].as_str(),
				Some("task_plan_apply" | "topology_check")
			) {
				assert_eq!(binding["target"]["version"], "1.5.0");
				binding["target"]["version"] = json!("1.6.0");
			}
		}
		assert_eq!(current_agent.config, expected_current);
		assert_eq!(
			current.config["instructions"].as_str().unwrap(),
			format!(
				"{}\n{}",
				include_str!("conducting-guide-core.md"),
				include_str!("conducting-duties.md")
			)
		);
		let files: Vec<_> = current.config["files"]
			.as_array()
			.unwrap()
			.iter()
			.map(|file| file["path"].as_str().unwrap())
			.collect();
		assert_eq!(
			files,
			[
				"references/topology-migration.md",
				"references/breaker-hold.md",
				"references/work-queue-acceptance.md",
				"references/graph-view-edits.md",
				"references/back-pass-examples.md",
			]
		);
		let core_text = current.config["instructions"].as_str().unwrap();
		assert!(core_text.len() >= 8_000 && core_text.len() <= 16_384);
		assert!(core_text.contains("Apply the split gate before adding multiple Participants"));
		assert!(core_text.contains("When any answer is no, use a single-Participant `one` team"));
		assert!(core_text.contains("five-part Goal brief"));
		assert!(core_text.contains("fold_verification"));
		// Each Conductor has exactly one human_request, in its required seat.
		for (agent, version) in [
			(&decisions_agent, "1.1.0"),
			(&requests_agent, LOST_CALL_HUMAN_REQUEST),
			(&current_agent, LOST_CALL_HUMAN_REQUEST),
		] {
			let bindings = agent.normalized_bindings(node).unwrap();
			let asks: Vec<_> = bindings
				.iter()
				.filter(|item| item.binding.target.id == "aidash.human_request")
				.map(|item| (item.binding.target.version.as_str(), item.origin))
				.collect();
			assert_eq!(asks, [(version, BindingOrigin::Required)]);
		}
		assert_eq!(
			previous.config["instructions"],
			include_str!("conducting-guide.md")
		);
		let original_plan = include_str!("conducting-plan.txt");
		let handoff_guide = include_str!("conducting-handoffs.md");
		let task_planning = include_str!("conducting-task-planning.md");
		let planning_text = planning.config["instructions"].as_str().unwrap();
		let handoff_text = handoff.config["instructions"].as_str().unwrap();
		assert!(planning_text.contains(original_plan));
		assert!(!planning_text.contains(handoff_guide));
		assert!(handoff_text.contains(original_plan));
		assert!(handoff_text.contains(handoff_guide));
		assert!(!handoff_text.contains(task_planning));
		let text = revised.config["instructions"].as_str().unwrap();
		assert!(text.contains(task_planning));
		assert!(text.contains(handoff_guide));
		assert!(text.contains("## Recommended Topologies for concrete tasks"));
		assert!(!text.contains("Start from one Agent"));
		assert!(text.contains("## Write the Topology document"));
		assert_eq!(
			research.config["instructions"].as_str().unwrap(),
			format!(
				"{}{}",
				include_str!("conducting-guide-0.1.4.txt"),
				include_str!("conducting-request-research.md")
			)
		);
		assert_eq!(
			sizing.config["instructions"]
				.as_str()
				.unwrap()
				.strip_suffix(include_str!("conducting-request-research.md")),
			Some(include_str!("conducting-guide-0.1.5.txt"))
		);
		let instructions = requests.config["instructions"].as_str().unwrap();
		assert!(instructions.contains("`playbook_search`"));
		assert!(instructions.contains("`playbook_draft`"));
		assert!(instructions.contains("`source.manifest_path`"));
		assert!(instructions.contains(concat!(
			"Size each item so one Participant can finish it in one Run of about 30 tool calls ",
			"of real work, such as 30 pages when reading page by page"
		)));
		assert!(
			instructions.contains("split a long document into page ranges, one item per range")
		);
		assert!(instructions.contains("`final: true`"));
		assert!(instructions.contains("`request_id`"));
		assert!(instructions.contains("Outside `ask` into a Work Queue is forbidden"));
		assert!(instructions.contains("counts running items"));
		assert!(instructions.contains("Leave the Node out to search every Node you can reach."));
		assert!(instructions.contains("A Node seat may also name a visible `agent` on that Node."));
		assert!(instructions.contains("Omit a version in `playbook_read` or `goal_propose`"));
		assert!(
			registry.config["instructions"]
				.as_str()
				.unwrap()
				.contains("Leave the Node out to search every Node you can reach.")
		);
		let discovery_instructions = discovery.config["instructions"].as_str().unwrap();
		assert!(
			discovery_instructions
				.contains("Leave the Node out to search every Node you can reach.")
		);
		assert!(!discovery_instructions.contains("`final: true`"));
		for (guide, agent) in [
			(previous, previous_agent),
			(planning, planning_agent),
			(handoff, handoff_agent),
			(revised, revised_agent),
			(research, research_agent),
			(sizing, sizing_agent),
			(threads, threads_agent),
			(playbook, playbook_agent),
			(registry, registry_agent),
			(discovery, discovery_agent),
			(work_queue_items, work_queue_items_agent),
			(ask_verification, ask_verification_agent),
			(migration, migration_agent),
			(settlement, settlement_agent),
			(breaker_hold, breaker_hold_agent),
			(decisions, decisions_agent),
			(requests, requests_agent),
			(current, current_agent),
		] {
			assert_eq!(
				agent.config["bindings"][0]["target"]["version"],
				guide.version
			);
			assert!(super::super::is_builtin(&guide));
			assert!(super::super::is_builtin(&agent));
		}
	}
}
