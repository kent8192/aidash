//! Extractive synthesis over Phase 1 facts. No model call or authority change.
use super::{
	Verification,
	documents::{DocumentPath, IndexAllocation, KnowledgeMaturity, ProvenanceRef},
	dreaming::{sanitize_summary, sanitize_title},
};
use crate::Result;
use chrono::{DateTime, Utc};
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet},
};
use uuid::Uuid;

pub type Sources = BTreeSet<ProvenanceRef>;
/// Per-part UTF-8 byte ceiling for synthesized `Memory Topic` documents (ADR 0241 / ADR 0242).
pub const TOPIC_BYTES: usize = 16 * 1024;
/// Reserved tail bytes so a split part can append `[Next part](...)` without exceeding `TOPIC_BYTES`.
const NEXT_PART_RESERVE: usize = 192;

#[derive(Clone)]
pub struct Fact {
	pub text: String,
	pub case: Uuid,
	pub run: Option<Uuid>,
	pub contradicted: bool,
	pub sources: Sources,
}

pub struct Direction {
	pub wording: String,
	pub applicability: String,
	pub sources: Sources,
}

#[derive(Default)]
pub struct Signal {
	pub episodes: Vec<Fact>,
	pub confirmed: Vec<Direction>,
	pub edits: Vec<(String, String, Sources)>,
}

#[derive(Default, Debug)]
pub struct Page {
	pub body: String,
	pub edits: Vec<(String, String, Sources)>,
	pub sources: Sources,
	pub confirmed: bool,
	pub contradiction: bool,
	pub evidence: usize,
}
impl Page {
	pub fn maturity(&self) -> KnowledgeMaturity {
		match self.evidence {
			0 | 1 => KnowledgeMaturity::Episode,
			2 => KnowledgeMaturity::Pattern,
			_ => KnowledgeMaturity::Convention,
		}
	}
	pub fn verification(&self) -> Verification {
		if self.confirmed {
			Verification::Verified
		} else if self.contradiction {
			Verification::Contradicted
		} else if self.evidence >= 2 {
			Verification::Supported
		} else if self.evidence == 1 {
			Verification::Recorded
		} else {
			Verification::Unverified
		}
	}
}

#[derive(Default)]
struct Claim {
	lineage: BTreeMap<(bool, Uuid), Vec<(bool, Uuid)>>,
	sources: Sources,
	contradicted: bool,
}
impl Claim {
	// A shared Run joins case lineages even when a derivative bridges two
	// previously independent groups. Count components, not publications.
	fn add(&mut self, f: Fact) {
		let case = (false, f.case);
		self.lineage.entry(case).or_default();
		if let Some(run) = f.run {
			self.lineage.entry(case).or_default().push((true, run));
			self.lineage.entry((true, run)).or_default().push(case);
		}
		self.sources.extend(f.sources);
		self.contradicted |= f.contradicted;
	}
	fn independent(&mut self) -> usize {
		let mut count = 0;
		while let Some((_, mut stack)) = self.lineage.pop_first() {
			count += 1;
			while let Some(key) = stack.pop() {
				if let Some(neighbors) = self.lineage.remove(&key) {
					stack.extend(neighbors)
				}
			}
		}
		count
	}
}

fn opposes(a: &str, b: &str) -> bool {
	let a = a.trim().to_lowercase();
	let b = b.trim().to_lowercase();
	if let (Some((k, v)), Some((key, value))) = (a.split_once('='), b.split_once('=')) {
		return k.trim() == key.trim() && v.trim() != value.trim();
	}
	let positive = |s: &str| {
		s.replace("do not ", "")
			.replace("never ", "")
			.replace("don't ", "")
			.replace(" not ", " ")
	};
	a != b && positive(&a) == positive(&b)
}

