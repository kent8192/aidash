//! Host-owned Phase 1 decisions. The model cannot select an owner or payer.
use super::{
	Content,
	documents::{MemoryScope, PersonalOwner},
	enrollment::Payer,
};
use crate::nodes::NodeName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
	pub origin_case_id: Uuid,
	pub origin_run_id: Option<Uuid>,
	pub third_party_restricted: bool,
	pub scope: MemoryScope,
}

impl Origin {
	/// A case is stable across Run retries and derivative publications.
	pub fn independent_evidence(&self) -> Uuid {
		self.origin_case_id
	}
}

pub fn destination(
	owner: PersonalOwner,
	restricted: bool,
	node: &NodeName,
	node_enabled: bool,
	tenant_publication: bool,
) -> MemoryScope {
	if !restricted && matches!(owner, PersonalOwner::Subject(_)) {
		if tenant_publication {
			return MemoryScope::Tenant;
		}
		if node_enabled {
			return MemoryScope::Node(node.clone());
		}
	}
	MemoryScope::Personal(owner)
}

pub const DEFAULT_DAILY_CALLS: i64 = 32;

pub fn deferral(
	enabled: bool,
	pin: Option<&Payer>,
	live: Option<&Payer>,
	remaining: i64,
) -> Option<&'static str> {
	if !enabled {
		Some("disabled")
	} else if pin.is_none() {
		Some("route_unavailable")
	} else if pin != live {
		Some("pinned_route_unavailable")
	} else if remaining <= 0 {
		Some("allowance_exhausted")
	} else {
		None
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rationale {
	pub human_stated_rationale: Option<String>,
	pub context_inferred_rationale: Option<String>,
}

impl Rationale {
	pub fn approval(response: &Value, context: Option<String>) -> Self {
		let stated = ["rationale", "reason", "comment"]
			.iter()
			.find_map(|key| response[*key].as_str().filter(|s| !s.trim().is_empty()));
		Self {
			human_stated_rationale: stated.map(str::to_owned),
			context_inferred_rationale: context,
		}
	}
}

/// Maximum Unicode scalar characters for a normalized `topic_slug` (ADR 0242).
pub const MAX_SLUG_CHARS: usize = 48;
/// Maximum UTF-8 bytes for a single-line index summary (ADR 0241 / ADR 0242).
pub const MAX_SUMMARY_BYTES: usize = 120;
/// Maximum existing `(slug, title)` hints supplied to Phase 1 extraction (ADR 0242).
pub const MAX_TOPIC_HINTS: usize = 200;
const MAX_TITLE_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicHint {
	pub slug: String,
	pub title: String,
}

/// Normalize a model- or metadata-supplied slug into a safe `DocumentPath`
/// component (lowercase Unicode/ASCII alphanumerics, `-`, `_`, max 48 chars).
pub fn normalize_slug(raw: &str) -> Option<String> {
	let mut out = String::new();
	let mut chars = 0usize;
	let mut pending_dash = false;
	for ch in raw.trim().chars().flat_map(char::to_lowercase) {
		if ch.is_alphanumeric() || ch == '_' {
			if pending_dash && !out.is_empty() {
				if chars + 1 > MAX_SLUG_CHARS || out.len() + 1 > 110 {
					break;
				}
				out.push('-');
				chars += 1;
			}
			pending_dash = false;
			if chars + 1 > MAX_SLUG_CHARS || out.len() + ch.len_utf8() > 110 {
				break;
			}
			out.push(ch);
			chars += 1;
		} else if !out.is_empty() {
			pending_dash = true;
		}
	}
	let trimmed = out.trim_matches(['-', '_']);
	if trimmed.is_empty() {
		return None;
	}
	let mut candidate = trimmed.to_owned();
	// `-part<number>` names the later parts of a split topic, so a topic of its
	// own never ends that way.
	if super::synthesis::is_part_path(&candidate)
		&& let Some(at) = candidate.rfind("-part")
	{
		candidate.replace_range(at..at + 1, "_");
	}
	super::documents::DocumentPath::parse(&format!("topics/{candidate}.md")).ok()?;
	Some(candidate)
}

/// Collapse whitespace and remove Markdown link brackets from a topic title.
pub fn sanitize_title(raw: &str) -> Option<String> {
	let mut out = String::new();
	let mut count = 0usize;
	let mut last_space = true;
	for ch in raw.chars() {
		if matches!(ch, '[' | ']') {
			continue;
		}
		if ch.is_whitespace() || ch.is_control() {
			if !last_space && count < MAX_TITLE_CHARS {
				out.push(' ');
				count += 1;
				last_space = true;
			}
		} else {
			if count >= MAX_TITLE_CHARS {
				break;
			}
			out.push(ch);
			count += 1;
			last_space = false;
		}
	}
	let trimmed = out.trim();
	(!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Normalize a one-line summary and cap it at [`MAX_SUMMARY_BYTES`] on a UTF-8 boundary.
pub fn sanitize_summary(raw: &str) -> Option<String> {
	let mut collapsed = String::new();
	let mut last_space = true;
	for ch in raw.chars() {
		if ch.is_whitespace() || ch.is_control() {
			if !last_space {
				collapsed.push(' ');
				last_space = true;
			}
		} else {
			collapsed.push(ch);
			last_space = false;
		}
	}
	let trimmed = collapsed.trim();
	if trimmed.is_empty() {
		return None;
	}
	if trimmed.len() <= MAX_SUMMARY_BYTES {
		return Some(trimmed.to_owned());
	}
	let ellipsis = "…";
	let limit = MAX_SUMMARY_BYTES - ellipsis.len();
	let end = trimmed.floor_char_boundary(limit.min(trimmed.len()));
	let prefix = trimmed[..end].trim_end();
	if prefix.is_empty() {
		return None;
	}
	Some(format!("{prefix}{ellipsis}"))
}

/// Derive a deterministic one-line summary from the first non-heading content line.
pub fn excerpt_from_body(body: &str) -> Option<String> {
	for raw_line in body.lines() {
		let trimmed = raw_line.trim();
		if trimmed.is_empty()
			|| trimmed.starts_with('#')
			|| trimmed.starts_with("<!--")
			|| trimmed == "---"
			|| trimmed.starts_with("[Next part](")
		{
			continue;
		}
		let stripped = trimmed
			.strip_prefix("- ")
			.or_else(|| trimmed.strip_prefix("* "))
			.unwrap_or(trimmed)
			.trim();
		if let Some(summary) = sanitize_summary(stripped) {
			return Some(summary);
		}
	}
	None
}

/// The hint that one row of an `INDEX.md` gives, if it names a topic.
fn index_hint(line: &str) -> Option<TopicHint> {
	let line = line.trim();
	let rest = line
		.strip_prefix("- [")
		.or_else(|| line.strip_prefix("* ["))?;
	let (title, rest) = rest.split_once("](")?;
	let (path, _) = rest.split_once(')')?;
	let slug = normalize_slug(path.trim().strip_prefix("topics/")?.strip_suffix(".md")?)?;
	let title = sanitize_title(title).unwrap_or_else(|| slug.clone());
	Some(TopicHint { slug, title })
}

/// Take up to `max` hints from the rows of an `INDEX.md`, one for each topic, and
/// return each with what its row carries. A row that gives no hint is left out,
/// so nothing depends on it.
pub fn index_hints<'a, T>(
	rows: impl IntoIterator<Item = (&'a str, T)>,
	max: usize,
) -> Vec<(TopicHint, T)> {
	let mut seen = BTreeSet::new();
	rows.into_iter()
		.filter_map(|(line, carried)| Some((index_hint(line)?, carried)))
		.filter(|(hint, _)| seen.insert(hint.slug.clone()))
		.take(max)
		.collect()
}

#[derive(Default)]
pub struct Episode {
	pub facts: Vec<Content>,
	pub incomplete: bool,
	pub topic_slug: Option<String>,
	pub title: Option<String>,
	pub summary: Option<String>,
}
impl Episode {
	pub fn merge(&mut self, facts: Vec<Content>, incomplete: bool) {
		self.incomplete |= incomplete;
		for fact in facts {
			if let Some(existing) = self.facts.iter_mut().find(|x| {
				x.text == fact.text && x.learning == fact.learning && x.occurred == fact.occurred
			}) {
				existing.evidence.extend(fact.evidence);
				existing.evidence.sort();
				existing.evidence.dedup();
			} else {
				self.facts.push(fact)
			}
		}
	}
	pub fn merge_meta(
		&mut self,
		topic_slug: Option<String>,
		title: Option<String>,
		summary: Option<String>,
	) {
		if self.topic_slug.is_none() {
			self.topic_slug = topic_slug.as_deref().and_then(normalize_slug);
		}
		if self.title.is_none() {
			self.title = title.as_deref().and_then(sanitize_title);
		}
		if self.summary.is_none() {
			self.summary = summary.as_deref().and_then(sanitize_summary);
		}
	}
	pub fn merge_episode(&mut self, other: Episode) {
		self.merge(other.facts, other.incomplete);
		self.merge_meta(other.topic_slug, other.title, other.summary);
	}
	pub fn status(&self) -> &'static str {
		if self.incomplete {
			"partial"
		} else if self.facts.is_empty() {
			"complete_empty"
		} else {
			"complete"
		}
	}
	pub fn markdown(&self) -> String {
		let mut body = String::from("# Memory Episode\n");
		for f in &self.facts {
			body.push_str(&format!("\n- {:?} — {}\n", f.learning, f.text));
		}
		body
	}
	pub fn metadata(
		&self,
		origin: &Origin,
		action: &str,
		system: &str,
		failure: Option<&str>,
		rationale: &Rationale,
	) -> Value {
		self.metadata_with_identity(
			origin, action, system, failure, rationale, None, None, None, None,
		)
	}

	#[allow(clippy::too_many_arguments)]
	pub fn metadata_with_identity(
		&self,
		origin: &Origin,
		action: &str,
		system: &str,
		failure: Option<&str>,
		rationale: &Rationale,
		source_id: Option<Uuid>,
		source_revision: Option<i64>,
		effective_at: Option<chrono::DateTime<chrono::Utc>>,
		canonical_source_key: Option<&str>,
	) -> Value {
		let aliases = self
			.facts
			.iter()
			.flat_map(|f| &f.entities)
			.flat_map(|e| std::iter::once(&e.name).chain(&e.aliases))
			.collect::<BTreeSet<_>>();
		let domains = self
			.facts
			.iter()
			.flat_map(|f| &f.entities)
			.map(|e| &e.category)
			.collect::<BTreeSet<_>>();
		let fact_ids: Vec<Uuid> = match (source_id, source_revision) {
			(Some(sid), Some(rev)) => self
				.facts
				.iter()
				.enumerate()
				.map(|(ordinal, fact)| {
					super::reconciliation::episode_fact_id(
						sid,
						rev,
						&origin.scope,
						ordinal,
						&fact.text,
					)
				})
				.collect(),
			_ => Vec::new(),
		};
		let mut value = json!({"origin_case_id":origin.independent_evidence(),"origin_run_id":origin.origin_run_id,
        "third_party_restricted":origin.third_party_restricted,"domain":domains,"system":system,"action":action,
        "aliases":aliases,"failure_kind":failure,"facts":self.facts,
         "topic_slug":self.topic_slug,"title":self.title,"summary":self.summary,
        "human_stated_rationale":rationale.human_stated_rationale,"context_inferred_rationale":rationale.context_inferred_rationale});
		if !fact_ids.is_empty() {
			value["fact_ids"] = json!(fact_ids);
		}
		if let Some(ts) = effective_at {
			value["effective_at"] = json!(ts);
		}
		if let Some(key) = canonical_source_key {
			value["canonical_source_key"] = json!(key);
		}
		if let MemoryScope::Node(node) = &origin.scope {
			value["origin_node"] = json!(node.as_str());
		}
		value
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn limited_sources_and_non_subject_partitions_cannot_be_promoted() {
		let node = NodeName::derived("acme");
		let subject = PersonalOwner::Subject("alice".into());
		for tenant in [true, false] {
			assert_eq!(
				destination(subject.clone(), true, &node, true, tenant),
				MemoryScope::Personal(subject.clone())
			);
		}
		assert_eq!(
			destination(subject.clone(), false, &node, true, false),
			MemoryScope::Node(node.clone())
		);
		assert_eq!(
			destination(subject, false, &node, true, true),
			MemoryScope::Tenant
		);
		let duty_id = Uuid::new_v4();
		let duty = |thread_generation| {
			destination(
				PersonalOwner::Duty {
					duty_id,
					thread_generation,
				},
				false,
				&node,
				true,
				true,
			)
		};
		assert_ne!(duty(1), duty(2));
		let home = PersonalOwner::RemoteParticipant {
			home_node: "home".into(),
			participant: "p".into(),
		};
		assert_eq!(
			destination(home.clone(), false, &node, true, true),
			MemoryScope::Personal(home)
		);
	}
	#[test]
	fn approval_never_attributes_an_inference_to_a_person() {
		let mut decision = json!({"approved":true});
		let inferred = Some("Correction preceded approval".into());
		assert_eq!(
			Rationale::approval(&decision, inferred.clone()).human_stated_rationale,
			None
		);
		decision["reason"] = json!("Within cap");
		assert_eq!(
			Rationale::approval(&decision, inferred.clone()),
			Rationale {
				human_stated_rationale: Some("Within cap".into()),
				context_inferred_rationale: inferred
			}
		);
	}
	#[test]
	fn a_live_alternative_does_not_replace_a_pin() {
		let pin = Payer::ChatGptPlan {
			connection: Uuid::new_v4(),
			identity: Uuid::new_v4(),
		};
		assert_eq!(deferral(true, None, None, 1), Some("route_unavailable"));
		for live in [None, Some(&Payer::DeploymentHosted)] {
			assert_eq!(
				deferral(true, Some(&pin), live, 1),
				Some("pinned_route_unavailable")
			);
		}
		assert_eq!(
			deferral(true, Some(&pin), Some(&pin), 0),
			Some("allowance_exhausted")
		);
		assert_eq!(deferral(true, Some(&pin), Some(&pin), 1), None);
	}

	#[test]
	fn slug_summary_and_index_hint_helpers_normalize_and_bound_inputs() {
		assert_eq!(
			normalize_slug("  Deploy / Checklist_v2!!  ").as_deref(),
			Some("deploy-checklist_v2")
		);
		assert_eq!(
			normalize_slug("../etc/passwd").as_deref(),
			Some("etc-passwd")
		);
		assert_eq!(normalize_slug("///---").as_deref(), None);
		// The sibling parts of a split `deploy` topic own `deploy-part2`.
		assert_eq!(
			normalize_slug("Deploy part2").as_deref(),
			Some("deploy_part2")
		);
		assert_eq!(
			normalize_slug("deploy-partner").as_deref(),
			Some("deploy-partner")
		);
		let long_slug = normalize_slug(&"a".repeat(80)).unwrap();
		assert_eq!(long_slug.chars().count(), MAX_SLUG_CHARS);

		let long_summary =
			sanitize_summary(&format!("line1\n\tline2 {}", "あ".repeat(60))).unwrap();
		assert!(long_summary.len() <= MAX_SUMMARY_BYTES);
		assert!(!long_summary.contains('\n'));
		assert!(long_summary.ends_with('…'));

		let index_body = "\
- [Deploy Rules](topics/deploy-rules.md) — [Verified] require sign-off
- [API Retry](topics/api-retry.md) — backoff on 429
- [Duplicate](topics/deploy-rules.md) — ignored duplicate
- [Ignored Non-Topic](notes/other.md) — skip
";
		let rows = || index_body.lines().zip(0..);
		let hints = vec![
			(
				TopicHint {
					slug: "deploy-rules".into(),
					title: "Deploy Rules".into(),
				},
				0,
			),
			(
				TopicHint {
					slug: "api-retry".into(),
					title: "API Retry".into(),
				},
				1,
			),
		];
		assert_eq!(index_hints(rows(), 1), hints[..1]);
		assert_eq!(index_hints(rows(), MAX_TOPIC_HINTS), hints);
	}
}
