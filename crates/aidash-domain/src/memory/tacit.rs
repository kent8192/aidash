//! Pure rules for single-Cell multi-Node Tenant tacit-knowledge Dreaming and
//! Skill/Playbook candidate distillation (ADR 0205 and ADR 0242).
use super::{Verification, documents::KnowledgeMaturity};
use crate::{
	Error, Result,
	playbook::{
		MAX_DESCRIPTION_CHARS, MAX_SEAT_DESCRIPTION_CHARS, MAX_SEAT_INSTRUCTION_CHARS, Playbook,
	},
	registry::{Entry, Localized, rules},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Non-human requester recorded on auto-drafted Catalog Approval Requests.
pub const CANDIDATE_REQUESTER: &str = "dreaming:tenant";
/// Actor recorded when Erasure suspends an approved distilled definition.
pub const CANDIDATE_SUSPENSION_ACTOR: &str = "memory-erasure-suspension";
/// Replacement text written when Erasure scrubs a distilled Registry definition.
pub const REDACTED_CANDIDATE_TEXT: &str =
	"[Erased: source material was erased; distill and approve a clean version.]";
/// Max UTF-8 byte length for generated Skill instructions (matches Registry limit).
const MAX_SKILL_INSTRUCTIONS_BYTES: usize = 65_536;
/// Max characters allowed for a Registry candidate description.
const MAX_SUMMARY_CHARS: usize = 500;

/// Executable Registry artifact kind eligible for Tenant Dreaming distillation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
	Skill,
	Playbook,
}

impl CandidateKind {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Skill => "skill",
			Self::Playbook => "playbook",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"skill" => Ok(Self::Skill),
			"playbook" => Ok(Self::Playbook),
			_ => Err(Error::Invalid(format!(
				"unknown distilled candidate kind: {value}"
			))),
		}
	}
}

/// Lifecycle state of a distilled Skill/Playbook candidate link record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
	Drafted,
	Withdrawn,
	Suspended,
}

impl CandidateState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Drafted => "drafted",
			Self::Withdrawn => "withdrawn",
			Self::Suspended => "suspended",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"drafted" => Ok(Self::Drafted),
			"withdrawn" => Ok(Self::Withdrawn),
			"suspended" => Ok(Self::Suspended),
			_ => Err(Error::Invalid(format!(
				"unknown distilled candidate state: {value}"
			))),
		}
	}

	pub fn blocks_approval(self) -> bool {
		matches!(self, Self::Withdrawn | Self::Suspended)
	}
}

/// Outcome of evaluating maturity separately from verification (ADR 0242).
///
/// `verification` is structurally forbidden from being [`Verification::Verified`]
/// because Dreaming can never confer host-only human verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TacitAssessment {
	pub maturity: KnowledgeMaturity,
	pub verification: Verification,
	pub independent_evidence: usize,
	pub contributing_nodes: BTreeSet<String>,
	pub contradicted: bool,
	pub candidate_kind: Option<CandidateKind>,
}

/// Uniform non-escalation gate for Tenant Dreaming inputs.
///
/// Only non-restricted sources may enter Tenant scope:
/// - `personal` sources require an explicit live `tenant` sharing grant
///   (blocks both unshared Personal memory and Node-only promotions).
/// - `node` and `tenant` sources must not carry a Node-only grant.
/// - `third_party_restricted` sources are always refused.
pub fn is_tenant_shareable_source(
	source_scope_kind: &str,
	third_party_restricted: bool,
	grant_scope_kind: Option<&str>,
) -> bool {
	if third_party_restricted {
		return false;
	}
	match source_scope_kind {
		"personal" => grant_scope_kind == Some("tenant"),
		"node" | "tenant" => matches!(grant_scope_kind, None | Some("tenant")),
		_ => false,
	}
}

