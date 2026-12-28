use super::*;
use crate::registry::SkillFile;
use rstest::rstest;

fn plugin_with(skills: Vec<PluginFile>) -> LoadedPlugin {
	let mut files = vec![manifest_file("demo")];
	files.extend(skills);
	loaded(&files)
}

fn only_skill_finding(plugin: &LoadedPlugin) -> (Component, Outcome, Reason) {
	assert!(plugin.skills.is_empty(), "the Skill should not load");
	assert_eq!(plugin.findings.len(), 1, "{:?}", plugin.findings);
	let finding = &plugin.findings[0];
	(finding.component.clone(), finding.outcome, finding.reason)
}

fn assert_skipped(files: Vec<PluginFile>, reason: Reason) {
	let plugin = plugin_with(files);
	assert_eq!(
		only_skill_finding(&plugin),
		(Component::Skill("alpha".into()), Outcome::Skipped, reason)
	);
}

fn skill_with(frontmatter: &str) -> PluginFile {
	file(
		"skills/alpha/SKILL.md",
		&format!("---\n{frontmatter}\n---\nBody\n"),
	)
}

#[test]
fn a_skill_is_its_instructions_metadata_and_other_files() {
	let instructions = "---\nname: alpha\ndescription: Does a thing.\nlicense: MIT\ncompatibility: Needs git\nmetadata:\n  author: ada\n  version: \"1.0\"\nallowed-tools: Bash(git:*) Read\nx-unknown: ignored\n---\n\n# Alpha\n";
	let plugin = plugin_with(vec![
		file("skills/alpha/SKILL.md", instructions),
		file("skills/alpha/references/guide.md", "guide"),
		file("skills/alpha/scripts/run.sh", "echo hi"),
	]);
	assert_eq!(plugin.findings, []);
	assert_eq!(
		plugin.skills,
		[PluginSkill {
			directory: "alpha".into(),
			name: "alpha".into(),
			description: "Does a thing.".into(),
			license: Some("MIT".into()),
			compatibility: Some("Needs git".into()),
			instructions: instructions.into(),
			files: vec![
				SkillFile {
					path: "references/guide.md".into(),
					content: "guide".into(),
					encoding: None
				},
				SkillFile {
					path: "scripts/run.sh".into(),
					content: "echo hi".into(),
					encoding: None
				},
			],
		}]
	);
}

#[test]
fn skills_are_listed_by_directory() {
	let plugin = plugin_with(vec![skill("zeta"), skill("alpha"), skill("mid-1")]);
	let names: Vec<_> = plugin
		.skills
		.iter()
		.map(|skill| skill.directory.as_str())
		.collect();
	assert_eq!(names, ["alpha", "mid-1", "zeta"]);
}

#[test]
fn skills_are_not_searched_for_below_one_directory_level() {
	let plugin = plugin_with(vec![
		file(
			"skills/group/nested/SKILL.md",
			&skill_md("nested", "Too deep."),
		),
		file("skills/SKILL.md", &skill_md("skills", "No directory.")),
		file("skills/alpha/skill.md", &skill_md("alpha", "Wrong case.")),
		file(
			"docs/skills/beta/SKILL.md",
			&skill_md("beta", "Not at the root."),
		),
		file("SKILL.md", &skill_md("root", "The plugin root.")),
	]);
	assert_eq!((plugin.skills, plugin.findings), (vec![], vec![]));
}

#[test]
fn files_of_other_skills_are_not_mixed_in() {
	let plugin = plugin_with(vec![
		skill("alpha"),
		file("skills/alpha/a.txt", "a"),
		skill("alpha2"),
		file("skills/alpha2/b.txt", "b"),
		file("skills/alphabet.txt", "c"),
	]);
	let files: Vec<_> = plugin
		.skills
		.iter()
		.map(|skill| (skill.directory.as_str(), skill.files.len()))
		.collect();
	assert_eq!(files, [("alpha", 1), ("alpha2", 1)]);
}