impl Signal {
	pub fn consolidate(self) -> Vec<Page> {
		let page_budget = TOPIC_BYTES - NEXT_PART_RESERVE;
		let mut claims = BTreeMap::<String, Claim>::new();
		for f in self.episodes {
			let text = f.text.trim().to_owned();
			if !text.is_empty() {
				claims.entry(text).or_default().add(f);
			}
		}
		let mut pages = vec![];
		let mut append = |mut text: &str,
		                  sources: &Sources,
		                  confirmed: bool,
		                  contradiction: bool,
		                  evidence: usize,
		                  edit: Option<(&str, &str)>| {
			while !text.is_empty() {
				if pages
					.last()
					.is_none_or(|p: &Page| p.body.len() + text.len() > page_budget)
				{
					pages.push(Page::default());
				}
				let page = pages.last_mut().unwrap();
				let n = text.floor_char_boundary((page_budget - page.body.len()).min(text.len()));
				page.body.push_str(&text[..n]);
				page.sources.extend(sources);
				if let Some((date, line)) = edit {
					page.edits.push((date.into(), line.into(), sources.clone()));
				}
				page.confirmed |= confirmed;
				page.contradiction |= contradiction;
				page.evidence = page.evidence.max(evidence);
				text = &text[n..];
			}
		};
		for d in &self.confirmed {
			append(
				&format!(
					"[Verified] {}\nApplies when: {}\n",
					&d.wording, &d.applicability
				),
				&d.sources,
				true,
				false,
				0,
				None,
			);
		}
		for (text, mut claim) in claims {
			let contradicted =
				claim.contradicted || self.confirmed.iter().any(|d| opposes(&d.wording, &text));
			let count = claim.independent();
			let label = if contradicted {
				"Contradicted"
			} else if count > 1 {
				"Supported"
			} else {
				"Recorded"
			};
			append(
				&format!("- [{label}, {count} independent] {text}\n"),
				&claim.sources,
				false,
				contradicted,
				count,
				None,
			);
		}
		let compress = self.edits.iter().map(|(_, s, _)| s.len()).sum::<usize>() > page_budget;
		let mut seen = BTreeSet::new();
		let newest = self.edits.len().saturating_sub(1);
		for (i, (date, body, refs)) in self.edits.into_iter().enumerate() {
			for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
				if !seen.insert((line.to_string(), refs.clone())) {
					continue;
				}
				let end = if line.len() > page_budget - 64 || (compress && i != newest) {
					line.floor_char_boundary(line.len().min(192))
				} else {
					line.len()
				};
				let suffix = if end < line.len() { "…" } else { "" };
				append(
					&format!("- [{date}] {}{suffix}\n", &line[..end]),
					&refs,
					false,
					false,
					0,
					Some((&date, &format!("{}{suffix}", &line[..end]))),
				);
			}
		}
		pages
	}
}

/// Keep Part 1 at `canonical` (`topics/<slug>.md`) and spill subsequent parts
/// into sibling files (`topics/<slug>-part2.md`, `topics/<slug>-part3.md`, ...).
pub fn split_part_path(canonical: &str, part_index: usize) -> Result<String> {
	let path = if part_index == 0 {
		canonical.to_owned()
	} else if let Some(stem) = canonical.strip_suffix(".md") {
		format!("{stem}-part{}.md", part_index + 1)
	} else {
		format!("{canonical}-part{}", part_index + 1)
	};
	DocumentPath::parse(&path)?;
	Ok(path)
}

/// Compute sibling part paths and append `[Next part](...)` links to every
/// non-final part while keeping every part within [`TOPIC_BYTES`].
pub fn attach_part_links(canonical: &str, pages: &mut [Page]) -> Result<Vec<String>> {
	let paths: Vec<String> = (0..pages.len())
		.map(|i| split_part_path(canonical, i))
		.collect::<Result<Vec<_>>>()?;
	for i in 0..pages.len().saturating_sub(1) {
		let link = format!("\n[Next part]({})\n", paths[i + 1]);
		if pages[i].body.len() + link.len() <= TOPIC_BYTES {
			pages[i].body.push_str(&link);
		}
	}
	Ok(paths)
}

