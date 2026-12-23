//! Extractive synthesis over Phase 1 facts. No model call or authority change.
use super::{
	Verification,
	documents::{DocumentPath, IndexAllocation, KnowledgeMaturity, ProvenanceRef},
	dreaming::{sanitize_summary, sanitize_title},
	edit::{Piece, block, conditions, is_amendment_heading, is_condition, pieces},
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
/// Bytes of one part that hold content.
pub(super) const PAGE_BYTES: usize = TOPIC_BYTES - NEXT_PART_RESERVE;
/// Largest stored section, markers included. It leaves room in a part for the
/// note that marks a section as superseded.
pub const MAX_SECTION_BYTES: usize = 15 * 1024;
/// Length that older unverified lines keep once a topic outgrows one part.
const COMPRESSED_LINE_BYTES: usize = 192;
/// Label that only the host writes, in front of confirmed wording.
const VERIFIED_LABEL: &str = "[verified]";

pub fn has_verified_label(text: &str) -> bool {
	text.to_ascii_lowercase().contains(VERIFIED_LABEL)
}

/// Drop every spelling of the host's label from text a model or a person wrote.
fn without_verified_label(text: &str) -> String {
	let mut text = text.to_owned();
	while let Some(at) = text.to_ascii_lowercase().find(VERIFIED_LABEL) {
		text.replace_range(at..at + VERIFIED_LABEL.len(), "");
	}
	text
}

#[derive(Clone)]
pub struct Fact {
	pub text: String,
	pub case: Uuid,
	pub run: Option<Uuid>,
	pub contradicted: bool,
	pub sources: Sources,
}

/// A dated edit: the date, its text, and the sources of that text.
pub type Edit = (String, String, Sources);

pub struct Direction {
	/// The amendment that recorded the confirmation.
	pub id: Uuid,
	/// Stable ID of the section that a person confirmed.
	pub section: String,
	pub confirmed_on: String,
	pub wording: String,
	pub applicability: String,
	/// What the confirmation rests on.
	pub sources: Sources,
	/// What the confirmed text itself rests on. A person can confirm text that
	/// was there before, and it stays when only the confirmation is withdrawn.
	pub text_sources: Sources,
}

#[derive(Default)]
pub struct Signal {
	pub episodes: Vec<Fact>,
	pub confirmed: Vec<Direction>,
	/// Everything else that was written by hand. A confirmed section is taken
	/// out with [`take_section`], so that it is written only once.
	pub edits: Vec<Edit>,
}

#[derive(Default, Debug)]
pub struct Page {
	pub body: String,
	pub edits: Vec<Edit>,
	pub sources: Sources,
	/// The amendments in force on this page, with the section each one confirms.
	/// The stored page keeps this mapping, because wording and section IDs do
	/// not identify a confirmation once the topic was rebuilt.
	pub confirmed: BTreeMap<Uuid, String>,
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
		if !self.confirmed.is_empty() {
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

/// Sections already written, so that every ID stays unique within a topic.
#[derive(Default)]
struct Written {
	seen: BTreeSet<(String, String)>,
	ids: BTreeSet<String>,
}
impl Written {
	/// The stored blocks for one edited section, or none if it is already written.
	fn edited(&mut self, id: &str, content: &str) -> Vec<(String, String)> {
		if !self.seen.insert((id.to_owned(), content.to_owned())) {
			return vec![];
		}
		self.blocks(id, content)
	}
	/// The stored blocks for one section, each with its ID. Text too large for
	/// one part continues in further sections.
	fn blocks(&mut self, id: &str, content: &str) -> Vec<(String, String)> {
		// The line break after the block and a short ID suffix.
		let limit = PAGE_BYTES.saturating_sub(block(id, "").len() + 16).max(4);
		let mut blocks = vec![];
		let mut rest = content;
		while !rest.is_empty() {
			let (head, tail) = rest.split_at(rest.floor_char_boundary(limit.min(rest.len())));
			let mut unique = id.to_owned();
			let mut n = 2;
			while !self.ids.insert(unique.clone()) {
				unique = format!("{id}-{n}");
				n += 1;
			}
			let text = block(&unique, head);
			blocks.push((unique, text));
			rest = tail;
		}
		blocks
	}
}

fn shorten(line: &str) -> String {
	if line.len() <= COMPRESSED_LINE_BYTES {
		return line.to_owned();
	}
	format!(
		"{}…",
		&line[..line.floor_char_boundary(COMPRESSED_LINE_BYTES)]
	)
}

/// Edits of a synthesized document that `memory_amend` changed afterwards. Its
/// body also holds lines that the host rendered from other inputs. Those come
/// back from the inputs themselves, so only sections and the headings of new
/// amendments are taken from the body.
pub fn amended(prior: Vec<Edit>, date: &str, body: &str, sources: &Sources) -> Vec<Edit> {
	let current: Vec<String> = pieces(body)
		.into_iter()
		.filter_map(|piece| match piece {
			Piece::Section { id, content } => Some(block(id, content)),
			Piece::Line(line) => is_amendment_heading(line).then(|| line.to_owned()),
		})
		.collect();
	let mut edits: Vec<_> = prior
		.into_iter()
		.filter(|(_, text, _)| {
			!matches!(pieces(text)[..], [Piece::Section { .. }]) || current.contains(text)
		})
		.collect();
	for text in current {
		if !edits.iter().any(|(_, old, _)| *old == text) {
			edits.push((date.to_owned(), text, sources.clone()));
		}
	}
	edits
}

/// Give every section and line of these edits an entry of its own, so that
/// [`amended`] can replace one and leave the rest.
pub fn separate(edits: Vec<Edit>) -> Vec<Edit> {
	edits
		.into_iter()
		.flat_map(|(date, text, sources)| {
			pieces(&text)
				.into_iter()
				.filter_map(|piece| match piece {
					Piece::Section { id, content } => Some(block(id, content)),
					Piece::Line(line) => {
						(!line.trim().is_empty() && !is_condition(line)).then(|| line.to_owned())
					}
				})
				.map(|text| (date.clone(), text, sources.clone()))
				.collect::<Vec<_>>()
		})
		.collect()
}

/// Remove a section from the edits of the document that holds it.
pub fn take_section(edits: &mut Vec<Edit>, id: &str) -> Option<Edit> {
	for i in 0..edits.len() {
		let (date, text, sources) = &mut edits[i];
		let Some(content) = pieces(text).into_iter().find_map(|piece| match piece {
			Piece::Section { id: found, content } if found == id => Some(content.to_owned()),
			_ => None,
		}) else {
			continue;
		};
		let taken = (date.clone(), content, sources.clone());
		*text = text.replacen(&block(id, &taken.1), "", 1);
		if text.trim().is_empty() {
			edits.remove(i);
		}
		return Some(taken);
	}
	None
}

impl Signal {
	pub fn consolidate(self) -> Vec<Page> {
		let page_budget = PAGE_BYTES;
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
		                  confirmed: Option<(Uuid, &str)>,
		                  contradiction: bool,
		                  evidence: usize,
		                  edit: Option<(&str, &str, &Sources)>| {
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
				if let Some((date, line, from)) = edit {
					page.edits.push((date.into(), line.into(), from.clone()));
				}
				if let Some((id, section)) = confirmed {
					page.confirmed.insert(id, section.to_owned());
				}
				page.contradiction |= contradiction;
				page.evidence = page.evidence.max(evidence);
				text = &text[n..];
			}
		};
		// Sections stay addressable: memory_amend finds them by their markers.
		// The confirmed ones come first, are never compressed, and come back
		// when a rebuild lost the document that held them.
		let mut written = Written::default();
		for d in &self.confirmed {
			let mut host = conditions(&d.applicability);
			let sources = &d.sources | &d.text_sources;
			for (i, (id, block)) in written
				.blocks(&d.section, &d.wording)
				.into_iter()
				.enumerate()
			{
				if host.len() + block.len() + 1 > page_budget {
					append(&host, &sources, None, false, 0, None);
					host.clear();
				}
				append(
					&format!("{host}{block}\n"),
					&sources,
					// An overlong wording is addressed by its first section.
					(i == 0).then_some((d.id, id.as_str())),
					false,
					0,
					Some((&d.confirmed_on, &block, &d.text_sources)),
				);
				host.clear();
			}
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
				None,
				contradicted,
				count,
				None,
			);
		}
		let compress = self.edits.iter().map(|(_, s, _)| s.len()).sum::<usize>() > page_budget;
		let mut seen = BTreeSet::new();
		let newest = self.edits.len().saturating_sub(1);
		for (i, (date, body, refs)) in self.edits.into_iter().enumerate() {
			let compress = compress && i != newest;
			for piece in pieces(&body) {
				let line = match piece {
					Piece::Section { id, content } => {
						let content = if compress {
							let lines: Vec<_> = content.lines().map(shorten).collect();
							lines.join("\n")
						} else {
							content.to_owned()
						};
						for (_, block) in written.edited(id, &content) {
							append(
								&format!("{block}\n"),
								&refs,
								None,
								false,
								0,
								Some((&date, &block, &refs)),
							);
						}
						continue;
					}
					// The host writes these again from the directions themselves.
					Piece::Line(line) if is_condition(line) => continue,
					Piece::Line(line) => line.trim(),
				};
				if line.is_empty() || !seen.insert((line.to_string(), refs.clone())) {
					continue;
				}
				let line = if compress || line.len() > page_budget - 64 {
					shorten(line)
				} else {
					line.to_owned()
				};
				append(
					&format!("- [{date}] {line}\n"),
					&refs,
					None,
					false,
					0,
					Some((&date, &line, &refs)),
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

/// Whether [`split_part_path`] could produce `path` for some other topic.
pub fn is_part_path(path: &str) -> bool {
	path.strip_suffix(".md")
		.unwrap_or(path)
		.rsplit_once("-part")
		.is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The document an `INDEX.md` row points at. Titles hold no brackets, so the
/// first link is the row's own. A summary may contain further links.
pub fn entry_path(line: &str) -> Option<&str> {
	let (_, rest) = line.trim().strip_prefix("- [")?.split_once("](")?;
	rest.split_once(')').map(|(path, _)| path.trim())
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
		let summary = sanitize_summary(&without_verified_label(&link.summary));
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
	use crate::memory::edit::Amend;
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
			id: Uuid::from_u128(1),
			section: "policy".into(),
			confirmed_on: "2026-12-02".into(),
			wording: wording.into(),
			applicability: condition.into(),
			sources: source(),
			text_sources: source(),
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
		// The wording exists once, under the label that states its condition.
		assert_eq!(body.matches(wording).count(), 1);
		assert!(body.starts_with(&format!(
			"[Verified] Applies when: {condition}\n{}\n",
			block("policy", wording)
		)));
	}
	#[test]
	fn sections_stay_addressable_through_repeated_synthesis() {
		let edit = |value: serde_json::Value| -> Amend { serde_json::from_value(value).unwrap() };
		let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
		let create = edit(serde_json::json!({
			"scope":"tenant","path":"topics/deploy.md","operation":"create","expected_revision":0,
			"idempotency_key":"a","reason":"rule","section_id":"rule","content":"# Rule\n\nSign off"
		}));
		let append = edit(serde_json::json!({
			"scope":"tenant","path":"topics/deploy.md","operation":"append_amendment",
			"expected_revision":1,"idempotency_key":"b","reason":"more","content":"Notify the team"
		}));
		let body = append
			.preview(&create.preview("", false, date).unwrap(), false, date)
			.unwrap();
		let refs = source();
		let mut edits = vec![("2026-12-19".to_owned(), body, refs.clone())];
		// Enough older text to split the topic and compress what nobody confirmed.
		for i in 0..200 {
			edits.insert(
				0,
				(
					"2026-12-01".into(),
					format!("note {i} {}", "x".repeat(180)),
					refs.clone(),
				),
			);
		}
		let direction = Uuid::from_u128(1);
		let confirmation = source();
		let synthesize = |mut edits: Vec<Edit>| {
			let (confirmed_on, wording, text_sources) = take_section(&mut edits, "rule").unwrap();
			Signal {
				edits,
				confirmed: vec![Direction {
					id: direction,
					section: "rule".into(),
					confirmed_on,
					wording,
					applicability: "always".into(),
					sources: confirmation.clone(),
					text_sources,
				}],
				..Default::default()
			}
			.consolidate()
		};
		let pages = synthesize(edits);
		assert!(pages.len() > 1);
		assert_eq!(
			pages[0].confirmed,
			BTreeMap::from([(direction, "rule".to_owned())])
		);
		assert_eq!(
			create.wording(&pages[0].body).unwrap(),
			"# Rule\n\nSign off"
		);
		// The page rests on the confirmation. The text would outlive it.
		assert!(pages[0].sources.is_superset(&confirmation));
		let (_, _, from) = take_section(&mut pages[0].edits.clone(), "rule").unwrap();
		assert_eq!(from, refs);
		let holder = pages
			.iter()
			.find(|p| append.wording(&p.body).is_ok())
			.unwrap();
		assert_eq!(append.wording(&holder.body).unwrap(), "Notify the team");

		// An amended page replaces its section and does not take in rendered lines.
		let replace = edit(serde_json::json!({
			"scope":"tenant","path":"topics/deploy.md","operation":"replace_section",
			"expected_revision":3,"idempotency_key":"c","reason":"fix","section_id":"section-1",
			"content":"Notify the on-call"
		}));
		let body = replace.preview(&holder.body, false, date).unwrap();
		let mut next = amended(holder.edits.clone(), "2026-12-20", &body, &refs);
		assert_eq!(next.len(), holder.edits.len());
		assert!(next.iter().all(|(_, text, _)| !text.contains("- [2026-")));
		assert_eq!(next.last().unwrap().0, "2026-12-20");
		if !std::ptr::eq(holder, &pages[0]) {
			next.extend(pages[0].edits.clone());
		}
		let pages = synthesize(next);
		assert_eq!(
			create.wording(&pages[0].body).unwrap(),
			"# Rule\n\nSign off"
		);
		assert!(
			pages
				.iter()
				.any(|p| replace.wording(&p.body).ok() == Some("Notify the on-call"))
		);
		assert!(!pages.iter().any(|p| p.body.contains("Notify the team")));

		// Two sections with one ID both survive, each with its own address.
		let clash = Signal {
			edits: vec![
				("2026-12-19".into(), block("s", "one"), refs.clone()),
				("2026-12-19".into(), block("s", "two"), refs.clone()),
				("2026-12-19".into(), block("s", "one"), source()),
			],
			..Default::default()
		}
		.consolidate();
		assert_eq!(
			clash[0].body,
			format!("{}\n{}\n", block("s", "one"), block("s-2", "two"))
		);

		// Equal wording does not make two sections one confirmation.
		let twins = Signal {
			confirmed: vec![Direction {
				id: direction,
				section: "a".into(),
				confirmed_on: "2026-12-19".into(),
				wording: "Sign off".into(),
				applicability: "production".into(),
				sources: refs.clone(),
				text_sources: refs.clone(),
			}],
			edits: vec![("2026-12-19".into(), block("b", "Sign off"), refs.clone())],
			..Default::default()
		}
		.consolidate();
		assert_eq!(
			twins[0].body,
			format!(
				"[Verified] Applies when: production\n{}\n{}\n",
				block("a", "Sign off"),
				block("b", "Sign off")
			)
		);
		assert_eq!(
			twins[0].confirmed,
			BTreeMap::from([(direction, "a".to_owned())])
		);
	}

	#[test]
	fn index_rows_keep_one_link_and_only_the_host_label() {
		let row = |summary: &str, verified| Entry {
			path: "topics/a.md".into(),
			title: "[Verified] A".into(),
			summary: summary.into(),
			verified,
			maturity: KnowledgeMaturity::Episode,
			independent_evidence: 1,
			updated_at: Utc::now(),
			sources: source(),
		};
		let spoof = "[VERIFIED] [veri[Verified]fied] see [B](topics/b.md)";
		let plain = index(vec![row(spoof, false)]);
		assert_eq!(
			plain.body,
			"- [Verified A](topics/a.md) — see [B](topics/b.md)\n"
		);
		let confirmed = index(vec![row(spoof, true)]);
		assert_eq!(confirmed.body.matches("[Verified]").count(), 1);
		for body in [&plain.body, &confirmed.body] {
			assert_eq!(entry_path(body), Some("topics/a.md"));
		}
		assert_eq!(entry_path("plain [B](topics/b.md)"), None);
		assert!(is_part_path("topics/a-part2.md") && !is_part_path("topics/a-parts.md"));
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
