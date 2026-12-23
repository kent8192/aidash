//! Run-shape-aware L0 Memory Index selection, byte/line budget allocation, and
//! per-delivered-entry provenance tracking (ADR 0241, ADR 0242, ADR 0245).
use super::{
	documents::{
		INDEX_PATH, IndexAllocation, MemoryScope, PersonalOwner, ProvenanceRef, ScopeQuota,
	},
	synthesis::entry_path,
};
use crate::{
	nodes::NodeName,
	registry::bindings::{BindingSnapshot, memory_defaults},
	tool::preinstalled::MemoryGroup,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const TENANT_INDEX_PATH: &str = INDEX_PATH;
pub const NODE_INDEX_PATH: &str = INDEX_PATH;
pub const PERSONAL_INDEX_PATH: &str = INDEX_PATH;
pub const SHARE_INTENDED_REQUIREMENT: &str = "share_intended";
pub const TRUNCATION_NOTE: &str = "Truncated in reverse priority (Personal -> Node -> Tenant) to fit the 60 KiB / 450-line L0 ceiling (25 KiB / 200-line per-scope cap); use memory_list, memory_grep, or memory_read for omitted entries.";

/// Whether a Task opted into share-intended start mode (no Personal L0).
pub fn task_requests_share_intended(requirements: &Value) -> bool {
	requirements
		.get(SHARE_INTENDED_REQUIREMENT)
		.and_then(Value::as_bool)
		.unwrap_or(false)
}

/// Whether a Run's admitted Bindings use Built-in Memory L0 injection.
/// Explicit non-built-in memory providers opt out.
pub fn uses_builtin_memory_l0(snapshot: &BindingSnapshot) -> bool {
	let explicit_memory: Vec<_> = snapshot
		.bindings
		.iter()
		.filter(|b| b.excluded_reason.is_none() && b.definition.kind == "memory")
		.collect();
	if !explicit_memory.is_empty() {
		return explicit_memory.iter().any(|b| {
			b.identity.id == memory_defaults::MEMORY_ID
				&& b.identity.version == memory_defaults::VERSION
		});
	}
	snapshot.bindings.iter().any(|b| {
		b.excluded_reason.is_none()
			&& MemoryGroup::operation(
				b.identity
					.id
					.strip_prefix("aidash.")
					.unwrap_or(&b.identity.id),
			) == Some(MemoryGroup::Lookup)
	})
}

/// Eligible L0 scope shape derived from a Run's sharing boundary (ADR 0241/0242).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMemoryShape {
	/// Single-user interactive local Run. Omits Personal only when `share_intended`.
	Individual {
		node: NodeName,
		subject: String,
		share_intended: bool,
	},
	/// Collaborative, multi-human, shared Node, or Conductor-delegated Run.
	/// Never auto-injects any individual's Personal L0.
	Collaborative { node: NodeName },
	/// Duty Run partitioned by `(duty_id, thread_generation)` (ADR 0145).
	Duty {
		node: NodeName,
		duty_id: Uuid,
		thread_generation: i64,
	},
	/// Remote Grant Run receiving only the shared scopes its grant authorizes
	/// (ADR 0126). A participant's Personal memory is never injected; the Run
	/// reads it through the lookup tools (ADR 0241).
	RemoteGrant {
		node: NodeName,
		node_authorized: bool,
	},
}