/// Separate knowledge maturity progression (`Episode` -> `Pattern` ->
/// `Convention` -> `Candidate`) from verification (`Unverified` / `Recorded` /
/// `Supported` / `Contradicted`, never host-only `Verified`).
pub fn evaluate_tenant_maturity(
	independent_evidence: usize,
	contributing_nodes: &BTreeSet<String>,
	contradicted: bool,
	procedure_like: bool,
	multi_task_like: bool,
) -> TacitAssessment {
	let is_convention =
		independent_evidence >= 3 || (independent_evidence >= 2 && contributing_nodes.len() >= 2);
	let (maturity, candidate_kind) = if is_convention && !contradicted && procedure_like {
		let kind = if multi_task_like {
			CandidateKind::Playbook
		} else {
			CandidateKind::Skill
		};
		(KnowledgeMaturity::Candidate, Some(kind))
	} else if is_convention {
		(KnowledgeMaturity::Convention, None)
	} else if independent_evidence >= 2 {
		(KnowledgeMaturity::Pattern, None)
	} else {
		(KnowledgeMaturity::Episode, None)
	};

	let verification = if independent_evidence == 0 {
		Verification::Unverified
	} else if contradicted {
		Verification::Contradicted
	} else if independent_evidence >= 2 {
		Verification::Supported
	} else {
		Verification::Recorded
	};

	debug_assert!(!verification.is_host_only());

	TacitAssessment {
		maturity,
		verification,
		independent_evidence,
		contributing_nodes: contributing_nodes.clone(),
		contradicted,
		candidate_kind,
	}
}

/// Detect explicit procedural/reusable workflow phrasing when structured
/// `learning = "procedure"` tags are absent.
pub fn is_procedure_text(text: &str) -> bool {
	let lower = text.trim().to_lowercase();
	if lower.is_empty() {
		return false;
	}
	[
		"procedure:",
		"workflow:",
		"checklist:",
		"playbook:",
		"runbook:",
		"step 1",
		"1.",
		"always ",
		"must ",
		"before deploying",
		"before releasing",
		"before merging",
		"手順",
		"チェックリスト",
		"ワークフロー",
		"ステップ",
	]
	.iter()
	.any(|cue| lower.contains(cue))
}

/// Distinguish multi-Task / handoff procedures (Playbook candidates) from
/// single-agent instructions (Skill candidates).
pub fn is_multi_task_text(text: &str) -> bool {
	let lower = text.trim().to_lowercase();
	if lower.is_empty() {
		return false;
	}
	[
		"playbook:",
		"handoff",
		"hand off",
		"task 1",
		"multi-step team",
		"review and deploy",
		"stage 1",
		"引き継ぎ",
		"プレイブック",
		"分担",
	]
	.iter()
	.any(|cue| lower.contains(cue))
}

/// Strip extractive bullet prefix (`- [Label, N independent] `) from a
/// synthesized Node topic line so Tenant consolidation never double-wraps it.
/// Returns `(clean_text, contradicted)`.
pub fn strip_synthesis_prefix(line: &str) -> (String, bool) {
	let trimmed = line.trim();
	if let Some(rest) = trimmed.strip_prefix("- [")
		&& let Some((header, tail)) = rest.split_once("] ")
	{
		let contradicted = header.starts_with("Contradicted");
		if header.starts_with("Recorded")
			|| header.starts_with("Supported")
			|| header.starts_with("Contradicted")
		{
			return (tail.trim().to_owned(), contradicted);
		}
	}
	(trimmed.to_owned(), false)
}

/// Stable Registry identifier for a dreamed Skill or Playbook candidate.
pub fn candidate_entry_id(kind: CandidateKind, topic_path: &str) -> String {
	let digest = crate::semantic::indexing::content_digest(topic_path);
	format!("dreamed.{}.{}", kind.as_str(), &digest[..16])
}

/// Stable key grouping all versions distilled from one `(topic_path, kind)`.
pub fn candidate_key(kind: CandidateKind, topic_path: &str) -> String {
	let digest = crate::semantic::indexing::content_digest(topic_path);
	format!("{}:{digest}", kind.as_str())
}

/// Deterministic digest of the candidate's executable content (independent of
/// version) used to make re-distillation idempotent.
pub fn candidate_content_digest(entry: &Entry) -> String {
	rules::digest(&json!({
		"kind": entry.kind,
		"name": entry.name,
		"description": entry.description,
		"config": entry.config,
	}))
}

