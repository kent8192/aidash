//! Extractive synthesis over Phase 1 facts. No model call or authority change.
use super::{
	Verification,
	documents::{DocumentPath, IndexAllocation, KnowledgeMaturity, MemoryScope, ProvenanceRef},
	reconciliation::{ReasonCode, VerdictKind},
};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub type Sources = BTreeSet<ProvenanceRef>;
/// A byte is a conservative upper bound for a byte-level tokenizer, including
/// punctuation, newlines and non-ASCII text.
pub const TOPIC_BYTES: usize = 2000;

#[derive(Clone)]
pub struct Fact {
	pub id: Option<Uuid>,
	pub text: String,
	pub case: Uuid,
	pub run: Option<Uuid>,
	pub contradicted: bool,
	pub sources: Sources,
	pub origin_node: Option<String>,
	pub procedure_like: bool,
	pub multi_task_like: bool,
}

pub struct Direction {
	pub id: Option<Uuid>,
	pub wording: String,
	pub applicability: String,
	pub sources: Sources,
}

/// Active enforced Fact Supersession already verified via `fences::admit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSupersession {
	pub winner_fact_id: Uuid,
	pub loser_fact_id: Uuid,
	pub kind: VerdictKind,
	pub support_sources: Sources,
}

/// Active counter-evidence attached to a host-confirmed Verified amendment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCounterEvidence {
	pub amendment_id: Uuid,
	pub fact_id: Uuid,
	pub reason_code: ReasonCode,
	pub stage: u8,
	pub confidence_millionths: u32,
	pub sources: Sources,
}

#[derive(Default)]
pub struct Signal {
	pub episodes: Vec<Fact>,
	pub confirmed: Vec<Direction>,
	pub edits: Vec<(String, String, Sources)>,
	pub supersessions: Vec<ActiveSupersession>,
	pub counter_evidence: Vec<ActiveCounterEvidence>,
}

#[derive(Default, Debug)]
pub struct Page {
	pub body: String,
	pub edits: Vec<(String, String, Sources)>,
	pub sources: Sources,
	pub confirmed: bool,
	pub contradiction: bool,
	pub evidence: usize,
	/// Exact-match independent evidence excluding LLM Duplicate merge bonuses,
	/// used for conservative automated Skill/Playbook Candidate drafting.
	pub exact_evidence: usize,
	pub contributing_nodes: BTreeSet<String>,
	pub procedure_like: bool,
	pub multi_task_like: bool,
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
	exact_lineage: BTreeMap<(bool, Uuid), Vec<(bool, Uuid)>>,
	merged_lineage: BTreeMap<(bool, Uuid), Vec<(bool, Uuid)>>,
	sources: Sources,
	contradicted: bool,
	nodes: BTreeSet<String>,
	procedure_like: bool,
	multi_task_like: bool,
}
impl Claim {
	fn add_lineage(
		map: &mut BTreeMap<(bool, Uuid), Vec<(bool, Uuid)>>,
		case_id: Uuid,
		run_id: Option<Uuid>,
	) {
		let case = (false, case_id);
		map.entry(case).or_default();
		if let Some(run) = run_id {
			map.entry(case).or_default().push((true, run));
			map.entry((true, run)).or_default().push(case);
		}
	}

	// A shared Run joins case lineages even when a derivative bridges two
	// previously independent groups. Count components, not publications.
	fn add(&mut self, f: Fact, exact: bool) {
		if exact {
			Self::add_lineage(&mut self.exact_lineage, f.case, f.run);
		}
		Self::add_lineage(&mut self.merged_lineage, f.case, f.run);
		self.sources.extend(f.sources);
		self.contradicted |= f.contradicted;
		if let Some(node) = f.origin_node {
			self.nodes.insert(node);
		}
		self.procedure_like |= f.procedure_like;
		self.multi_task_like |= f.multi_task_like;
	}

	fn count_components(mut lineage: BTreeMap<(bool, Uuid), Vec<(bool, Uuid)>>) -> usize {
		let mut count = 0;
		while let Some((_, mut stack)) = lineage.pop_first() {
			count += 1;
			while let Some(key) = stack.pop() {
				if let Some(neighbors) = lineage.remove(&key) {
					stack.extend(neighbors)
				}
			}
		}
		count
	}

	fn independent_counts(&self) -> (usize, usize) {
		(
			Self::count_components(self.merged_lineage.clone()),
			Self::count_components(self.exact_lineage.clone()),
		)
	}
}