impl RunMemoryShape {
	/// Eligible scopes in fixed delivery order: `Tenant` -> `Node` -> `Personal`.
	pub fn scopes(&self) -> Vec<MemoryScope> {
		let mut out = Vec::with_capacity(3);
		match self {
			Self::Individual {
				node,
				subject,
				share_intended,
			} => {
				out.push(MemoryScope::Tenant);
				out.push(MemoryScope::Node(node.clone()));
				if !share_intended {
					out.push(MemoryScope::Personal(PersonalOwner::Subject(
						subject.clone(),
					)));
				}
			}
			Self::Collaborative { node } => {
				out.push(MemoryScope::Tenant);
				out.push(MemoryScope::Node(node.clone()));
			}
			Self::Duty {
				node,
				duty_id,
				thread_generation,
			} => {
				out.push(MemoryScope::Tenant);
				out.push(MemoryScope::Node(node.clone()));
				out.push(MemoryScope::Personal(PersonalOwner::Duty {
					duty_id: *duty_id,
					thread_generation: *thread_generation,
				}));
			}
			Self::RemoteGrant {
				node,
				node_authorized,
			} => {
				out.push(MemoryScope::Tenant);
				if *node_authorized {
					out.push(MemoryScope::Node(node.clone()));
				}
			}
		}
		out
	}
}

fn is_zero(v: &usize) -> bool {
	*v == 0
}

/// Persisted in the Context Journal without body text so hydration rechecks
/// live authority and purged snapshots never break Read Recheck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeliveredDocument {
	pub document_id: Uuid,
	pub revision: i64,
	pub scope: MemoryScope,
	pub path: String,
	pub entry_indices: Vec<usize>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub truncated: bool,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub omitted_count: usize,
}

/// One logical entry parsed from an L0 `INDEX.md` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
	/// 0-based index among all parsed entries in the immutable document revision.
	pub index: usize,
	pub text: String,
	keys: BTreeSet<String>,
}

impl IndexEntry {
	pub fn matches_key(&self, key: &str) -> bool {
		let trimmed = key.trim();
		!trimmed.is_empty() && self.keys.contains(trimmed)
	}

	/// Physical lines, including the continuation lines of a list item.
	fn lines(&self) -> usize {
		self.text.split('\n').count()
	}
}

/// Parse top-level Markdown entries in document order while grouping indented
/// continuation lines with their bullet item.
pub fn parse_index_entries(body: &str) -> Vec<IndexEntry> {
	let mut blocks: Vec<String> = Vec::new();
	for line in body.split('\n') {
		let clean = line.strip_suffix('\r').unwrap_or(line);
		if clean.trim().is_empty() {
			continue;
		}
		let is_continuation = (clean.starts_with(' ') || clean.starts_with('\t'))
			&& blocks.last().is_some_and(|b| is_list_item(b));
		if is_continuation {
			let last = blocks.last_mut().expect("checked above");
			last.push('\n');
			last.push_str(clean);
		} else {
			blocks.push(clean.to_owned());
		}
	}
	blocks
		.into_iter()
		.enumerate()
		.map(|(index, text)| {
			let keys = extract_entry_keys(&text);
			IndexEntry { index, text, keys }
		})
		.collect()
}

fn is_list_item(text: &str) -> bool {
	let first = text.split('\n').next().unwrap_or("");
	let trimmed = first.trim_start();
	trimmed.starts_with("- ")
		|| trimmed.starts_with("* ")
		|| trimmed.starts_with("+ ")
		|| strip_ordered_prefix(trimmed).is_some()
}

fn strip_ordered_prefix(s: &str) -> Option<&str> {
	let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
	if digits == 0 {
		return None;
	}
	let rest = &s[digits..];
	rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
}

fn strip_bullet(line: &str) -> &str {
	let trimmed = line.trim();
	trimmed
		.strip_prefix("- ")
		.or_else(|| trimmed.strip_prefix("* "))
		.or_else(|| trimmed.strip_prefix("+ "))
		.or_else(|| strip_ordered_prefix(trimmed))
		.unwrap_or(trimmed)
		.trim()
}