/// Exact single-item closure digest matching `authorization::catalog::review`.
pub fn candidate_closure_digest(entry: &Entry) -> Result<String> {
	let entry_digest = rules::digest(&serde_json::to_value(entry)?);
	Ok(rules::digest(&json!([format!(
		"{}@{}:{}",
		entry.id, entry.version, entry_digest
	)])))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
	let trimmed = text.trim();
	if trimmed.chars().count() <= max_chars {
		return trimmed.to_owned();
	}
	trimmed.chars().take(max_chars).collect()
}

fn truncate_bytes(text: &str, max_bytes: usize) -> String {
	let trimmed = text.trim();
	if trimmed.len() <= max_bytes {
		return trimmed.to_owned();
	}
	trimmed[..trimmed.floor_char_boundary(max_bytes)].to_owned()
}

fn localized(text: &str, fallback: &str, max_chars: usize) -> Localized {
	let value = {
		let cleaned = truncate_chars(text, max_chars);
		if cleaned.is_empty() {
			fallback.to_owned()
		} else {
			cleaned
		}
	};
	BTreeMap::from([("en".to_owned(), value)])
}

/// Build a schema-valid, unapproved Registry candidate `Entry` for either a
/// `Skill` or an Open-Seat `Playbook` (ADR 0205).
pub fn draft_candidate_entry(
	kind: CandidateKind,
	topic_path: &str,
	version: &str,
	title: &str,
	body: &str,
	contributing_nodes: &BTreeSet<String>,
) -> Result<Entry> {
	let id = candidate_entry_id(kind, topic_path);
	let clean_title = {
		let t = truncate_chars(title, 120);
		if t.is_empty() {
			"Distilled tenant convention".to_owned()
		} else {
			t
		}
	};
	let nodes_note = if contributing_nodes.is_empty() {
		"Tenant memory".to_owned()
	} else {
		format!(
			"Distilled across nodes: {}",
			contributing_nodes
				.iter()
				.cloned()
				.collect::<Vec<_>>()
				.join(", ")
		)
	};
	let summary = format!("{clean_title}. {nodes_note}");
	let config = match kind {
		CandidateKind::Skill => {
			let header = format!(
				"# {clean_title}\n\nDistilled from Tenant tacit knowledge ({nodes_note}).\n\n"
			);
			let max_body = MAX_SKILL_INSTRUCTIONS_BYTES.saturating_sub(header.len());
			let body_text = truncate_bytes(body, max_body);
			if body_text.is_empty() {
				return Err(Error::Invalid(
					"skill candidate body cannot be empty".into(),
				));
			}
			json!({ "instructions": format!("{header}{body_text}") })
		}
		CandidateKind::Playbook => {
			let description = truncate_chars(
				&format!("{summary}\n\n{}", body.trim()),
				MAX_DESCRIPTION_CHARS,
			);
			let instruction = truncate_chars(body, MAX_SEAT_INSTRUCTION_CHARS);
			let seat_description = truncate_chars(
				&format!("Execute the distilled convention: {clean_title}"),
				MAX_SEAT_DESCRIPTION_CHARS,
			);
			let raw = json!({
				"description": description,
				"tasks": [{
					"id": "main",
					"deliverable": truncate_chars(&format!("Completed outcome for: {clean_title}"), 500),
					"completion_criteria": "The distilled convention checks pass and the result is returned.",
					"topology": {
						"participants": [{
							"id": "worker",
							"kind": "agent",
							"description": seat_description,
							"why": "Applies the distilled convention using an approved Tenant Agent.",
							"instruction": instruction,
						}],
						"threads": [],
						"entry_points": ["worker"],
						"exit_points": ["worker"],
						"why_entry_exit": "The worker executes the distilled convention and returns the result."
					}
				}]
			});
			let raw_text = serde_json::to_string(&raw)?;
			let playbook = Playbook::decode(&raw_text).map_err(|violations| {
				Error::Invalid(format!("invalid playbook candidate: {violations:?}"))
			})?;
			let violations = playbook.violations();
			if !violations.is_empty() {
				return Err(Error::Invalid(format!(
					"playbook candidate failed validation: {violations:?}"
				)));
			}
			serde_json::to_value(playbook)?
		}
	};

	let entry = Entry {
		binding_normalization: None,
		installation: None,
		id,
		version: version.to_owned(),
		kind: kind.as_str().to_owned(),
		name: localized(&clean_title, "Distilled candidate", 120),
		description: localized(
			&summary,
			"Distilled from Tenant tacit knowledge",
			MAX_SUMMARY_CHARS,
		),
		capabilities: vec![],
		tags: vec!["dreamed".to_owned(), "tenant-candidate".to_owned()],
		languages: vec!["en".to_owned()],
		schema: json!({}),
		config,
	};
	rules::validate_metadata(&entry, true)?;
	match kind {
		CandidateKind::Skill => rules::validate_skill(&entry)?,
		CandidateKind::Playbook => {}
	}
	Ok(entry)
}