#[rstest]
#[case::mismatch("name: other\ndescription: d")]
#[case::missing_name("description: d")]
#[case::missing_description("name: alpha")]
#[case::empty_description("name: alpha\ndescription: \"\"")]
#[case::name_not_a_string("name: [alpha]\ndescription: d")]
#[case::description_not_a_string("name: alpha\ndescription: [d]")]
#[case::license_not_a_string("name: alpha\ndescription: d\nlicense: [MIT]")]
#[case::metadata_not_a_map("name: alpha\ndescription: d\nmetadata: text")]
#[case::metadata_value_not_a_string("name: alpha\ndescription: d\nmetadata:\n  k: [1]")]
#[case::allowed_tools_not_a_string("name: alpha\ndescription: d\nallowed-tools: [Read]")]
#[case::empty_compatibility("name: alpha\ndescription: d\ncompatibility: \"\"")]
#[case::invalid_yaml("name: alpha\ndescription: [unclosed")]
#[case::not_a_mapping("- name\n- description")]
fn a_skill_that_breaks_the_agent_skills_rules_is_skipped(#[case] frontmatter: &str) {
	assert_skipped(vec![skill_with(frontmatter)], Reason::SkillInvalid);
}

#[rstest]
#[case::uppercase("Alpha")]
#[case::underscore("al_pha")]
#[case::leading_hyphen("-alpha")]
#[case::trailing_hyphen("alpha-")]
#[case::double_hyphen("al--pha")]
#[case::dot("al.pha")]
#[case::too_long(&"a".repeat(65))]
fn a_skill_name_follows_the_agent_skills_pattern(#[case] name: &str) {
	let plugin = plugin_with(vec![file(
		&format!("skills/{name}/SKILL.md"),
		&skill_md(name, "d"),
	)]);
	assert_eq!(
		only_skill_finding(&plugin),
		(
			Component::Skill(name.into()),
			Outcome::Skipped,
			Reason::SkillInvalid
		)
	);
}

#[test]
fn text_stays_text_and_anything_else_is_base64() {
	let mut files = vec![
		skill("alpha"),
		file("skills/alpha/notes.md", "ノート"),
		PluginFile {
			path: "skills/alpha/logo.png".into(),
			bytes: vec![0x89, b'P', b'N', b'G', 0xff, 0x00],
		},
		PluginFile {
			path: "skills/alpha/nul.txt".into(),
			bytes: b"a\0b".to_vec(),
		},
		file("skills/alpha/empty.txt", ""),
	];
	files.reverse();
	let plugin = plugin_with(files);
	let encoded = |path: &str, content: &str, encoding: Option<&str>| SkillFile {
		path: path.into(),
		content: content.into(),
		encoding: encoding.map(String::from),
	};
	assert_eq!(
		plugin.skills[0].files,
		[
			encoded("empty.txt", "", None),
			encoded("logo.png", "iVBOR/8A", Some("base64")),
			encoded("notes.md", "ノート", None),
			encoded("nul.txt", "YQBi", Some("base64")),
		]
	);
}

#[rstest]
#[case::hidden_file("skills/alpha/.env")]
#[case::hidden_directory("skills/alpha/.git/config")]
fn a_dot_prefixed_skill_file_skips_the_skill(#[case] path: &str) {
	assert_skipped(vec![skill("alpha"), file(path, "x")], Reason::SkillLimit);
}

#[test]
fn a_bad_skill_does_not_stop_the_others() {
	let plugin = plugin_with(vec![
		skill("alpha"),
		file("skills/broken/SKILL.md", "no frontmatter"),
		skill("gamma"),
	]);
	assert_eq!(plugin.skills.len(), 2);
	assert_eq!(
		plugin
			.findings
			.iter()
			.map(|f| (f.component.clone(), f.reason))
			.collect::<Vec<_>>(),
		[(Component::Skill("broken".into()), Reason::SkillInvalid)]
	);
}

fn numbered(count: usize) -> Vec<PluginFile> {
	(0..count).map(|n| skill(&format!("s{n:02}"))).collect()
}
