//! Release-pinned declarations distributed to every Tenant.
use aidash_domain::registry::{Entry, bindings::QualifiedRef};
use serde_json::json;

pub use aidash_domain::identity::tenant_administration::CONFIGURATOR_ID as ID;
pub use aidash_domain::tool::configurator::{
	PREVIOUS_VERSION, SANDBOX, VERSION, sandbox_operation,
};
pub const GUIDE: &str = "aidash.tenant-configuration-guide";

const EAGER_TOOLS: &[&str] = &[
	"tenant_overview",
	"catalog_review_approve",
	"scratch_space_configure",
	"browser_handover",
	"tenant_secret_set",
	"setting_request",
];

pub(crate) fn sandbox_description(operation: &str) -> Option<&'static str> {
	Some(match operation {
		"code_interpreter" => {
			"Run code in the persistent interpreter in this Scratch Space. Set expected_session_id when reusing state. After a session reset, reload saved files. A new area starts at revision 1. wait_seconds defaults to 300, up to 3600; zero returns immediately."
		}
		"python_poll" => {
			"Wait for an interpreter operation. Use next_offset to read later output. wait_seconds defaults to 300, up to 3600."
		}
		"python_cancel" => "Cancel an interpreter operation. Earlier file changes may persist.",
		"apply_patch" => {
			"Apply file additions, updates and deletions in patch format to paths relative to the Scratch Space root."
		}
		_ => return None,
	})
}

fn build_definitions(node: &str, version: &str) -> crate::Result<[Entry; 2]> {
	let deferred = version == VERSION;
	let instructions = if deferred {
		include_str!("configuration-guide.md")
	} else {
		include_str!("legacy/configuration_guide_0_1_0.md")
	};
	let guide = json!({"id":GUIDE,"kind":"skill","version":version,
		"name":{"en":"Tenant configuration guide"},"description":{"en":"Configure a Tenant for its administrator."},
		"tags":["system"],"languages":[],"capabilities":[],"schema":{},
		"config":{"instructions":instructions}});
	let mut guide_binding =
		json!({"kind":"skill","target":{"registry_deployment":node,"id":GUIDE,"version":version}});
	if deferred {
		guide_binding["exposure"] = json!("eager");
	}
	let mut bindings = vec![
		guide_binding,
		json!({"kind":"skill","target":{"registry_deployment":node,"id":aidash_domain::registry::bindings::builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_ID,"version":aidash_domain::registry::bindings::builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_VERSION}}),
	];
	for &operation in [
		"node_create",
		"setting_request",
		"event_emit",
		"event_cancel",
	]
	.iter()
	.chain(super::COLLECTION_TOOLS)
	.chain(aidash_domain::tool::configurator::TOOLS)
	{
		let mut binding = json!({
			"kind":"tool",
			"target":QualifiedRef::builtin(node,operation),
			"alias":operation
		});
		if deferred {
			binding["exposure"] = json!(if EAGER_TOOLS.contains(&operation) {
				"eager"
			} else {
				"deferred"
			});
		}
		bindings.push(binding);
	}
	// Sandboxed operations pin their group's current declaration.
	for &operation in SANDBOX {
		let mut target = QualifiedRef::builtin(node, operation);
		target.version = aidash_domain::tool::configurator::sandbox_version(operation).into();
		let mut binding = json!({"kind":"tool","target":target,"alias":operation});
		if deferred {
			binding["exposure"] = json!(if EAGER_TOOLS.contains(&operation) {
				"eager"
			} else {
				"deferred"
			});
		}
		bindings.push(binding);
	}
	let mut agent = json!({"id":ID,"kind":"agent","version":version,
		"name":{"en":"Tenant Configurator","ja":"テナント設定エージェント"},
		"description":{"en":"Configure this Tenant at its administrator's request."},
		"tags":["system"],"languages":[],"capabilities":[],"schema":{},
		// #1154 supplies the Task Model when this definition is admitted.
		"config":{"instructions":"Respond in the person's language from your first message. Follow the Tenant configuration guide. Build and test missing capabilities in the Scratch Space. For a service that gives keys only on its website, create them yourself in the Agent Browser first: have the person sign in with browser_handover, then save each key with tenant_secret_set. Ask with setting_request only if that fails.",
			"bindings":bindings}});
	if deferred {
		agent["config"]["exposure"] = json!({"version": "deferred@1"});
	}
	Ok([
		serde_json::from_value(guide)?,
		super::agent_definition(agent)?,
	])
}

pub fn definitions(node: &str) -> crate::Result<[Entry; 2]> {
	build_definitions(node, VERSION)
}