/// Scrub carried text from a Registry `Entry` when Erasure hits a contributing
/// source. Keeps the record structurally valid for audit/schema checks while
/// ensuring erased text cannot remain readable or executable.
pub fn redact_erased_entry(entry: &mut Entry) {
	entry.name = localized(REDACTED_CANDIDATE_TEXT, REDACTED_CANDIDATE_TEXT, 120);
	entry.description = localized(
		REDACTED_CANDIDATE_TEXT,
		REDACTED_CANDIDATE_TEXT,
		MAX_SUMMARY_CHARS,
	);
	match entry.kind.as_str() {
		"skill" => {
			entry.config = json!({ "instructions": REDACTED_CANDIDATE_TEXT });
		}
		"playbook" => {
			if let Some(obj) = entry.config.as_object_mut() {
				obj.insert("description".to_owned(), json!(REDACTED_CANDIDATE_TEXT));
				obj.remove("goal_example");
				if let Some(tasks) = obj.get_mut("tasks").and_then(Value::as_array_mut) {
					for task in tasks {
						if let Some(t) = task.as_object_mut() {
							t.insert("deliverable".to_owned(), json!(REDACTED_CANDIDATE_TEXT));
							t.insert(
								"completion_criteria".to_owned(),
								json!(REDACTED_CANDIDATE_TEXT),
							);
							if let Some(topo) = t.get_mut("topology").and_then(Value::as_object_mut)
							{
								topo.insert(
									"why_entry_exit".to_owned(),
									json!(REDACTED_CANDIDATE_TEXT),
								);
								if let Some(participants) =
									topo.get_mut("participants").and_then(Value::as_array_mut)
								{
									for p in participants {
										if let Some(seat) = p.as_object_mut() {
											if seat.contains_key("description") {
												seat.insert(
													"description".to_owned(),
													json!(REDACTED_CANDIDATE_TEXT),
												);
											}
											seat.insert(
												"why".to_owned(),
												json!(REDACTED_CANDIDATE_TEXT),
											);
											if seat.contains_key("instruction") {
												seat.insert(
													"instruction".to_owned(),
													json!(REDACTED_CANDIDATE_TEXT),
												);
											}
										}
									}
								}
							}
						}
					}
				}
			}
		}
		_ => {
			entry.config = json!({});
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn nodes(names: &[&str]) -> BTreeSet<String> {
		names.iter().map(|s| (*s).to_owned()).collect()
	}

	#[test]
	fn shareability_gate_blocks_personal_node_only_and_restricted_sources() {
		assert!(!is_tenant_shareable_source("personal", false, None));
		assert!(!is_tenant_shareable_source("personal", false, Some("node")));
		assert!(is_tenant_shareable_source(
			"personal",
			false,
			Some("tenant")
		));
		assert!(!is_tenant_shareable_source(
			"personal",
			true,
			Some("tenant")
		));
		assert!(is_tenant_shareable_source("node", false, None));
		assert!(is_tenant_shareable_source("node", false, Some("tenant")));
		assert!(!is_tenant_shareable_source("node", false, Some("node")));
		assert!(!is_tenant_shareable_source("node", true, None));
		assert!(is_tenant_shareable_source("tenant", false, None));
		assert!(is_tenant_shareable_source("tenant", false, Some("tenant")));
		assert!(!is_tenant_shareable_source("tenant", true, None));
		assert!(!is_tenant_shareable_source("restricted", false, None));
	}

	#[test]
	fn maturity_progresses_across_nodes_without_ever_setting_verified() {
		let one = nodes(&["node-a"]);
		let two = nodes(&["node-a", "node-b"]);

		let ep = evaluate_tenant_maturity(1, &one, false, true, false);
		assert_eq!(ep.maturity, KnowledgeMaturity::Episode);
		assert_eq!(ep.verification, Verification::Recorded);
		assert_eq!(ep.candidate_kind, None);

		let pat = evaluate_tenant_maturity(2, &one, false, false, false);
		assert_eq!(pat.maturity, KnowledgeMaturity::Pattern);
		assert_eq!(pat.verification, Verification::Supported);

		let conv = evaluate_tenant_maturity(2, &two, false, false, false);
		assert_eq!(conv.maturity, KnowledgeMaturity::Convention);
		assert_eq!(conv.verification, Verification::Supported);
		assert_eq!(conv.candidate_kind, None);

		let skill = evaluate_tenant_maturity(2, &two, false, true, false);
		assert_eq!(skill.maturity, KnowledgeMaturity::Candidate);
		assert_eq!(skill.verification, Verification::Supported);
		assert_eq!(skill.candidate_kind, Some(CandidateKind::Skill));

		let playbook = evaluate_tenant_maturity(10, &two, false, true, true);
		assert_eq!(playbook.maturity, KnowledgeMaturity::Candidate);
		assert_eq!(playbook.verification, Verification::Supported);
		assert!(!playbook.verification.is_host_only());
		assert_eq!(playbook.candidate_kind, Some(CandidateKind::Playbook));

		let contradicted = evaluate_tenant_maturity(5, &two, true, true, true);
		assert_eq!(contradicted.maturity, KnowledgeMaturity::Convention);
		assert_eq!(contradicted.verification, Verification::Contradicted);
		assert_eq!(contradicted.candidate_kind, None);
	}

	#[test]
	fn drafted_skill_and_playbook_entries_pass_registry_validation_and_redact_cleanly() {
		let ns = nodes(&["alpha", "beta"]);
		let mut skill = draft_candidate_entry(
			CandidateKind::Skill,
			"topics/release.md",
			"0.1.0",
			"Release checklist",
			"Procedure: 1. Run tests. 2. Tag release.",
			&ns,
		)
		.unwrap();
		assert_eq!(skill.kind, "skill");
		assert!(
			candidate_closure_digest(&skill)
				.unwrap()
				.starts_with("sha256:")
		);
		redact_erased_entry(&mut skill);
		assert_eq!(skill.config["instructions"], REDACTED_CANDIDATE_TEXT);
		assert!(
			!serde_json::to_string(&skill)
				.unwrap()
				.contains("Tag release")
		);
		rules::validate_metadata(&skill, true).unwrap();
		rules::validate_skill(&skill).unwrap();

		let mut pb = draft_candidate_entry(
			CandidateKind::Playbook,
			"topics/deploy.md",
			"0.1.0",
			"Deploy handoff",
			"Playbook: review and deploy with handoff between seats.",
			&ns,
		)
		.unwrap();
		assert_eq!(pb.kind, "playbook");
		let decoded = Playbook::decode(&serde_json::to_string(&pb.config).unwrap()).unwrap();
		assert!(decoded.violations().is_empty());
		assert!(!decoded.open_seats().is_empty());
		redact_erased_entry(&mut pb);
		let redacted = Playbook::decode(&serde_json::to_string(&pb.config).unwrap()).unwrap();
		assert!(redacted.violations().is_empty());
		assert!(
			!serde_json::to_string(&pb)
				.unwrap()
				.contains("Deploy handoff")
		);
	}

	#[test]
	fn prefix_stripping_and_procedure_detection_work() {
		assert_eq!(
			strip_synthesis_prefix("- [Supported, 2 independent] Always run checks"),
			("Always run checks".into(), false)
		);
		assert_eq!(
			strip_synthesis_prefix("- [Contradicted, 1 independent] Skip checks"),
			("Skip checks".into(), true)
		);
		assert_eq!(
			strip_synthesis_prefix("Plain note"),
			("Plain note".into(), false)
		);
		assert!(is_procedure_text("手順: 1. テストを実行する"));
		assert!(!is_procedure_text("The office has blue chairs."));
		assert!(is_multi_task_text("Handoff from writer to reviewer"));
		assert!(!is_multi_task_text("Always format code before committing"));
	}
}
