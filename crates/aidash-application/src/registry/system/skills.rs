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

/// Pinned version and SHA-256 digest of the Track 2D `configuring-apps-and-scripts`
/// files (`SKILL.md` plus sorted chapter files, each framed as `<name>\0<bytes>\0`).
#[cfg(test)]
pub const CONFIGURING_APPS_AND_SCRIPTS_DIGEST_VERSION: &str = "1.0.0";
#[cfg(test)]
pub const CONFIGURING_APPS_AND_SCRIPTS_DIGEST: &str =
	"d42c744dd1d7bc99fb781dbd65c535765bbe0340fa01a7762571716329df3b69";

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
	file!("apps.md");
	file!("duties-and-events.md");
	file!("examples.md");
	file!("script-tools.md");
	file!("sdk-python.md");
	file!("sdk-shell.md");
	file!("sdk-typescript.md");
	Ok(serde_json::from_value(json!({
		"id": builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_ID,
		"kind": "skill",
		"version": builtin_skills::CONFIGURING_APPS_AND_SCRIPTS_VERSION,
		"name": {"en": "Configuring apps and scripts"},
		"description": {"en": "Build, test, register, and pin Script tools, wire Duties and events, and answer requests for Tenant Apps."},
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

	const MENTIONED_TOOLS: &[&str] = &[
		"tenant_overview",
		"catalog_review_approve",
		"scratch_space_configure",
		"marketplace_install",
		"aidash_api",
		"tool_add",
		"skill_read",
		"shell",
		"code_interpreter",
		"apply_patch",
		"duty_create",
		"duty_update",
		"duty_notify",
		"event_emit",
		"event_cancel",
		"record_query",
		"record_write",
	];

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

	#[test]
	fn configuring_apps_and_scripts_mentioned_tools_exist() {
		let entry = configuring_apps_and_scripts().unwrap();
		let mut all_text = entry.config["instructions"].as_str().unwrap().to_owned();
		for file in aidash_domain::registry::rules::skill_files(&entry).unwrap() {
			all_text.push('\n');
			all_text.push_str(&file.content);
		}
		for tool in MENTIONED_TOOLS {
			assert!(
				all_text.contains(tool),
				"expected tool {tool} to be mentioned in skill docs"
			);
			assert!(
				aidash_domain::tool::providers::core_provider(tool).is_some(),
				"tool {tool} referenced by configuring-apps-and-scripts has no core provider"
			);
		}
		// An app tool may appear only once an Agent can really be given it.
		for word in all_text.split(|c: char| !c.is_ascii_lowercase() && c != '_') {
			assert!(
				!word.starts_with("app_")
					|| aidash_domain::tool::providers::core_provider(word).is_some(),
				"the Skill names the tool {word}, which does not exist"
			);
		}
	}

	#[test]
	fn configuring_apps_and_scripts_bytes_require_version_bump() {
		let entry = configuring_apps_and_scripts().unwrap();
		assert_eq!(entry.version, CONFIGURING_APPS_AND_SCRIPTS_DIGEST_VERSION);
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
		assert_eq!(
			format!("{:x}", hasher.finalize()),
			CONFIGURING_APPS_AND_SCRIPTS_DIGEST,
			"configuring-apps-and-scripts bytes changed without updating version and digest"
		);
	}
}