fn duplicate_root(mut id: Uuid, parents: &BTreeMap<Uuid, Uuid>) -> Uuid {
	let mut seen = BTreeSet::new();
	while let Some(&next) = parents.get(&id) {
		if !seen.insert(id) {
			break;
		}
		id = next;
	}
	id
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
		// Step 1: Build Duplicate equivalence classes (loser -> canonical winner).
		let mut dup_parent = BTreeMap::<Uuid, Uuid>::new();
		let mut dup_support = BTreeMap::<Uuid, Sources>::new();
		let mut sup_support = BTreeMap::<Uuid, Sources>::new();
		let mut superseded_ids = BTreeSet::<Uuid>::new();
		for edge in &self.supersessions {
			match edge.kind {
				VerdictKind::Duplicate => {
					if edge.winner_fact_id != edge.loser_fact_id {
						dup_parent.insert(edge.loser_fact_id, edge.winner_fact_id);
						dup_support
							.entry(edge.winner_fact_id)
							.or_default()
							.extend(edge.support_sources.iter().copied());
					}
				}
				VerdictKind::Supersede => {
					superseded_ids.insert(edge.loser_fact_id);
					sup_support
						.entry(edge.winner_fact_id)
						.or_default()
						.extend(edge.support_sources.iter().copied());
				}
			}
		}
		// Resolve superseded equivalence-class roots so superseding a canonical
		// representative supersedes its duplicate class consistently.
		let mut superseded_roots = BTreeSet::<Uuid>::new();
		for id in &superseded_ids {
			superseded_roots.insert(duplicate_root(*id, &dup_parent));
		}

		// Map surviving canonical Episode Fact IDs to their canonical text so
		// in-topic Duplicate losers merge lineage onto their canonical text.
		let mut canonical_text_by_id = BTreeMap::<Uuid, String>::new();
		for f in &self.episodes {
			if let Some(id) = f.id {
				let root = duplicate_root(id, &dup_parent);
				if root == id && !superseded_roots.contains(&root) {
					let text = f.text.trim().to_owned();
					if !text.is_empty() {
						canonical_text_by_id.insert(id, text);
					}
				}
			}
		}

		let mut claims = BTreeMap::<String, Claim>::new();
		for mut f in self.episodes {
			let trimmed = f.text.trim().to_owned();
			if trimmed.is_empty() {
				continue;
			}
			if let Some(id) = f.id {
				let root = duplicate_root(id, &dup_parent);
				if superseded_roots.contains(&root) || superseded_ids.contains(&id) {
					continue;
				}
				if root != id {
					// Duplicate loser: merge into in-topic canonical representative if present;
					// if the canonical representative lives in another topic, omit here.
					if let Some(target_text) = canonical_text_by_id.get(&root) {
						if let Some(extra) = dup_support.get(&root) {
							f.sources.extend(extra.iter().copied());
						}
						claims.entry(target_text.clone()).or_default().add(f, false);
					}
					continue;
				}
				if let Some(extra) = sup_support.get(&id) {
					f.sources.extend(extra.iter().copied());
				}
				if let Some(extra) = dup_support.get(&id) {
					f.sources.extend(extra.iter().copied());
				}
			}
			claims.entry(trimmed).or_default().add(f, true);
		}

		let mut counter_by_amendment = BTreeMap::<Uuid, Vec<&ActiveCounterEvidence>>::new();
		for item in &self.counter_evidence {
			counter_by_amendment
				.entry(item.amendment_id)
				.or_default()
				.push(item);
		}

		let mut pages = vec![];
		let mut append = |mut text: &str,
		                  sources: &Sources,
		                  confirmed: bool,
		                  contradiction: bool,
		                  evidence: usize,
		                  exact_evidence: usize,
		                  nodes: &BTreeSet<String>,
		                  procedure_like: bool,
		                  multi_task_like: bool,
		                  edit: Option<(&str, &str)>| {
			while !text.is_empty() {
				if pages
					.last()
					.is_none_or(|p: &Page| p.body.len() + text.len() > TOPIC_BYTES)
				{
					pages.push(Page::default());
				}
				let page = pages.last_mut().unwrap();
				let n = text.floor_char_boundary((TOPIC_BYTES - page.body.len()).min(text.len()));
				page.body.push_str(&text[..n]);
				page.sources.extend(sources);
				if let Some((date, line)) = edit {
					page.edits.push((date.into(), line.into(), sources.clone()));
				}
				page.confirmed |= confirmed;
				page.contradiction |= contradiction;
				page.evidence = page.evidence.max(evidence);
				page.exact_evidence = page.exact_evidence.max(exact_evidence);
				page.contributing_nodes.extend(nodes.iter().cloned());
				page.procedure_like |= procedure_like;
				page.multi_task_like |= multi_task_like;
				text = &text[n..];
			}
		};
		let empty_nodes = BTreeSet::new();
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
				0,
				&empty_nodes,
				false,
				false,
				None,
			);
			if let Some(amendment_id) = d.id
				&& let Some(items) = counter_by_amendment.get(&amendment_id)
			{
				for ce in items {
					append(
						&format!(
							"- [Contradicted counter-evidence, stage {}, reason {}, fact {}]\n",
							ce.stage,
							ce.reason_code.as_str(),
							ce.fact_id
						),
						&ce.sources,
						false,
						true,
						0,
						0,
						&empty_nodes,
						false,
						false,
						None,
					);
				}
			}
		}
		for (text, claim) in claims {
			let contradicted =
				claim.contradicted || self.confirmed.iter().any(|d| opposes(&d.wording, &text));
			let (count, exact_count) = claim.independent_counts();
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
				exact_count,
				&claim.nodes,
				claim.procedure_like,
				claim.multi_task_like,
				None,
			);
		}
		let compress = self.edits.iter().map(|(_, s, _)| s.len()).sum::<usize>() > TOPIC_BYTES;
		let mut seen = BTreeSet::new();
		let newest = self.edits.len().saturating_sub(1);
		for (i, (date, body, refs)) in self.edits.into_iter().enumerate() {
			for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
				if !seen.insert((line.to_string(), refs.clone())) {
					continue;
				}
				let end = if line.len() > TOPIC_BYTES - 64 || (compress && i != newest) {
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
					0,
					&empty_nodes,
					false,
					false,
					Some((&date, &format!("{}{suffix}", &line[..end]))),
				);
			}
		}
		pages
	}
}

