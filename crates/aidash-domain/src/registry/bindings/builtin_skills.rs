//! Release-owned, optional Skill bindings. Versions are independent of Agent versions.
use super::*;

pub const VERSION: &str = "1.0.0";
/// Configurator-bound Skill for Script tools, SDK, apps, and Duties (#1657 d25, d34).
pub const CONFIGURING_APPS_AND_SCRIPTS_ID: &str = "aidash.configuring-apps-and-scripts";
pub const CONFIGURING_APPS_AND_SCRIPTS_VERSION: &str = "1.4.0";
pub const IDS: &[&str] = &[
	"aidash.word",
	"aidash.excel",
	"aidash.powerpoint",
	"aidash.pdf",
	"aidash.web-research",
	"aidash.data-analysis",
	"aidash.request-and-thread",
	"aidash.working-in-a-team",
	"aidash.approvals-and-sign-in",
	"aidash.scratch-space-and-drives",
	"aidash.memory-and-history",
	"aidash.skill-creator",
];

pub fn contains(id: &str, version: &str) -> bool {
	(version == VERSION && IDS.contains(&id))
		|| (id == CONFIGURING_APPS_AND_SCRIPTS_ID
			&& version == CONFIGURING_APPS_AND_SCRIPTS_VERSION)
}

pub fn bindings<'a>(
	config: &'a AgentBindings,
	node: &'a str,
) -> impl Iterator<Item = NormalizedBinding> + 'a {
	let enabled = config.exposure_policy().is_ok_and(|policy| {
		!config
			.remove_default
			.iter()
			.any(|name| policy.skill_support_tools().contains(&name.as_str()))
	});
	IDS.iter()
		.copied()
		.filter(move |id| {
			enabled
				&& !config.remove_default.iter().any(|name| name == id)
				&& !config.bindings.iter().any(|binding| {
					binding.target.id == *id && binding.target.registry_deployment == node
				})
		})
		.map(move |id| NormalizedBinding {
			binding: Binding {
				kind: BindingKind::Skill,
				target: QualifiedRef {
					registry_deployment: node.into(),
					id: id.into(),
					version: VERSION.into(),
				},
				alias: None,
				narrow: Narrowing::default(),
				members: vec![],
				exposure: None,
			},
			origin: BindingOrigin::Default,
		})
}
