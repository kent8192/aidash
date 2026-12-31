use super::*;
use crate::{
	agent_plugin::fixtures::{SOURCE, plugin, reference, source},
	capabilities::skills,
};
use rstest::rstest;

#[test]
fn a_reference_records_what_a_person_sees_before_enabling_it() {
	let loaded = plugin("acme-tools", &["lint", "deploy"]);

	let reference = AgentPluginRef::of(&loaded, &source());

	assert_eq!(reference.digest, loaded.digest);
	assert_eq!(reference.name, plugin_name("acme-tools"));
	assert_eq!(reference.source, source());
	assert_eq!(reference.version.as_deref(), Some("1.0.0"));
	assert_eq!(reference.license.as_deref(), Some("MIT"));
	assert_eq!(reference.skills, ["deploy", "lint"]);
	assert_eq!(reference.servers, loaded.servers);
	assert_eq!(reference.servers.len(), 1);
	assert_eq!(reference.findings, loaded.findings);
	assert_eq!(reference.findings.len(), 1);
}

#[test]
fn a_reference_without_version_or_license_omits_them() {
	let loaded = loaded(&[manifest_file("bare")]);

	let stored = serde_json::to_value(AgentPluginRef::of(&loaded, &source())).unwrap();

	assert!(stored.get("version").is_none());
	assert!(stored.get("license").is_none());
	assert_eq!(
		serde_json::from_value::<AgentPluginRef>(stored).unwrap(),
		AgentPluginRef::of(&loaded, &source())
	);
}

#[test]
fn a_stored_reference_refuses_unknown_fields_and_invalid_names() {
	let mut stored = serde_json::to_value(reference("acme-tools", &["lint"])).unwrap();
	stored["extra"] = json!(true);
	assert!(serde_json::from_value::<AgentPluginRef>(stored).is_err());

	let mut stored = serde_json::to_value(reference("acme-tools", &["lint"])).unwrap();
	stored["name"] = json!("Bad Name");
	assert!(serde_json::from_value::<AgentPluginRef>(stored).is_err());
}

/// As long as a directory of a repository at one commit can be written.
fn longest() -> String {
	let prefix = format!("{SOURCE}/");
	format!("{prefix}{}", "a".repeat(MAX_SOURCE_BYTES - prefix.len()))
}

/// A branch, a tag and a URL that says nothing about a commit all move under the Agents that
/// pinned them.
#[rstest]
#[case::at_a_commit(SOURCE, true)]
#[case::a_directory(&format!("{SOURCE}/plugins/ocr"), true)]
#[case::longest(&longest(), true)]
#[case::too_long(&format!("{}a", longest()), false)]
#[case::at_a_branch("https://github.com/acme/tools/tree/main", false)]
#[case::without_a_commit("https://github.com/acme/tools", false)]
#[case::short_commit("https://github.com/acme/tools/tree/0123456", false)]
#[case::traversal(&format!("{SOURCE}/../other"), false)]
#[case::query(&format!("{SOURCE}?raw=1"), false)]
#[case::not_github(
	"https://gitlab.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567",
	false
)]
#[case::not_https(
	"http://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567",
	false
)]
fn a_github_source_names_one_commit(#[case] url: &str, #[case] accepted: bool) {
	let mut reference = reference("acme-tools", &["lint"]);
	reference.source = PluginSource::Github { url: url.into() };

	assert_eq!(reference.validate().is_ok(), accepted);
}