pub fn resolve<'a>(mut path: &'a str, redirects: &'a BTreeMap<String, String>) -> Result<&'a str> {
	let mut seen = BTreeSet::new();
	while let Some(next) = redirects.get(path) {
		if !seen.insert(path) {
			return Err(Error::Invalid("cyclic memory redirect".into()));
		}
		path = next;
	}
	DocumentPath::parse(path)?;
	Ok(path)
}

pub struct Entry {
	pub path: String,
	pub title: String,
	pub sources: Sources,
}

#[derive(Default)]
pub struct Index {
	pub body: String,
	pub entries: BTreeMap<String, Sources>,
}

/// Stable domain order for periodic reorganization. Overflow pages remain
/// reachable by a content-free link which conveys no additional provenance.
pub fn indexes(scope: &MemoryScope, mut links: Vec<Entry>) -> Vec<Index> {
	let allocation = IndexAllocation::default();
	let cap = match scope {
		MemoryScope::Personal(_) => allocation.personal,
		MemoryScope::Node(_) => allocation.node,
		MemoryScope::Tenant => allocation.tenant,
	};
	links.sort_by(|a, b| (&a.title, &a.path).cmp(&(&b.title, &b.path)));
	let mut pages = vec![Index::default()];
	for link in links {
		let safe: String = link
			.title
			.chars()
			.filter(|c| c.is_alphanumeric() || *c == ' ')
			.take(24)
			.collect();
		let mut line = format!("- [{safe}]({})\n", link.path);
		if line.len() > cap - 48 {
			line = format!("- {safe} (see memory_list)\n")
		}
		let n = pages.len();
		let page = pages.last_mut().unwrap();
		if page.body.len() + line.len() > cap - 48 {
			page.body.push_str(&format!("[More](indexes/{n}.md)\n"));
			pages.push(Index::default());
		}
		let page = pages.last_mut().unwrap();
		page.body.push_str(&line);
		page.entries.insert(link.path, link.sources);
	}
	pages
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::memory::documents::PersonalOwner;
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
				id: None,
				text: "retain receipts".into(),
				case: Uuid::from_u128(case),
				run: Some(Uuid::from_u128(run)),
				contradicted: false,
				sources: source(),
				origin_node: None,
				procedure_like: false,
				multi_task_like: false,
			});
		}
		let p = s.consolidate().pop().unwrap();
		assert_eq!(p.evidence, 3);
		assert_eq!(p.exact_evidence, 3);
		assert_eq!(p.maturity(), KnowledgeMaturity::Convention);
		assert_eq!(p.verification(), Verification::Supported);
		assert_eq!(p.sources.len(), 6);
	}
	#[test]
	fn verified_conditions_survive_compression_and_counterevidence() {
		let mut s = Signal::default();
		let wording = "do not release";
		let condition = "  until signed  日本語  ";
		let amendment_id = Uuid::new_v4();
		s.confirmed.push(Direction {
			id: Some(amendment_id),
			wording: wording.into(),
			applicability: condition.into(),
			sources: source(),
		});
		let fact_id = Uuid::new_v4();
		s.episodes.push(Fact {
			id: Some(fact_id),
			text: "release".into(),
			case: Uuid::new_v4(),
			run: None,
			contradicted: false,
			sources: source(),
			origin_node: None,
			procedure_like: false,
			multi_task_like: false,
		});
		s.counter_evidence.push(ActiveCounterEvidence {
			amendment_id,
			fact_id,
			reason_code: ReasonCode::VerifiedConflict,
			stage: 1,
			confidence_millionths: 920_000,
			sources: source(),
		});
		for i in 0..24 {
			s.edits.push((
				"2026-12-01".into(),
				format!("note {i} {}", "更新".repeat(90)),
				source(),
			))
		}
		let pages = s.consolidate();
		assert!(pages.len() > 1 && pages.iter().all(|p| p.body.len() <= TOPIC_BYTES));
		assert_eq!(pages[0].verification(), Verification::Verified);
		let body = pages.into_iter().map(|p| p.body).collect::<String>();
		for text in [
			wording,
			condition,
			"Contradicted",
			"verified_conflict",
			"2026-12-01",
			"…",
		] {
			assert!(body.contains(text))
		}
	}
	#[test]
	fn supersession_excludes_losers_and_duplicate_merges_lineage_without_inflating_exact_evidence()
	{
		let mut s = Signal::default();
		let old_id = Uuid::from_u128(1);
		let new_id = Uuid::from_u128(2);
		let dup_id = Uuid::from_u128(3);
		let old_src = source();
		let new_src = source();
		let dup_src = source();
		s.episodes.push(Fact {
			id: Some(old_id),
			text: "timeout is 30s".into(),
			case: Uuid::from_u128(10),
			run: None,
			contradicted: false,
			sources: old_src.clone(),
			origin_node: Some("legacy-node".into()),
			procedure_like: true,
			multi_task_like: false,
		});
		s.episodes.push(Fact {
			id: Some(new_id),
			text: "timeout is 60s".into(),
			case: Uuid::from_u128(20),
			run: None,
			contradicted: false,
			sources: new_src.clone(),
			origin_node: Some("eng".into()),
			procedure_like: false,
			multi_task_like: false,
		});
		s.episodes.push(Fact {
			id: Some(dup_id),
			text: "set timeout to sixty seconds".into(),
			case: Uuid::from_u128(30),
			run: None,
			contradicted: false,
			sources: dup_src.clone(),
			origin_node: Some("ops".into()),
			procedure_like: false,
			multi_task_like: false,
		});
		s.supersessions.push(ActiveSupersession {
			winner_fact_id: new_id,
			loser_fact_id: old_id,
			kind: VerdictKind::Supersede,
			support_sources: BTreeSet::new(),
		});
		s.supersessions.push(ActiveSupersession {
			winner_fact_id: new_id,
			loser_fact_id: dup_id,
			kind: VerdictKind::Duplicate,
			support_sources: BTreeSet::new(),
		});
		let page = s.consolidate().pop().unwrap();
		assert!(!page.body.contains("timeout is 30s"));
		assert!(!page.body.contains("sixty seconds"));
		assert!(page.body.contains("timeout is 60s"));
		assert_eq!(page.evidence, 2);
		assert_eq!(page.exact_evidence, 1);
		assert_eq!(page.maturity(), KnowledgeMaturity::Pattern);
		assert_eq!(page.verification(), Verification::Supported);
		assert!(!page.contributing_nodes.contains("legacy-node"));
		assert!(!page.procedure_like);
		assert!(page.sources.is_superset(&new_src));
		assert!(page.sources.is_superset(&dup_src));
		assert!(page.sources.is_disjoint(&old_src));
	}
	#[test]
	fn navigation_has_bounded_pages_and_no_circular_redirects() {
		let mut redirects = BTreeMap::from([("a".into(), "b".into()), ("b".into(), "c".into())]);
		assert_eq!(resolve("a", &redirects).unwrap(), "c");
		redirects.insert("c".into(), "a".into());
		assert!(resolve("a", &redirects).is_err());
		let entries = (0..100)
			.map(|i| Entry {
				path: format!("topics/{i}.md"),
				title: "手順".into(),
				sources: source(),
			})
			.collect();
		let pages = indexes(
			&MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			entries,
		);
		assert!(pages.len() > 1);
		assert!(pages.iter().all(|p| p.body.len() <= 400));
		assert_eq!(
			pages
				.iter()
				.flat_map(|p| p.entries.values())
				.flatten()
				.collect::<BTreeSet<_>>()
				.len(),
			100
		);
	}
}
