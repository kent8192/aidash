//! Release-owned, optional Skill bindings. Versions are independent of Agent versions.
use super::*;

pub const VERSION: &str = "1.0.0";
pub const IDS: &[&str] = &[
	"aidash.word",
	"aidash.excel",
	"aidash.powerpoint",
	"aidash.pdf",
	"aidash.web-research",
	"aidash.data-analysis",
	"aidash.skill-creator",
];

pub fn contains(id: &str, version: &str) -> bool {
	version == VERSION && IDS.contains(&id)
}

pub fn bindings(config: &AgentBindings) -> impl Iterator<Item = NormalizedBinding> + '_ {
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
				&& !config
					.bindings
					.iter()
					.any(|binding| binding.target.id == *id)
		})
		.map(move |id| NormalizedBinding {
			binding: Binding {
				kind: BindingKind::Skill,
				target: QualifiedRef {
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