pub fn legacy_definitions(node: &str) -> crate::Result<[Entry; 2]> {
	build_definitions(node, PREVIOUS_VERSION)
}

/// Install this release's subject when a Node first receives it. A policy
/// administrator's later narrowing of an existing subject survives restarts.
pub fn install_subject(
	bundle: &mut aidash_domain::policy::PolicyBundle,
	node: &aidash_domain::nodes::NodeAddress,
) -> bool {
	let id = aidash_domain::qualified_agent(node, ID, VERSION);
	if bundle.subjects.contains_key(&id) {
		return false;
	}
	let groups = bundle
		.groups
		.contains_key(aidash_domain::identity::tenancy::ADMINISTRATORS)
		.then(|| aidash_domain::identity::tenancy::ADMINISTRATORS.to_owned())
		.into_iter()
		.collect();
	bundle.subjects.insert(
		id,
		aidash_domain::policy::Subject {
			kind: aidash_domain::policy::SubjectKind::Agent,
			node: Some(node.node.clone()),
			groups,
			roles: Default::default(),
			enabled: true,
			delegated_by: None,
			attributes: json!({}),
		},
	);
	true
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_configurator_binds_the_agent_browser_and_is_told_to_create_keys_in_it_first() {
		let [guide, agent] = definitions("aidash://node").unwrap();
		assert_eq!(guide.version, VERSION);
		assert_eq!(agent.version, VERSION);
		assert_eq!(agent.config["exposure"]["version"], "deferred@1");
		let bindings = agent.config["bindings"].as_array().unwrap();
		assert_eq!(bindings[0]["target"]["id"], GUIDE);
		assert_eq!(bindings[0]["exposure"], "eager");
		for tool in EAGER_TOOLS {
			let found = bindings
				.iter()
				.find(|binding| binding["alias"] == *tool && binding["kind"] == "tool")
				.unwrap_or_else(|| panic!("missing eager tool {tool}"));
			assert_eq!(found["exposure"], "eager", "{tool}");
		}
		for tool in [
			"agent_create",
			"browser_click",
			"shell",
			"collection_create",
		] {
			let found = bindings
				.iter()
				.find(|binding| binding["alias"] == tool && binding["kind"] == "tool")
				.unwrap_or_else(|| panic!("missing deferred tool {tool}"));
			assert_eq!(found["exposure"], "deferred", "{tool}");
		}
		for tool in aidash_domain::browser::FORWARDED_TOOLS
			.iter()
			.chain([&aidash_domain::browser::HANDOVER_TOOL])
			.chain(["event_emit", "event_cancel"].iter())
			.chain(super::super::COLLECTION_TOOLS.iter())
		{
			assert!(
				bindings
					.iter()
					.any(|binding| binding["alias"] == *tool && binding["kind"] == "tool"),
				"{tool}"
			);
		}
		// The person chooses its model, and its Runs cache wherever that model can.
		assert!(agent.config["model"].is_null());
		assert!(agent.config.get("prompt_cache").is_none());
		let instructions = agent.config["instructions"].as_str().unwrap();
		let guidance = guide.config["instructions"].as_str().unwrap();
		for text in [instructions, guidance] {
			assert!(text.contains("browser_handover") && text.contains("tenant_secret_set"));
			assert!(text.contains("setting_request"));
		}
		assert!(guidance.contains("capability_load"));
		assert!(guidance.contains("event_emit") && guidance.contains("event_cancel"));
		assert!(bindings.iter().any(|binding| {
			binding["kind"] == "skill"
				&& binding["target"]["id"]
					== aidash_domain::registry::bindings::builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_ID
				&& binding["target"]["version"]
					== aidash_domain::registry::bindings::builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_VERSION
		}));
		for tool in super::super::COLLECTION_TOOLS
			.iter()
			.chain(aidash_domain::apps::APP_TOOLS.iter())
		{
			assert!(
				bindings
					.iter()
					.any(|binding| binding["alias"] == *tool && binding["kind"] == "tool"),
				"{tool}"
			);
			assert!(guidance.contains(tool), "{tool}");
		}
		// The fallback is last: the guide asks for a key only after the browser failed.
		assert!(guidance.contains("Only if creating or saving the key fails"));

		let [legacy_guide, legacy_agent] = legacy_definitions("aidash://node").unwrap();
		assert_eq!(legacy_guide.version, PREVIOUS_VERSION);
		assert_eq!(legacy_agent.version, PREVIOUS_VERSION);
		assert!(legacy_agent.config.get("exposure").is_none());
	}
}