#[rstest]
#[case::marketplace(json!({"kind": "marketplace", "plugin_id": uuid::Uuid::nil(), "version": "1.2.3"}), true)]
#[case::marketplace_range(json!({"kind": "marketplace", "plugin_id": uuid::Uuid::nil(), "version": "^1"}), false)]
#[case::artifact(json!({"kind": "artifact", "artifact_id": uuid::Uuid::nil(), "version": 4}), true)]
#[case::artifact_without_a_version(json!({"kind": "artifact", "artifact_id": uuid::Uuid::nil(), "version": 0}), false)]
#[case::authored(json!({"kind": "authored", "digest": plugin("acme-tools", &["lint"]).digest}), true)]
#[case::authored_as_another_package(json!({"kind": "authored", "digest": plugin("acme-tools", &["deploy"]).digest}), false)]
fn every_source_names_one_version(#[case] source: Value, #[case] accepted: bool) {
	let mut reference = reference("acme-tools", &["lint"]);
	reference.source = serde_json::from_value(source.clone()).unwrap();

	assert_eq!(serde_json::to_value(&reference.source).unwrap(), source);
	assert_eq!(reference.validate().is_ok(), accepted);
}

#[rstest]
#[case::accepted(&format!("sha256:{}", "a".repeat(64)), true)]
#[case::uppercase(&format!("sha256:{}", "A".repeat(64)), false)]
#[case::short(&format!("sha256:{}", "a".repeat(63)), false)]
#[case::long(&format!("sha256:{}", "a".repeat(65)), false)]
#[case::other_algorithm(&format!("sha512:{}", "a".repeat(64)), false)]
#[case::bare(&"a".repeat(64), false)]
fn the_digest_is_sha256_in_lowercase_hex(#[case] digest: &str, #[case] accepted: bool) {
	let mut reference = reference("acme-tools", &["lint"]);
	reference.digest = digest.to_owned();

	assert_eq!(reference.validate().is_ok(), accepted);
}

#[test]
fn a_reference_accepts_more_than_sixteen_skill_names() {
	let mut reference = reference("acme-tools", &["lint"]);
	reference.skills = (0..17).map(|n| format!("s{n}")).collect();
	reference.validate().unwrap();
}

#[test]
fn a_plugin_skill_becomes_a_valid_direct_skill_with_a_stable_identity() {
	let loaded = plugin("acme-tools", &["lint"]);
	let skill = &loaded.skills[0];

	let attachment = skill.attachment(&loaded.digest, &source());

	assert_eq!(attachment.origin, format!("{SOURCE}/skills/lint"));
	assert_eq!(attachment.instructions, skill.instructions);
	assert_eq!(attachment.files, skill.files);
	assert_eq!(attachment.digest, skills::content_digest(&attachment));
	assert_eq!(skills::validate(&attachment).unwrap().name, "lint");
	assert_eq!(attachment, skill.attachment(&loaded.digest, &source()));
}

#[test]
fn the_skill_id_follows_the_plugin_copy_and_the_directory_only() {
	let loaded = plugin("acme-tools", &["lint", "deploy"]);
	let other = plugin("other-tools", &["lint", "deploy"]);
	let id = |plugin: &LoadedPlugin, index: usize, source: &PluginSource| {
		plugin.skills[index]
			.attachment(&plugin.digest, source)
			.skill_id
	};
	let elsewhere = PluginSource::Artifact {
		artifact_id: crate::ids::ArtifactId::new(uuid::Uuid::from_u128(1)),
		version: 4,
	};

	assert_ne!(id(&loaded, 0, &source()), id(&loaded, 1, &source()));
	assert_ne!(id(&loaded, 0, &source()), id(&other, 0, &source()));
	assert_eq!(id(&loaded, 0, &source()), id(&loaded, 0, &elsewhere));
	assert_eq!(id(&loaded, 0, &source()).get_version_num(), 8);
}

#[test]
fn the_longest_accepted_source_still_yields_a_valid_skill_origin() {
	let loaded = plugin("acme-tools", &["lint"]);
	let skill = PluginSkill {
		directory: "a".repeat(64),
		name: "a".repeat(64),
		..loaded.skills[0].clone()
	};
	let authored = PluginSource::Authored {
		digest: loaded.digest.clone(),
	};
	for source in [PluginSource::Github { url: longest() }, authored] {
		source.validate().unwrap();

		let attachment = skill.attachment(&loaded.digest, &source);

		assert!(skills::validate(&attachment).is_ok());
	}
}