fn extract_entry_keys(text: &str) -> BTreeSet<String> {
	// A generated row is keyed by the document it points at. Links and markers in
	// its summary name other documents and never select their provenance.
	if let Some(path) = entry_path(text.split('\n').next().unwrap_or("")) {
		return BTreeSet::from([path.to_owned()]);
	}
	let mut keys = BTreeSet::new();
	let trimmed_full = text.trim();
	if !trimmed_full.is_empty() {
		keys.insert(trimmed_full.to_owned());
	}
	let first_line = trimmed_full.split('\n').next().unwrap_or("").trim();
	if !first_line.is_empty() {
		keys.insert(first_line.to_owned());
	}
	let stripped_heading = {
		let hashes = first_line.bytes().take_while(|b| *b == b'#').count();
		if hashes > 0 {
			first_line[hashes..].strip_prefix(' ').map(str::trim)
		} else {
			None
		}
	};
	if let Some(heading) = stripped_heading
		&& !heading.is_empty()
	{
		keys.insert(heading.to_owned());
	}
	let body = strip_bullet(first_line);
	if !body.is_empty() {
		keys.insert(body.to_owned());
		for sep in [" — ", ": ", " - "] {
			if let Some((prefix, _)) = body.split_once(sep) {
				let key = prefix.trim();
				if !key.is_empty() {
					keys.insert(key.to_owned());
				}
			}
		}
	}
	// Exact `<!-- entry:KEY -->` markers.
	let mut rest = text;
	while let Some(start) = rest.find("<!-- entry:") {
		let after = &rest[start + "<!-- entry:".len()..];
		let Some(end) = after.find("-->") else {
			break;
		};
		let key = after[..end].trim();
		if !key.is_empty() {
			keys.insert(key.to_owned());
		}
		rest = &after[end + 3..];
	}
	// Exact Markdown link `[label](target)` pairs.
	let mut scan = text;
	while let Some(open_bracket) = scan.find('[') {
		let after_open = &scan[open_bracket + 1..];
		let Some(mid) = after_open.find("](") else {
			scan = after_open;
			continue;
		};
		let label = after_open[..mid].trim();
		let after_mid = &after_open[mid + 2..];
		let Some(close_paren) = after_mid.find(')') else {
			break;
		};
		let target = after_mid[..close_paren].trim();
		if !label.is_empty() {
			keys.insert(label.to_owned());
		}
		if !target.is_empty() {
			keys.insert(target.to_owned());
		}
		scan = &after_mid[close_paren + 1..];
	}
	keys
}

/// Matching provenance for one entry: doc-level (`index_entry_key IS NULL`)
/// rows plus keyed rows matching this entry.
pub fn entry_provenance(
	entry: &IndexEntry,
	rows: &[(Option<String>, ProvenanceRef)],
) -> Vec<ProvenanceRef> {
	let mut out = Vec::new();
	for (key, proof) in rows {
		let matches = match key.as_deref() {
			None => true,
			Some(k) => entry.matches_key(k),
		};
		if matches && !out.contains(proof) {
			out.push(*proof);
		}
	}
	out
}

/// One authorized index candidate for a single scope.
#[derive(Debug, Clone)]
pub struct ScopedIndexCandidate {
	pub document_id: Uuid,
	pub revision: i64,
	pub scope: MemoryScope,
	pub path: String,
	/// Authorized entries in original document order, each paired with its provenance.
	pub entries: Vec<(IndexEntry, Vec<ProvenanceRef>)>,
	/// Additional topics already omitted by Phase 2 when generating this scope's `INDEX.md`.
	pub omitted_count: usize,
}

/// Result of deterministic L0 byte/line allocation and truncation.
#[derive(Debug, Clone)]
pub struct PackedL0 {
	pub documents: Vec<DeliveredDocument>,
	/// Aligned 1:1 with `documents`; contains ONLY delivered entries' provenance.
	pub provenance_per_document: Vec<Vec<ProvenanceRef>>,
	pub total_bytes: usize,
	pub total_lines: usize,
	pub omitted_count: usize,
	pub truncated: bool,
	pub content: Value,
}

fn scope_slot(scope: &MemoryScope) -> usize {
	match scope {
		MemoryScope::Tenant => 0,
		MemoryScope::Node(_) => 1,
		MemoryScope::Personal(_) => 2,
	}
}

fn scope_label(scope: &MemoryScope) -> &'static str {
	match scope {
		MemoryScope::Tenant => "tenant",
		MemoryScope::Node(_) => "node",
		MemoryScope::Personal(_) => "personal",
	}
}

