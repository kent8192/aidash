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
	])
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
