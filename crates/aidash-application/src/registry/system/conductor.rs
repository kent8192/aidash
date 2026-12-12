//! Release-pinned Conductor and the Skill it reads on its first turn.
use aidash_domain::registry::{
	Entry,
	bindings::{QualifiedRef, builtin_agents},
};
pub use aidash_domain::tool::conductor::{
	ID, INTAKE_VERSION, REGISTRY_VERSION, SIZING_VERSION, TOPOLOGY_VERSION, VERSION,
};
use aidash_domain::{
	exposure::ExposurePolicy,
	tool::conductor::{HANDOFF_VERSION, PLANNING_VERSION, TASK_PLAN_TOOLS, TOOLS},
};
use serde_json::json;
pub const GUIDE: &str = "aidash.conducting-guide";

pub fn definitions(node: &str) -> crate::Result<[Entry; 2]> {
	definitions_for_version(node, VERSION)
}

pub(super) fn definitions_for_version(node: &str, version: &str) -> crate::Result<[Entry; 2]> {
	let guide_text = include_str!("conducting-guide.md");
	let mut instructions = if matches!(version, VERSION | REGISTRY_VERSION) {
		// Keep the released guides byte-for-byte. Only the new version
		// combines the Work Queue sizing guidance with Registry selection.
		let guide = if version == VERSION {
			include_str!("conducting-guide-0.1.5.txt")
		} else {
			include_str!("conducting-guide-0.1.4.txt")
		};
		guide
			.replace("pass its exact id and version as saved_topology", "pass its id as saved_topology")
			.replace("version written `id@version`", "by its Registry name")
			.replace("`id@version`", "`id`")
			.replace("Its Conductor chooses its model and team.", "With `node` alone, its Conductor chooses its model and team. Add `agent` beside `node` to name one Agent that Node shows as visible.")
			.replace("## Check before you create", include_str!("conducting-registry-selection.md").trim_end())
	} else if version == SIZING_VERSION {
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
	if matches!(version, VERSION | REGISTRY_VERSION) {
		instructions = instructions.replace(
			"Give it a Node address when you want to look on another Node.",
			"Leave the Node out to search every Node you can reach. Give a full Node address to search only there. You can narrow a search by capability, bound Skill, tag, language or model.",
		);
	}
	if aidash_domain::tool::conductor::is_intake_version(version) {
		instructions.push_str(include_str!("conducting-request-research.md"));
	}
	let guide = json!({"id":GUIDE,"kind":"skill","version":version,
		"name":{"en":"Conducting guide"},"description":{"en":"Settle a request, choose its team and judge the result."},
		"tags":["system"],"languages":[],"capabilities":[],"schema":{},
		"config":{"instructions":instructions}});
	let mut bindings = vec![
		json!({"kind":"skill","target":{"registry_deployment":node,"id":GUIDE,"version":version}}),
	];
	let mut exposure = ExposurePolicy::Legacy;
	let mut plan_tools: &[&str] = &[];
	if aidash_domain::tool::conductor::is_intake_version(version) {
		exposure = ExposurePolicy::Deferred(aidash_domain::exposure::DeferredBudgets {
			// Keep the schema-bearing tools eager and leave room for a
			// discoverable tool beside the Conductor's initial tool set.
			schema_bytes: 54_000,
			skill_bytes: 50_000,
			..Default::default()
		});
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
	for &name in TOOLS.iter().chain(plan_tools) {
		let mut target = QualifiedRef::builtin(node, name);
		if name == "goal_propose" && !matches!(version, VERSION | REGISTRY_VERSION) {
			target.version = "1.1.0".into();
		}
		let mut binding = json!({"kind":"tool","target":target,"alias":name});
		if exposure.is_deferred() {
			binding["exposure"] = json!("eager");
		}
		bindings.push(binding);
	}
	let removed: Vec<_> = exposure
		.default_tools()
		.into_iter()
		.filter(|op| !aidash_domain::tool::conductor::permits(ID, version, op))
		.collect();
	let mut agent = json!({"id":ID,"kind":"agent","version":version,
		"name":{"en":"Conductor","ja":"コンダクター"},"description":{"en":"Settle a request and judge the work done for its requester."},
		"tags":["system"],"languages":[],"capabilities":[],"schema":{},
		"config":{"instructions":"Respond in the person's language from your first message. Follow the conducting guide. Never do the work yourself: settle the request, choose who does it, hand the work over, and judge what comes back.",
			"bindings":bindings,"remove_default":removed}});
	if exposure.is_deferred() {
		agent["config"]["exposure"] = serde_json::to_value(exposure)?;
	}
	Ok([
		serde_json::from_value(guide)?,
		serde_json::from_value(agent)?,
	])
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::tool::conductor::PREVIOUS_VERSION;

	/// The inline JSON that follows `marker` in the current guide, up to its closing backtick.
	fn guide_example(marker: &str) -> &'static str {
		let guide = include_str!("conducting-guide-0.1.4.txt");
		let start = guide.find(marker).expect("the guide shows this example") + marker.len();
		let rest = &guide[start..];
		&rest[..rest.find('`').expect("the example ends with a backtick")]
	}

	#[test]
	fn the_guide_examples_parse_as_the_documents_they_show() {
		let change = guide_example("in an `operation` field: `");
		serde_json::from_str::<aidash_domain::topology::task_plan::Change>(change).unwrap();
		let source = guide_example("For example: `\"source\": ");
		serde_json::from_str::<aidash_domain::topology::QueueSource>(source).unwrap();
	}

	#[test]
	fn the_intake_version_keeps_its_guide_and_original_goal_proposal_binding() {
		let [current_guide, current] = definitions("aidash://test").unwrap();
		let [intake_guide, mut intake] =
			definitions_for_version("aidash://test", INTAKE_VERSION).unwrap();
		// The intake guide includes the Work Queue item form from #1484.
		assert_eq!(
			aidash_domain::registry::rules::digest(&json!(intake_guide)),
			"sha256:8f1b684871a0894cba6c7e7faa20356e0720c4e0baa28dac75526096b3d914df"
		);
		assert_ne!(
			intake_guide.config["instructions"],
			current_guide.config["instructions"]
		);
		let guide = &mut intake.config["bindings"][0]["target"];
		assert_eq!(guide["id"], GUIDE);
		assert_eq!(guide["version"], intake_guide.version);
		guide["version"] = json!(current_guide.version);
		// Registry selection added optional versions to goal_propose 1.2.
		// All other tools must still have their exact original bindings.
		let bindings = intake.config["bindings"].as_array_mut().unwrap();
		let index = bindings
			.iter()
			.position(|b| b["alias"] == "goal_propose")
			.unwrap();
		let goal = &mut bindings[index]["target"];
		assert_eq!(goal["version"], "1.1.0");
		assert_eq!(
			current.config["bindings"][index]["target"]["version"],
			"1.2.0"
		);
		goal["version"] = json!("1.2.0");
		assert_eq!(intake.config, current.config);
	}

	#[test]
	fn page_reading_is_deferred_and_the_existing_guide_stays_resident() {
		let [guide, agent] = definitions("aidash://test").unwrap();
		assert!(
			guide.config["instructions"]
				.as_str()
				.unwrap()
				.contains("Leave the Node out to search every Node you can reach.")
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
		let example = include_str!("conducting-thread-example.md")
			.split_once("```json\n")
			.unwrap()
			.1
			.split_once("\n```")
			.unwrap()
			.0;
		let doc = aidash_domain::topology::parse(example, &aidash_domain::topology::STAGE_TWO)
			.expect("the documented chain must match its expanded threads");
		assert_eq!(doc.threads[0].id, "draft-review");
	}

	#[test]
	fn revised_conductor_replaces_selection_section_and_pins_the_matching_guide() {
		let node = "aidash://test";
		let [previous, previous_agent] = definitions_for_version(node, PREVIOUS_VERSION).unwrap();
		let [planning, planning_agent] = definitions_for_version(node, PLANNING_VERSION).unwrap();
		let [handoff, handoff_agent] = definitions_for_version(node, HANDOFF_VERSION).unwrap();
		let [revised, revised_agent] = definitions_for_version(node, TOPOLOGY_VERSION).unwrap();
		let [research, research_agent] = definitions_for_version(node, INTAKE_VERSION).unwrap();
		let [sizing, sizing_agent] = definitions_for_version(node, SIZING_VERSION).unwrap();
		let [registry, registry_agent] = definitions_for_version(node, REGISTRY_VERSION).unwrap();
		let [current, current_agent] = definitions(node).unwrap();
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
		let instructions = current.config["instructions"].as_str().unwrap();
		assert!(instructions.contains("`source.manifest_path`"));
		assert!(instructions.contains(concat!(
			"Size each item so one Participant can finish it in one Run of about 30 tool calls ",
			"of real work, such as 30 pages when reading page by page"
		)));
		assert!(
			instructions.contains("split a long document into page ranges, one item per range")
		);
		assert!(
			registry.config["instructions"]
				.as_str()
				.unwrap()
				.contains("Leave the Node out to search every Node you can reach.")
		);
		for (guide, agent) in [
			(previous, previous_agent),
			(planning, planning_agent),
			(handoff, handoff_agent),
			(revised, revised_agent),
			(research, research_agent),
			(sizing, sizing_agent),
			(registry, registry_agent),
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
