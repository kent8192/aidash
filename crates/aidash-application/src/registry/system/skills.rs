//! Immutable release Skills seeded alongside the Tenant configuration guide.
use super::*;
use aidash_domain::registry::bindings::builtin_skills;

pub fn definitions() -> Result<Vec<Entry>> {
	Ok(vec![
		skill(
			"aidash.word",
			"Word",
			"Read and create Word documents.",
			include_str!("skills/word.md"),
			json!([]),
		)?,
		skill(
			"aidash.excel",
			"Excel",
			"Read and create Excel workbooks.",
			include_str!("skills/excel.md"),
			json!([]),
		)?,
		skill(
			"aidash.powerpoint",
			"PowerPoint",
			"Read and create PowerPoint presentations.",
			include_str!("skills/powerpoint.md"),
			json!([]),
		)?,
		skill(
			"aidash.pdf",
			"PDF",
			"Read and create PDF documents.",
			include_str!("skills/pdf.md"),
			json!([]),
		)?,
		skill(
			"aidash.web-research",
			"Web research",
			"Search, read primary sources, and cite evidence.",
			include_str!("skills/web-research.md"),
			json!([]),
		)?,
		skill(
			"aidash.data-analysis",
			"Data analysis",
			"Analyze CSV and Excel using Python and make charts.",
			include_str!("skills/data-analysis.md"),
			json!([]),
		)?,
		skill(
			"aidash.request-and-thread",
			"Request and Thread",
			"Work with conducted requests, Cards, reopening and Thread references.",
			include_str!("skills/request-and-thread.md"),
			json!([]),
		)?,
		skill(
			"aidash.working-in-a-team",
			"Working in a team",
			"Use Ask, Pass, boards, and Topology Requests.",
			include_str!("skills/working-in-a-team.md"),
			json!([]),
		)?,
		skill(
			"aidash.approvals-and-sign-in",
			"Approvals and sign-in",
			"Handle tool approvals and connection requests.",
			include_str!("skills/approvals-and-sign-in.md"),
			json!([]),
		)?,
		skill(
			"aidash.scratch-space-and-drives",
			"Scratch Space and Drives",
			"Find, stage, and deliver files with their existing permissions.",
			include_str!("skills/scratch-space-and-drives.md"),
			json!([]),
		)?,
		skill(
			"aidash.memory-and-history",
			"Memory and history",
			"Use memory, Thread history, and the Context Journal.",
			include_str!("skills/memory-and-history.md"),
			json!([]),
		)?,
		skill_creator()?,
		configuring_apps_and_scripts()?,
	])
}

/// The SHA-256 digest of every version of `configuring-apps-and-scripts`, oldest
/// first (`SKILL.md` plus sorted chapter files, each framed as
/// `<name>\0<bytes>\0`). A Registry keeps a version it was given, so changed files
/// need a new entry here and never another digest for an old one.
#[cfg(test)]
const CONFIGURING_APPS_AND_SCRIPTS_DIGESTS: &[(&str, &str)] = &[
	(
		"1.0.0",
		"c083a749feafdf7cdcf6e7ce42435cc9b5bf94ed23b5616aae24aa15eb2d93e5",
	),
	(
		"1.1.0",
		"67bb1043687e2c4638ca95537e0cfe1d6ea3fbbb8dcada937ec2777276e86695",
	),
	(
		"1.2.0",
		"f78937d7ed4968c23af508583cb036223ca82d291679d8252eba04319418f667",
	),
	(
		"1.3.0",
		"ae9b4cf7cae8450bfa3b659b0991ea6638d649483137f68c2b717b9834e84c32",
	),
	(
		"1.4.0",
		"4ec3624f1ce5974a9f313edbb1d67742df6c5d6fa43eeaaa88f77c41cfea5afb",
	),
];

pub fn configuring_apps_and_scripts() -> Result<Entry> {
	let mut files = Vec::new();
	macro_rules! file {
		($path:literal) => {
			files.push(json!({
				"path": $path,
				"content": include_str!(concat!("skills/configuring-apps-and-scripts/", $path))
			}));
		};
	}
	file!("app-authoring.md");
	file!("app-spec.md");
	file!("apps.md");
	file!("duties-and-events.md");
	file!("examples.md");
	file!("keeping-a-condition-true.md");
	file!("script-tools.md");
	file!("sdk-python.md");
	file!("sdk-shell.md");
	file!("sdk-typescript.md");
	Ok(serde_json::from_value(json!({
		"id": builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_ID,
		"kind": "skill",
		"version": builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_VERSION,
		"name": {"en": "Configuring apps and scripts"},
		"description": {"en": "Build, test, register, and pin Script tools, wire Duties and events, and find, author, customize, validate, register, request, and place apps."},
		"tags": ["system"],
		"schema": {},
		"config": {
			"instructions": include_str!("skills/configuring-apps-and-scripts/SKILL.md"),
			"files": files
		}
	}))?)
}

fn skill(
	id: &str,
	name: &str,
	description: &str,
	instructions: &str,
	files: serde_json::Value,
) -> Result<Entry> {
	Ok(serde_json::from_value(json!({
		"id": id, "kind": "skill", "version": builtin_skills::VERSION,
		"name": {"en": name}, "description": {"en": description},
		"tags": ["system"], "schema": {},
		"config": {"instructions": instructions, "files": files}
	}))?)
}

