//! Task Model Agents distributed to each Tenant Registry.
use aidash_domain::{
	exposure::ExposurePolicy,
	registry::{
		Entry,
		bindings::{QualifiedRef, SKILL_ASSET_READ, builtin_agents, builtin_skills},
	},
	tool::preinstalled::MemoryGroup,
};
use serde_json::json;

pub use builtin_agents::{IDS, SCRIPT_RUNNER_ID, SCRIPT_RUNNER_VERSION, VERSION};

struct Profile {
	name: &'static str,
	instructions: &'static str,
	tools: &'static [&'static str],
}

const PROFILES: [Profile; IDS.len()] = [
	Profile {
		name: "General assistant",
		instructions: "Clarify the request when needed. Answer or organize the work, using available files and history for evidence. Report the result and any open decisions.",
		tools: &[
			"thread_search",
			"memory_lookup",
			"deliverable_note",
			"connection_request",
		],
	},
	Profile {
		name: "Researcher",
		instructions: "Investigate the question using available sources. Load the Web research Skill for online work. Check original evidence, cite it beside each claim, and state where sources disagree or leave gaps.",
		tools: &["thread_search", "drive_search", "connection_request"],
	},
	Profile {
		name: "Developer",
		instructions: "Inspect the project and preserve unrelated changes. Implement the requested behavior and verify it through its normal entry point. Report changed files, checks and blockers.",
		tools: &["attachment_copy", "deliverable_note", "connection_request"],
	},
	Profile {
		name: "Code reviewer",
		instructions: "Review code and report findings with severity, location, evidence and impact. Read files and diffs. Leave all code unchanged.",
		tools: &["connection_request"],
	},
	Profile {
		name: "Data analyst",
		instructions: "Use the Data analysis Skill for tabular work. Check data quality, definitions and denominators. Use reproducible calculations and report units, uncertainty and input limits.",
		tools: &[
			"attachment_copy",
			"drive_search",
			"deliverable_note",
			"connection_request",
		],
	},
	Profile {
		name: "Document maker",
		instructions: "Create the requested document for its intended reader. Use the Word, Excel, PowerPoint or PDF Skill that fits the requested format. Inspect the output and present the saved file in the Thread.",
		tools: &["attachment_copy", "deliverable_note", "connection_request"],
	},
	Profile {
		name: "Writer and translator",
		instructions: "Write or translate for the intended audience. Preserve the author's meaning, terminology and requested tone. Flag ambiguities that change the meaning.",
		tools: &["thread_search", "deliverable_note", "connection_request"],
	},
	Profile {
		name: "Secretary",
		instructions: "Organize information, summarize decisions and track follow-ups. Confirm key dates and owners against the source and identify unresolved items.",
		tools: &[
			"thread_search",
			"drive_search",
			"connection_request",
			"deliverable_note",
		],
	},
];

pub fn script_runner_definition(node: &str) -> crate::Result<Entry> {
	let removed: Vec<_> = ExposurePolicy::Deferred(Default::default())
		.default_tools()
		.into_iter()
		.chain(builtin_skills::IDS.iter().copied())
		.collect();
	let bindings: Vec<_> = builtin_agents::sandbox_tools(SCRIPT_RUNNER_ID)
		.iter()
		.map(|&(op, version)| {
			let mut target = QualifiedRef::builtin(node, op);
			target.version = version.into();
			json!({"kind":"tool","target":target,"alias":op})
		})
		.collect();
	Ok(serde_json::from_value(json!({
		"id": SCRIPT_RUNNER_ID,
		"kind": "agent",
		"version": SCRIPT_RUNNER_VERSION,
		"name": {"en": "Script runner"},
		"description": {"en": "Execute direct Script tool invocations without a model call."},
		"tags": ["system"],
		"languages": [],
		"capabilities": [],
		"schema": {},
		"config": {
			"instructions": "Execute direct Script tool invocations without a model call.",
			"bindings": bindings,
			"remove_default": removed,
			"exposure": {"version": "deferred@1"}
		}
	}))?)
}

pub fn definitions(node: &str) -> crate::Result<Vec<Entry>> {
	let mut entries = IDS
		.iter()
		.zip(PROFILES.iter())
		.map(|(id, profile)| {
			let removed: Vec<_> = ExposurePolicy::Deferred(Default::default())
				.default_tools()
				.into_iter()
				// Every Agent gets Built-in Memory unless it gives it up.
				.chain(MemoryGroup::ALL.map(MemoryGroup::name))
				.filter(|op| {
					!matches!(
						*op,
						"thread_observe" | "file_search" | "file_read" | SKILL_ASSET_READ
					) && !profile.tools.contains(op)
				})
				.collect();
			let mut bindings: Vec<_> = builtin_agents::sandbox_tools(id)
				.iter()
				.map(|&(op, version)| {
					let mut target = QualifiedRef::builtin(node, op);
					target.version = version.into();
					json!({"kind":"tool","target":target,"alias":op})
				})
				.collect();
			let page = builtin_agents::page_target(node);
			let agent = QualifiedRef {
				registry_deployment: node.into(),
				id: (*id).into(),
				version: VERSION.into(),
			};
			bindings.extend(
				builtin_agents::connector_targets(&agent)
					.map(|target| json!({"kind":"tool","target":target})),
			);
			if builtin_agents::optional_page(&agent, &page) {
				bindings.push(json!({"kind":"tool","target":page}));
			}

			super::agent_definition(json!({
				"id":id,"kind":"agent","version":VERSION,
				"name":{"en":profile.name},"description":{"en":profile.instructions},
				"tags":["system"],"languages":[],"capabilities":[],"schema":{},
				"config":{"instructions":profile.instructions,"bindings":bindings,
					"remove_default":removed,"exposure":{"version":"deferred@1"}}
			}))
		})
		.collect::<crate::Result<Vec<Entry>>>()?;
	entries.push(script_runner_definition(node)?);
	Ok(entries)
}

pub(super) fn is_builtin(entry: &Entry, node: &str) -> bool {
	entry.kind == "agent"
		&& ((entry.version == VERSION && IDS.contains(&entry.id.as_str()))
			|| (entry.id == SCRIPT_RUNNER_ID && entry.version == SCRIPT_RUNNER_VERSION))
		&& definitions(node).is_ok_and(|canonical| canonical.contains(entry))
}
