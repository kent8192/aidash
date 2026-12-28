use super::*;
use crate::{
	agent_plugin::fixtures::{SOURCE, plugin, reference},
	capabilities::skills,
};
use rstest::rstest;

#[rstest]
#[case::accepted(SOURCE, true)]
#[case::marketplace("marketplace://00000000-0000-0000-0000-000000000001/1.2.3", true)]
#[case::marketplace_traversal("marketplace://00000000-0000-0000-0000-000000000001/../1.2.3", false)]
#[case::marketplace_query(
	"marketplace://00000000-0000-0000-0000-000000000001/1.2.3?url=https://elsewhere",
	false
)]
#[case::not_github("https://gitlab.com/acme/tools", false)]
#[case::not_https("http://github.com/acme/tools", false)]
#[case::too_long(&format!("https://github.com/{}", "a".repeat(MAX_SOURCE_BYTES)), false)]
#[case::longest(&format!("https://github.com/{}", "a".repeat(MAX_SOURCE_BYTES - "https://github.com/".len())), true)]
fn the_source_is_a_bounded_github_url(#[case] source: &str, #[case] accepted: bool) {
	let mut reference = reference("acme-tools", &["lint"]);
	reference.source = source.to_owned();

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
fn a_plugin_skill_becomes_a_valid_direct_skill_with_a_stable_identity() {
	let loaded = plugin("acme-tools", &["lint"]);
	let skill = &loaded.skills[0];

	let attachment = skill.attachment(&loaded.digest, SOURCE);

	assert_eq!(attachment.origin, format!("{SOURCE}/skills/lint"));
	assert_eq!(attachment.instructions, skill.instructions);
	assert_eq!(attachment.files, skill.files);
	assert_eq!(attachment.digest, skills::content_digest(&attachment));
	assert_eq!(skills::validate(&attachment).unwrap().name, "lint");
	assert_eq!(attachment, skill.attachment(&loaded.digest, SOURCE));
}

#[test]
fn the_skill_id_follows_the_plugin_copy_and_the_directory_only() {
	let loaded = plugin("acme-tools", &["lint", "deploy"]);
	let other = plugin("other-tools", &["lint", "deploy"]);
	let id = |plugin: &LoadedPlugin, index: usize, source: &str| {
		plugin.skills[index]
			.attachment(&plugin.digest, source)
			.skill_id
	};

	assert_ne!(id(&loaded, 0, SOURCE), id(&loaded, 1, SOURCE));
	assert_ne!(id(&loaded, 0, SOURCE), id(&other, 0, SOURCE));
	assert_eq!(
		id(&loaded, 0, SOURCE),
		id(&loaded, 0, "https://github.com/mirror/tools")
	);
	assert_eq!(id(&loaded, 0, SOURCE).get_version_num(), 8);
}