fn skill_creator() -> Result<Entry> {
	let mut files = Vec::new();
	macro_rules! file {
		($path:literal) => {
			files.push(json!({"path": $path, "content": include_str!(concat!("skills/skill-creator/", $path))}));
		};
	}
	file!("LICENSE.txt");
	file!("SKILL.md");
	file!("agents/analyzer.md");
	file!("agents/comparator.md");
	file!("agents/grader.md");
	file!("assets/eval_review.html");
	file!("eval-viewer/generate_review.py");
	file!("eval-viewer/viewer.html");
	file!("references/schemas.md");
	file!("scripts/__init__.py");
	file!("scripts/aggregate_benchmark.py");
	file!("scripts/generate_report.py");
	file!("scripts/improve_description.py");
	file!("scripts/package_skill.py");
	file!("scripts/quick_validate.py");
	file!("scripts/run_eval.py");
	file!("scripts/run_loop.py");
	file!("scripts/utils.py");
	let mut entry = skill(
		"aidash.skill-creator",
		"Skill authoring",
		"Create, validate and evaluate Skills using the Aidash workflow.",
		include_str!("skills/skill-creator-aidash.md"),
		json!(files),
	)?;
	entry.config["license"] = json!("Apache-2.0");
	entry.config["upstream_revision"] = json!("b9e19e6f44773509fbdd7001d77ff41a49a486c1");
	Ok(entry)
}

#[cfg(test)]
mod tests {
	use super::*;
	use sha2::{Digest, Sha256};

	#[test]
	fn configuring_apps_and_scripts_body_fits_within_2048_bytes() {
		let entry = configuring_apps_and_scripts().unwrap();
		aidash_domain::registry::rules::validate_skill(&entry).unwrap();
		let body = entry.config["instructions"].as_str().unwrap();
		assert!(
			body.len() <= 2048,
			"SKILL.md is {} bytes, exceeding 2048 bytes",
			body.len()
		);
	}

	/// The Skill and the guide speak to the Configurator, so every tool they
	/// name must be one it is really given.
	#[test]
	fn the_configurator_has_every_tool_its_skill_and_guide_name() {
		use aidash_domain::registry::bindings::{
			DEFAULT_TOOLS, EXPOSURE_TOOLS, REQUIRED_TOOLS, SKILL_TOOLS,
		};
		use aidash_domain::tool::configurator::SANDBOX;
		use std::collections::BTreeSet;

		let [guide, configurator] =
			super::super::configurator::definitions("aidash://node").unwrap();
		let bound = configurator.config["bindings"].as_array().unwrap();
		let given: BTreeSet<&str> = REQUIRED_TOOLS
			.iter()
			.chain(DEFAULT_TOOLS)
			.chain(EXPOSURE_TOOLS)
			.copied()
			.chain(
				bound
					.iter()
					.filter(|binding| binding["kind"] == "tool")
					.filter_map(|binding| binding["alias"].as_str()),
			)
			.collect();
		// Retired names count as known, so a text that still names one fails here.
		let known: BTreeSet<&str> = super::super::operations()
			.chain(SANDBOX.iter().copied())
			.chain(SKILL_TOOLS.iter().copied())
			.chain(["capability_unload"])
			.collect();

		let entry = configuring_apps_and_scripts().unwrap();
		let mut texts = vec![
			guide.config["instructions"].as_str().unwrap().to_owned(),
			entry.config["instructions"].as_str().unwrap().to_owned(),
		];
		texts.extend(
			aidash_domain::registry::rules::skill_files(&entry)
				.unwrap()
				.into_iter()
				.map(|file| file.content),
		);
		let named: BTreeSet<&str> = texts
			.iter()
			.flat_map(|text| text.split(|c: char| !c.is_ascii_lowercase() && c != '_'))
			.filter(|word| known.contains(word))
			.collect();
		assert!(named.contains("tool_add") && named.contains("catalog_review_approve"));
		assert_eq!(
			named.difference(&given).collect::<Vec<_>>(),
			Vec::<&&str>::new(),
			"named to the Configurator, which is not given them"
		);
	}

	#[test]
	fn configuring_apps_and_scripts_bytes_require_version_bump() {
		let entry = configuring_apps_and_scripts().unwrap();
		let mut files = aidash_domain::registry::rules::skill_files(&entry).unwrap();
		files.sort_by(|a, b| a.path.cmp(&b.path));
		let mut hasher = Sha256::new();
		hasher.update(b"SKILL.md\0");
		hasher.update(entry.config["instructions"].as_str().unwrap().as_bytes());
		hasher.update(b"\0");
		for file in files {
			hasher.update(file.path.as_bytes());
			hasher.update(b"\0");
			hasher.update(file.content.as_bytes());
			hasher.update(b"\0");
		}
		let digests = CONFIGURING_APPS_AND_SCRIPTS_DIGESTS;
		let digest = format!("{:x}", hasher.finalize());
		assert_eq!(
			digests.last(),
			Some(&(entry.version.as_str(), digest.as_str())),
			"configuring-apps-and-scripts changed: raise its version and add the digest"
		);
		let versions: std::collections::BTreeSet<_> =
			digests.iter().map(|(version, _)| version).collect();
		assert_eq!(versions.len(), digests.len(), "a version keeps its digest");
	}
}