pub struct Entry {
	pub path: String,
	pub title: String,
	pub summary: String,
	pub verified: bool,
	pub maturity: KnowledgeMaturity,
	pub independent_evidence: usize,
	pub updated_at: DateTime<Utc>,
	pub sources: Sources,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Index {
	pub body: String,
	pub entries: BTreeMap<String, Sources>,
	pub bytes: usize,
	pub lines: usize,
	pub omitted_count: usize,
	pub truncated: bool,
}

fn maturity_rank(maturity: KnowledgeMaturity) -> u8 {
	match maturity {
		KnowledgeMaturity::Candidate | KnowledgeMaturity::Convention => 0,
		KnowledgeMaturity::Pattern => 1,
		KnowledgeMaturity::Episode => 2,
	}
}

/// Build a single bounded `INDEX.md` page ordered by:
/// `Verified` first -> `KnowledgeMaturity` -> `independent_evidence` desc ->
/// `updated_at` desc -> `virtual_path` asc (ADR 0241 / ADR 0242).
pub fn index(mut links: Vec<Entry>) -> Index {
	links.sort_by(|a, b| {
		(
			!a.verified,
			maturity_rank(a.maturity),
			Reverse(a.independent_evidence),
			Reverse(a.updated_at),
			a.path.as_str(),
		)
			.cmp(&(
				!b.verified,
				maturity_rank(b.maturity),
				Reverse(b.independent_evidence),
				Reverse(b.updated_at),
				b.path.as_str(),
			))
	});

	let mut out = Index::default();
	let total = links.len();
	for (i, link) in links.into_iter().enumerate() {
		if out.lines >= IndexAllocation::MAX_SCOPE_LINES {
			out.omitted_count = total - i;
			out.truncated = true;
			break;
		}
		let title = sanitize_title(&link.title).unwrap_or_else(|| link.path.clone());
		let summary = sanitize_summary(&link.summary);
		let line = match (link.verified, summary) {
			(true, Some(s)) => format!("- [{title}]({}) — [Verified] {s}\n", link.path),
			(true, None) => format!("- [{title}]({}) — [Verified]\n", link.path),
			(false, Some(s)) => format!("- [{title}]({}) — {s}\n", link.path),
			(false, None) => format!("- [{title}]({})\n", link.path),
		};
		if out.body.len() + line.len() > IndexAllocation::MAX_SCOPE_BYTES {
			out.omitted_count = total - i;
			out.truncated = true;
			break;
		}
		out.body.push_str(&line);
		out.lines += 1;
		out.entries.insert(link.path, link.sources);
	}
	out.bytes = out.body.len();
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use chrono::TimeZone;

	fn source() -> Sources {
		BTreeSet::from([ProvenanceRef {
			source_id: Uuid::new_v4(),
			source_revision: 1,
			grant_id: None,
		}])
	}
	#[test]
	fn maturity_counts_connected_lineages_per_claim_and_never_confers_verification() {
		let mut s = Signal::default();
		for (case, run) in [(1, 10), (2, 20), (2, 10), (1, 30), (3, 40), (4, 50)] {
			s.episodes.push(Fact {
				text: "retain receipts".into(),
				case: Uuid::from_u128(case),
				run: Some(Uuid::from_u128(run)),
				contradicted: false,
				sources: source(),
			});
		}
		let p = s.consolidate().pop().unwrap();
		assert_eq!(p.evidence, 3);
		assert_eq!(p.maturity(), KnowledgeMaturity::Convention);
		assert_eq!(p.verification(), Verification::Supported);
		assert_eq!(p.sources.len(), 6);
	}
	#[test]
	fn verified_conditions_survive_compression_and_in_place_part_splitting() {
		let mut s = Signal::default();
		let wording = "do not release";
		let condition = "  until signed  日本語  ";
		s.confirmed.push(Direction {
			wording: wording.into(),
			applicability: condition.into(),
			sources: source(),
		});
		s.episodes.push(Fact {
			text: "release".into(),
			case: Uuid::new_v4(),
			run: None,
			contradicted: false,
			sources: source(),
		});
		for i in 0..160 {
			s.edits.push((
				"2026-12-01".into(),
				format!("note {i} {}", "更新".repeat(90)),
				source(),
			))
		}
		let mut pages = s.consolidate();
		let paths = attach_part_links("topics/release-policy.md", &mut pages).unwrap();
		assert!(pages.len() > 1);
		assert_eq!(paths[0], "topics/release-policy.md");
		assert_eq!(paths[1], "topics/release-policy-part2.md");
		assert!(
			pages[0]
				.body
				.contains("[Next part](topics/release-policy-part2.md)")
		);
		assert!(pages.iter().all(|p| p.body.len() <= TOPIC_BYTES));
		assert_eq!(pages[0].verification(), Verification::Verified);
		let body = pages.into_iter().map(|p| p.body).collect::<String>();
		for text in [wording, condition, "Contradicted", "2026-12-01", "…"] {
			assert!(body.contains(text))
		}
	}
	#[test]
	fn index_orders_by_verified_maturity_evidence_recency_and_bounds_25kib_200_lines() {
		let t1 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
		let t2 = Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap();
		let entries = vec![
			Entry {
				path: "topics/ep-new.md".into(),
				title: "Episode New".into(),
				summary: "recent single episode".into(),
				verified: false,
				maturity: KnowledgeMaturity::Episode,
				independent_evidence: 1,
				updated_at: t2,
				sources: source(),
			},
			Entry {
				path: "topics/conv-hi.md".into(),
				title: "Convention Hi".into(),
				summary: "high evidence".into(),
				verified: false,
				maturity: KnowledgeMaturity::Convention,
				independent_evidence: 5,
				updated_at: t1,
				sources: source(),
			},
			Entry {
				path: "topics/conv-lo.md".into(),
				title: "Convention Lo".into(),
				summary: "lower evidence".into(),
				verified: false,
				maturity: KnowledgeMaturity::Convention,
				independent_evidence: 3,
				updated_at: t2,
				sources: source(),
			},
			Entry {
				path: "topics/verified-old.md".into(),
				title: "Verified Rule".into(),
				summary: "must approve before deploy".into(),
				verified: true,
				maturity: KnowledgeMaturity::Episode,
				independent_evidence: 1,
				updated_at: t1,
				sources: source(),
			},
		];
		let built = index(entries);
		assert!(!built.truncated);
		assert_eq!(built.omitted_count, 0);
		assert_eq!(built.lines, 4);
		let lines: Vec<_> = built.body.lines().collect();
		assert!(lines[0].contains("topics/verified-old.md") && lines[0].contains("[Verified]"));
		assert!(lines[1].contains("topics/conv-hi.md"));
		assert!(lines[2].contains("topics/conv-lo.md"));
		assert!(lines[3].contains("topics/ep-new.md"));

		// 250 entries cap at 200 lines (no overflow pages) and report omitted_count = 50.
		let many = (0..250)
			.map(|i| Entry {
				path: format!("topics/item-{i:03}.md"),
				title: format!("Item {i:03}"),
				summary: "concise summary".into(),
				verified: false,
				maturity: KnowledgeMaturity::Episode,
				independent_evidence: 1,
				updated_at: t1,
				sources: source(),
			})
			.collect();
		let capped = index(many);
		assert!(capped.truncated);
		assert_eq!(capped.lines, IndexAllocation::MAX_SCOPE_LINES);
		assert_eq!(capped.omitted_count, 50);
		assert!(capped.bytes <= IndexAllocation::MAX_SCOPE_BYTES);
		assert!(!capped.body.contains("indexes/"));
	}
}
