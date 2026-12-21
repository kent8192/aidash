//! Extractive synthesis over Phase 1 facts. No model call or authority change.
use super::{
	Verification,
	documents::{DocumentPath, IndexAllocation, KnowledgeMaturity, MemoryScope, ProvenanceRef},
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
	fn verified_conditions_survive_compression_and_counterevidence() {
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
		for text in [wording, condition, "Contradicted", "2026-12-01", "…"] {
			assert!(body.contains(text))
		}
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