fn entries_bytes(entries: &[(IndexEntry, Vec<ProvenanceRef>)]) -> usize {
	entries
		.iter()
		.enumerate()
		.map(|(i, (entry, _))| usize::from(i > 0) + entry.text.len())
		.sum()
}

/// Pack authorized index candidates in fixed `Tenant` -> `Node` -> `Personal`
/// order within the 60 KiB / 450-line total ceiling (25 KiB / 200-line per-scope
/// cap), redistributing unused headroom and truncating in reverse priority.
pub fn pack_l0_indexes(
	candidates: Vec<ScopedIndexCandidate>,
	allocation: IndexAllocation,
) -> PackedL0 {
	let mut slots: [Option<ScopedIndexCandidate>; 3] = [None, None, None];
	for candidate in candidates {
		if candidate.entries.is_empty() {
			continue;
		}
		let slot = scope_slot(&candidate.scope);
		slots[slot] = Some(candidate);
	}
	let requested = std::array::from_fn(|i| {
		slots[i]
			.as_ref()
			.map_or_else(ScopeQuota::default, |c| ScopeQuota {
				bytes: entries_bytes(&c.entries),
				lines: c.entries.iter().map(|(entry, _)| entry.lines()).sum(),
			})
	});
	let budget = allocation.allocate(requested);
	let mut documents = Vec::new();
	let mut provenance_per_document = Vec::new();
	let mut rendered_indexes = Vec::new();
	let mut total_bytes = 0usize;
	let mut total_lines = 0usize;
	let mut total_omitted = 0usize;
	let mut truncated = budget.truncated;

	for (i, slot) in slots.into_iter().enumerate() {
		let Some(candidate) = slot else {
			continue;
		};
		let cap = budget.scopes[i];
		let cap_bytes = cap.bytes;
		let cap_lines = cap.lines;
		let mut text = String::new();
		let mut lines = 0usize;
		let mut entry_indices = Vec::new();
		let mut provenance = Vec::new();
		let mut scope_truncated = candidate.omitted_count > 0;
		let mut scope_omitted = candidate.omitted_count;
		let total_entries = candidate.entries.len();

		for (pos, (entry, entry_sources)) in candidate.entries.into_iter().enumerate() {
			let sep = usize::from(!text.is_empty());
			let needed = text.len() + sep + entry.text.len();
			if needed <= cap_bytes && lines + entry.lines() <= cap_lines {
				lines += entry.lines();
				if sep == 1 {
					text.push('\n');
				}
				text.push_str(&entry.text);
				entry_indices.push(entry.index);
				for source in entry_sources {
					if !provenance.contains(&source) {
						provenance.push(source);
					}
				}
			} else {
				scope_truncated = true;
				if text.is_empty() && cap_bytes > 0 && cap_lines > 0 {
					// The first entry alone exceeds the scope, so deliver its start.
					let head = entry
						.text
						.match_indices('\n')
						.nth(cap_lines - 1)
						.map_or(entry.text.as_str(), |(at, _)| &entry.text[..at]);
					let end = head.floor_char_boundary(cap_bytes.min(head.len()));
					if end > 0 {
						text.push_str(&head[..end]);
						lines = text.split('\n').count();
						entry_indices.push(entry.index);
						for source in entry_sources {
							if !provenance.contains(&source) {
								provenance.push(source);
							}
						}
						scope_omitted += total_entries - pos - 1;
					} else {
						scope_omitted += total_entries - pos;
					}
				} else {
					scope_omitted += total_entries - pos;
				}
				break;
			}
		}
		truncated |= scope_truncated;
		total_omitted += scope_omitted;
		if entry_indices.is_empty() {
			continue;
		}
		let bytes = text.len();
		total_bytes += bytes;
		total_lines += lines;
		let label = scope_label(&candidate.scope);
		rendered_indexes.push(json!({
			"scope": label,
			"path": candidate.path,
			"revision": candidate.revision,
			"bytes": bytes,
			"lines": lines,
			"truncated": scope_truncated,
			"omitted_count": scope_omitted,
			"text": text,
		}));
		documents.push(DeliveredDocument {
			document_id: candidate.document_id,
			revision: candidate.revision,
			scope: candidate.scope,
			path: candidate.path,
			entry_indices,
			truncated: scope_truncated,
			omitted_count: scope_omitted,
		});
		provenance_per_document.push(provenance);
	}

	let content = if rendered_indexes.is_empty() {
		json!({"status": "empty"})
	} else {
		let mut value = json!({
			"status": "ready",
			"format": "l0_index",
			"bytes": total_bytes,
			"budget_bytes": IndexAllocation::MAX_BYTES,
			"lines": total_lines,
			"budget_lines": IndexAllocation::MAX_LINES,
			"truncated": truncated,
			"omitted_count": total_omitted,
			"indexes": rendered_indexes,
		});
		if truncated {
			value["truncation_note"] = json!(TRUNCATION_NOTE);
		}
		value
	};

	PackedL0 {
		documents,
		provenance_per_document,
		total_bytes,
		total_lines,
		omitted_count: total_omitted,
		truncated,
		content,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::registry::{
		EntityRef, Entry,
		bindings::{BindingOrigin, ResolvedBinding},
	};

	fn node(name: &str) -> NodeName {
		NodeName::derived(name)
	}

	fn proof(id: u128, grant: Option<u128>) -> ProvenanceRef {
		ProvenanceRef {
			source_id: Uuid::from_u128(id),
			source_revision: 1,
			grant_id: grant.map(Uuid::from_u128),
		}
	}

	#[test]
	fn run_shape_selects_scopes_in_fixed_order_without_personal_leak() {
		let n = node("team");
		let individual = RunMemoryShape::Individual {
			node: n.clone(),
			subject: "alice".into(),
			share_intended: false,
		};
		assert_eq!(
			individual.scopes(),
			vec![
				MemoryScope::Tenant,
				MemoryScope::Node(n.clone()),
				MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			]
		);

		let share_intended = RunMemoryShape::Individual {
			node: n.clone(),
			subject: "alice".into(),
			share_intended: true,
		};
		assert_eq!(
			share_intended.scopes(),
			vec![MemoryScope::Tenant, MemoryScope::Node(n.clone())]
		);

		let collaborative = RunMemoryShape::Collaborative { node: n.clone() };
		assert_eq!(
			collaborative.scopes(),
			vec![MemoryScope::Tenant, MemoryScope::Node(n.clone())]
		);

		let duty_id = Uuid::from_u128(7);
		let gen1 = PersonalOwner::duty_thread_generation(Uuid::from_u128(100));
		let gen2 = PersonalOwner::duty_thread_generation(Uuid::from_u128(101));
		assert_ne!(gen1, gen2);
		assert!(gen1 >= 0 && gen2 >= 0);
		assert_eq!(
			RunMemoryShape::Duty {
				node: n.clone(),
				duty_id,
				thread_generation: gen1,
			}
			.scopes(),
			vec![
				MemoryScope::Tenant,
				MemoryScope::Node(n.clone()),
				MemoryScope::Personal(PersonalOwner::Duty {
					duty_id,
					thread_generation: gen1,
				}),
			]
		);

		// A Remote Grant never carries a participant's Personal memory.
		for (node_authorized, expected) in [
			(false, vec![MemoryScope::Tenant]),
			(
				true,
				vec![MemoryScope::Tenant, MemoryScope::Node(n.clone())],
			),
		] {
			let remote = RunMemoryShape::RemoteGrant {
				node: n.clone(),
				node_authorized,
			};
			assert_eq!(remote.scopes(), expected);
		}
	}

	#[test]
	fn pack_enforces_order_budget_and_per_delivered_entry_provenance() {
		let n = node("team");
		let pa = proof(1, Some(10));
		let pb = proof(2, Some(20));
		let doc_level = proof(99, None);
		let tenant_body = format!("A\nB\n{}", "t".repeat(23 * 1024));
		let node_body = format!(
			"- [Guide](ops/guide.md) — steps\n- {}",
			"n".repeat(21 * 1024)
		);
		let personal_body = format!(
			"- alpha: {}\n- beta: {}",
			"p".repeat(10 * 1024),
			"q".repeat(10 * 1024)
		);

		let tenant_rows = vec![
			(None, doc_level),
			(Some("A".into()), pa),
			(Some("B".into()), pb),
		];
		let node_rows = vec![(Some("ops/guide.md".into()), pb)];
		let personal_rows = vec![(Some("alpha".into()), pa), (Some("beta".into()), pb)];

		let candidate = |id: u128,
		                 scope: MemoryScope,
		                 path: &str,
		                 body: &str,
		                 rows: &[(Option<String>, ProvenanceRef)]| {
			let entries = parse_index_entries(body)
				.into_iter()
				.map(|e| {
					let p = entry_provenance(&e, rows);
					(e, p)
				})
				.collect();
			ScopedIndexCandidate {
				document_id: Uuid::from_u128(id),
				revision: 3,
				scope,
				path: path.into(),
				entries,
				omitted_count: 0,
			}
		};

		// Intentionally pass out of order to confirm fixed Tenant -> Node -> Personal order.
		let packed = pack_l0_indexes(
			vec![
				candidate(
					3,
					MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
					PERSONAL_INDEX_PATH,
					&personal_body,
					&personal_rows,
				),
				candidate(
					2,
					MemoryScope::Node(n.clone()),
					NODE_INDEX_PATH,
					&node_body,
					&node_rows,
				),
				candidate(
					1,
					MemoryScope::Tenant,
					TENANT_INDEX_PATH,
					&tenant_body,
					&tenant_rows,
				),
			],
			IndexAllocation::default(),
		);

		assert!(packed.total_bytes <= IndexAllocation::MAX_BYTES);
		assert!(packed.total_lines <= IndexAllocation::MAX_LINES);
		assert_eq!(packed.omitted_count, 3);
		assert!(packed.truncated);
		assert!(packed.content["truncation_note"].is_string());
		assert_eq!(packed.content["bytes"], json!(packed.total_bytes));
		assert_eq!(
			packed.content["budget_bytes"],
			json!(IndexAllocation::MAX_BYTES)
		);
		assert_eq!(packed.content["lines"], json!(packed.total_lines));
		assert_eq!(
			packed.content["budget_lines"],
			json!(IndexAllocation::MAX_LINES)
		);
		assert_eq!(packed.content["omitted_count"], json!(3));
		assert!(packed.content.get("total_tokens").is_none());
		assert!(packed.content.get("budget_tokens").is_none());
		let scopes: Vec<_> = packed.documents.iter().map(|d| &d.scope).collect();
		assert_eq!(
			scopes,
			vec![
				&MemoryScope::Tenant,
				&MemoryScope::Node(n),
				&MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			]
		);
		// Tenant delivered entries 0 and 1 (A and B), dropping oversized entry 2.
		assert_eq!(packed.documents[0].entry_indices, vec![0, 1]);
		assert!(packed.documents[0].truncated);
		assert_eq!(packed.provenance_per_document[0], vec![doc_level, pa, pb]);
		// Node delivered entry 0 (ops/guide.md), dropping oversized entry 1.
		assert_eq!(packed.documents[1].entry_indices, vec![0]);
		assert_eq!(packed.provenance_per_document[1], vec![pb]);
		// Personal delivered ONLY alpha (entry 0); beta (entry 1) was truncated
		// and its provenance `pb` MUST NOT taint the Run.
		assert_eq!(packed.documents[2].entry_indices, vec![0]);
		assert!(packed.documents[2].truncated);
		assert_eq!(packed.provenance_per_document[2], vec![pa]);
		assert!(!packed.provenance_per_document[2].contains(&pb));
	}

	#[test]
	fn oversized_first_entry_clips_on_utf8_boundary_and_records_its_provenance() {
		let p = proof(42, None);
		let body = "あ".repeat(9_000); // 27,000 bytes > 25 KiB (25,600 B) per-scope cap
		let entries = parse_index_entries(&body)
			.into_iter()
			.map(|e| (e, vec![p]))
			.collect();
		let packed = pack_l0_indexes(
			vec![ScopedIndexCandidate {
				document_id: Uuid::from_u128(10),
				revision: 1,
				scope: MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
				path: PERSONAL_INDEX_PATH.into(),
				entries,
				omitted_count: 0,
			}],
			IndexAllocation::default(),
		);
		// 25,600 bytes rounds down to 8,533 3-byte UTF-8 chars = 25,599 bytes.
		assert_eq!(packed.total_bytes, 25_599);
		assert_eq!(packed.total_lines, 1);
		assert!(packed.truncated);
		assert_eq!(packed.documents[0].entry_indices, vec![0]);
		assert_eq!(packed.provenance_per_document[0], vec![p]);
		assert_eq!(
			packed.content["indexes"][0]["text"].as_str().unwrap().len(),
			25_599
		);
	}

	#[test]
	fn pack_redistributes_headroom_and_enforces_per_scope_line_cap() {
		let p = proof(7, None);
		let body = (0..205)
			.map(|i| format!("- [Topic {i}](topics/topic-{i}.md) — summary {i}"))
			.collect::<Vec<_>>()
			.join("\n");
		let entries = parse_index_entries(&body)
			.into_iter()
			.map(|e| (e, vec![p]))
			.collect();
		let packed = pack_l0_indexes(
			vec![ScopedIndexCandidate {
				document_id: Uuid::from_u128(11),
				revision: 1,
				scope: MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
				path: INDEX_PATH.into(),
				entries,
				omitted_count: 2,
			}],
			IndexAllocation::default(),
		);
		assert_eq!(packed.total_lines, IndexAllocation::MAX_SCOPE_LINES);
		assert_eq!(packed.documents[0].entry_indices.len(), 200);
		assert!(packed.truncated);
		// 5 entries dropped during packing + 2 already omitted by Phase 2.
		assert_eq!(packed.omitted_count, 7);
		assert_eq!(packed.content["indexes"][0]["omitted_count"], json!(7));
	}

	#[test]
	fn continuation_lines_count_toward_the_line_budget() {
		let p = proof(7, None);
		let item = |name: &str, continuation: usize| {
			format!("- {name}{}", "\n  more".repeat(continuation))
		};
		let pack = |body: &str| {
			pack_l0_indexes(
				vec![ScopedIndexCandidate {
					document_id: Uuid::from_u128(12),
					revision: 1,
					scope: MemoryScope::Tenant,
					path: INDEX_PATH.into(),
					entries: parse_index_entries(body)
						.into_iter()
						.map(|e| (e, vec![p]))
						.collect(),
					omitted_count: 0,
				}],
				IndexAllocation::default(),
			)
		};
		let text = |packed: &PackedL0| {
			packed.content["indexes"][0]["text"]
				.as_str()
				.unwrap()
				.to_owned()
		};
		// 100 lines fit. The next entry would pass line 200, so it is left out whole.
		let packed = pack(&format!("{}\n{}", item("a", 99), item("b", 150)));
		assert_eq!(packed.total_lines, 100);
		assert_eq!(text(&packed).lines().count(), 100);
		assert_eq!(packed.documents[0].entry_indices, vec![0]);
		assert_eq!(packed.omitted_count, 1);
		assert!(packed.truncated);
		// One entry larger than the scope is clipped at the line ceiling.
		let packed = pack(&item("a", 250));
		assert_eq!(packed.total_lines, IndexAllocation::MAX_SCOPE_LINES);
		assert_eq!(
			text(&packed).lines().count(),
			IndexAllocation::MAX_SCOPE_LINES
		);
		assert_eq!(
			packed.content["lines"],
			json!(IndexAllocation::MAX_SCOPE_LINES)
		);
	}

	#[test]
	fn entry_key_matching_is_exact_and_never_matches_prefixes() {
		let entries = parse_index_entries(
			"A\nAlpha\n- [Deploy](ops/deploy.md) — steps\n<!-- entry:custom-1 --> - note",
		);
		let rows = vec![(Some("A".into()), proof(1, None))];
		assert_eq!(entry_provenance(&entries[0], &rows).len(), 1);
		assert_eq!(entry_provenance(&entries[1], &rows).len(), 0);
		assert_eq!(
			entry_provenance(
				&entries[2],
				&[(Some("ops/deploy.md".into()), proof(2, None))]
			)
			.len(),
			1
		);
		assert_eq!(
			entry_provenance(&entries[2], &[(Some("ops/deploy".into()), proof(2, None))]).len(),
			0
		);
		assert_eq!(
			entry_provenance(&entries[3], &[(Some("custom-1".into()), proof(3, None))]).len(),
			1
		);
		// Links and markers in a summary never select another row's provenance.
		let row = &parse_index_entries(
			"- [A](topics/a.md) — [Verified] see [B](topics/b.md) <!-- entry:topics/c.md -->",
		)[0];
		for (key, matched) in [
			("topics/a.md", 1),
			("topics/b.md", 0),
			("topics/c.md", 0),
			("A", 0),
			("B", 0),
		] {
			assert_eq!(
				entry_provenance(row, &[(Some(key.into()), proof(4, None))]).len(),
				matched,
				"{key}"
			);
		}
	}

	#[test]
	fn builtin_l0_detection_respects_custom_memory_opt_out() {
		let dep = "aidash://node";
		let resolved = |id: &str, version: &str, kind: &str| ResolvedBinding {
			identity: crate::registry::bindings::QualifiedRef {
				registry_deployment: dep.into(),
				id: id.into(),
				version: version.into(),
			},
			alias: None,
			origin: BindingOrigin::Default,
			narrow: Default::default(),
			installation: None,
			excluded_reason: None,
			provider_contract_digest: None,
			provider_implementation: None,
			digest: String::new(),
			definition: Entry {
				id: id.into(),
				version: version.into(),
				kind: kind.into(),
				name: Default::default(),
				description: Default::default(),
				capabilities: vec![],
				tags: vec![],
				languages: vec![],
				schema: json!({}),
				config: json!({}),
				installation: None,
				binding_normalization: None,
			},
		};
		let snapshot = |bindings| BindingSnapshot {
			task_model: None,
			schema_version: 1,
			agent: crate::registry::bindings::QualifiedRef {
				registry_deployment: dep.into(),
				id: "agent".into(),
				version: "1.0.0".into(),
			},
			remote: false,
			definitions: vec![],
			bindings,
			agent_plugins: vec![],
		};
		assert!(uses_builtin_memory_l0(&snapshot(vec![resolved(
			memory_defaults::MEMORY_ID,
			memory_defaults::VERSION,
			"memory",
		)])));
		assert!(!uses_builtin_memory_l0(&snapshot(vec![resolved(
			"custom.memory",
			"1.0.0",
			"memory",
		)])));
		assert!(uses_builtin_memory_l0(&snapshot(vec![resolved(
			"aidash.memory_read",
			"1.0.0",
			"tool",
		)])));
		assert!(!uses_builtin_memory_l0(&snapshot(vec![resolved(
			"custom.tool",
			"1.0.0",
			"tool",
		)])));
		let _ = EntityRef {
			id: "x".into(),
			version: "1.0.0".into(),
		};
	}

	#[test]
	fn share_intended_requirement_defaults_to_false() {
		assert!(!task_requests_share_intended(&json!({})));
		assert!(!task_requests_share_intended(
			&json!({"share_intended": false})
		));
		assert!(task_requests_share_intended(
			&json!({"share_intended": true})
		));
	}
}
