//! Model input and deterministic, section-local document changes (ADR 0241).
use super::{
	documents::{DocumentPath, MemoryScope},
	synthesis::{MAX_SECTION_BYTES, PAGE_BYTES},
};
use crate::{Error, Result, nodes::NodeName};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
	Personal,
	Node,
	Tenant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
	Create,
	AppendAmendment,
	ReplaceSection,
	MarkSuperseded,
	ProposeVerification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proposal {
	Promote,
	Modify,
	Clear,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Amend {
	pub scope: Target,
	pub node: Option<NodeName>,
	pub path: DocumentPath,
	pub operation: Operation,
	pub expected_revision: i64,
	pub idempotency_key: String,
	pub reason: String,
	pub section_id: Option<String>,
	pub content: Option<String>,
	#[serde(default)]
	pub summary: Option<String>,
	pub proposal: Option<Proposal>,
	pub applicability: Option<String>,
}

const START: &str = "<!-- memory-section:";
const END: &str = "<!-- /memory-section -->";
/// Heading written above an appended section.
const AMENDMENT: &str = "### Amendment ";
/// Label that only the host writes in a body.
const VERIFIED: &str = "[Verified]";
/// Host line above a confirmed section. The wording itself exists only once, in
/// the section, so the two cannot disagree after an edit.
const CONDITION: &str = "[Verified] Applies when: ";

/// One part of a document body: a stable section, or a line outside every section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece<'a> {
	Section { id: &'a str, content: &'a str },
	Line(&'a str),
}

/// Split a body into its stable sections and the lines around them. A marker
/// without its pair is dropped, because it can no longer address any text.
pub fn pieces(body: &str) -> Vec<Piece<'_>> {
	let mut out = vec![];
	let mut rest = body;
	while !rest.is_empty() {
		let section = rest.strip_prefix(START).and_then(|tail| {
			let (id, tail) = tail.split_once(" -->\n")?;
			let (content, tail) = tail.split_once(&format!("\n{END}"))?;
			(!id.contains('\n') && !content.contains(START)).then_some((id, content, tail))
		});
		if let Some((id, content, tail)) = section {
			out.push(Piece::Section { id, content });
			rest = tail;
			continue;
		}
		let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
		if !line.starts_with(START) && line.trim() != END {
			out.push(Piece::Line(line));
		}
		rest = tail;
	}
	out
}

/// The stored form of a stable section, exactly as [`Amend::preview`] writes it.
pub fn block(id: &str, content: &str) -> String {
	format!("{START}{id} -->\n{content}\n{END}")
}

/// Whether a line is the dated heading that an appended amendment adds.
pub fn is_amendment_heading(line: &str) -> bool {
	line.starts_with(AMENDMENT)
}

/// The host lines that mark the section after them as confirmed.
pub fn conditions(applicability: &str) -> String {
	applicability
		.lines()
		.filter(|line| !line.trim().is_empty())
		.map(|line| format!("{CONDITION}{line}\n"))
		.collect()
}

/// Whether a line was written by [`conditions`].
pub fn is_condition(line: &str) -> bool {
	line.starts_with(CONDITION)
}

/// Rewrite the host lines of a body from the directions in force. `confirmed`
/// maps a section ID to its applicability. Everything else stays as it is.
pub fn mark_confirmed(body: &str, confirmed: &BTreeMap<String, String>) -> String {
	let mut text = String::with_capacity(body.len());
	for piece in pieces(body) {
		match piece {
			Piece::Section { id, content } => {
				if let Some(applicability) = confirmed.get(id) {
					if !text.is_empty() && !text.ends_with('\n') {
						text.push('\n');
					}
					text.push_str(&conditions(applicability));
				}
				text.push_str(&block(id, content));
			}
			Piece::Line(line) if line.starts_with(VERIFIED) => {}
			Piece::Line(line) => {
				text.push_str(line);
				text.push('\n');
			}
		}
	}
	if !body.ends_with('\n') && text.ends_with('\n') {
		text.pop();
	}
	text
}

/// The statements in a body or a stored edit, without section markers, host
/// lines, amendment headings and blank lines.
pub fn statements(text: &str) -> impl Iterator<Item = &str> {
	pieces(text)
		.into_iter()
		.flat_map(|piece| match piece {
			Piece::Section { content, .. } => content.lines(),
			Piece::Line(line) => line.lines(),
		})
		.map(str::trim)
		.filter(|line| !line.is_empty() && !is_amendment_heading(line) && !is_condition(line))
}

impl Amend {
	pub fn validate(&self) -> Result<()> {
		use Operation::*;
		if self.path.as_str() == super::documents::INDEX_PATH {
			return Err(Error::Invalid(
				"INDEX.md is managed automatically; edit a topic path such as topics/<slug>.md instead"
					.into(),
			));
		}
		// Dreaming writes the overflow of `<topic>.md` to these names.
		if self.operation == Create && super::synthesis::is_part_path(self.path.as_str()) {
			return Err(Error::Invalid(
				"names ending in -part<number>.md are reserved for the later parts of a split topic; choose another name"
					.into(),
			));
		}
		if self.node.is_some() && self.scope != Target::Node
			|| self.expected_revision < 0
			|| (self.operation == Create) != (self.expected_revision == 0)
		{
			return Err(Error::Invalid(
				"use node only for Node scope and revision zero only for create".into(),
			));
		}
		for text in [
			Some(&self.reason),
			Some(&self.idempotency_key),
			self.content.as_ref(),
			self.summary.as_ref(),
			self.applicability.as_ref(),
		]
		.into_iter()
		.flatten()
		{
			if text.trim().is_empty()
				|| text.contains('\0')
				|| text.contains(START)
				|| text.contains(END)
			{
				return Err(Error::Invalid(
					"blank text or reserved memory section marker".into(),
				));
			}
			if super::synthesis::has_verified_label(text) {
				return Err(Error::Invalid(
					"[Verified] is reserved for wording a person confirmed; use propose_verification"
						.into(),
				));
			}
		}
		if let Some(id) = &self.section_id {
			if id.is_empty()
				|| !id
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
			{
				return Err(Error::Invalid(
					"use a stable alphanumeric section_id with underscores or hyphens".into(),
				));
			}
		} else if !matches!(self.operation, Create | AppendAmendment) {
			return Err(Error::Invalid("section_id is required".into()));
		}
		// A section never spans two parts of a topic, so it must fit in one.
		if self
			.content
			.as_ref()
			.is_some_and(|content| block(&self.section(), content).len() > MAX_SECTION_BYTES)
		{
			return Err(Error::Invalid(format!(
				"a memory section holds at most {MAX_SECTION_BYTES} bytes; split the content into several sections"
			)));
		}
		let valid = match self.operation {
			ProposeVerification => match self.proposal.unwrap_or(Proposal::Promote) {
				Proposal::Clear => self.content.is_none() && self.applicability.is_none(),
				Proposal::Promote | Proposal::Modify => self.applicability.is_some(),
			},
			_ => {
				self.proposal.is_none()
					&& self.applicability.is_none()
					&& (self.content.is_some() == (self.operation != MarkSuperseded))
			}
		};
		if !valid {
			return Err(Error::Invalid(
				"invalid content, proposal or applicability for memory operation".into(),
			));
		}
		Ok(())
	}

	/// The host assigns an ID when adding a block without an explicit ID.
	pub fn section(&self) -> String {
		self.section_id
			.clone()
			.unwrap_or_else(|| format!("section-{}", self.expected_revision))
	}

	fn range(&self, body: &str) -> Result<std::ops::Range<usize>> {
		let marker = format!("{START}{} -->\n", self.section());
		let mut positions = body.match_indices(&marker);
		let invalid = || Error::Invalid("missing or ambiguous memory section_id".into());
		let start = positions.next().ok_or_else(invalid)?.0 + marker.len();
		let end = start
			+ body[start..]
				.find(&format!("\n{END}"))
				.ok_or_else(invalid)?;
		if positions.next().is_some()
			|| body[start..end].contains(START)
			|| body[..start - marker.len()].rfind(START) > body[..start - marker.len()].rfind(END)
		{
			return Err(invalid());
		}
		Ok(start..end)
	}
	pub fn wording<'a>(&self, body: &'a str) -> Result<&'a str> {
		Ok(&body[self.range(body)?])
	}

	/// Preview only. A proposal's body must never be persisted before confirmation.
	pub fn preview(&self, body: &str, protected: bool, date: NaiveDate) -> Result<String> {
		self.validate()?;
		use Operation::*;
		let section = self.section();
		let marker = format!("{START}{section} -->");
		let content = self.content.as_deref().unwrap_or_default();
		match self.operation {
			Create | AppendAmendment => {
				if protected
					|| body.contains(&marker)
					|| (self.operation == Create && !body.is_empty())
				{
					return Err(Error::Invalid("memory section already exists".into()));
				}
				let mut text = body.to_owned();
				if self.operation == AppendAmendment {
					text.push_str(&format!("\n\n{AMENDMENT}{date} — {}\n\n", self.reason));
				}
				text.push_str(&block(&section, content));
				Ok(text)
			}
			ReplaceSection | MarkSuperseded | ProposeVerification => {
				let range = self.range(body)?;
				if self.operation == ProposeVerification {
					if protected
						== (self.proposal.unwrap_or(Proposal::Promote) == Proposal::Promote)
					{
						return Err(Error::Invalid(
							"verification proposal does not match section state".into(),
						));
					}
					// Both have to stay in one part, or the label loses its section.
					let wording = self.content.as_deref().unwrap_or(&body[range.clone()]);
					let conditions = conditions(self.applicability.as_deref().unwrap_or_default());
					if conditions.len() + block(&section, wording).len() + 1 > PAGE_BYTES {
						return Err(Error::Invalid(
							"the wording and its applicability must fit in one part of the topic; shorten the applicability or split the section"
								.into(),
						));
					}
				} else if protected {
					return Err(Error::Invalid(
						"Verified section requires human confirmation".into(),
					));
				}
				let mut text = body.to_owned();
				if self.operation == MarkSuperseded {
					text.insert_str(
						range.end,
						&format!("\n\n**Superseded {date}** — {}", self.reason),
					);
				} else if self.content.is_some() {
					text.replace_range(range, content);
				}
				Ok(text)
			}
		}
	}
}

/// Readers can publish their own untainted inputs. Membership or administrator
/// privileges never enlarge a third party's publication boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Publication {
	Own,
	Tenant,
	Node(NodeName),
	Restricted,
}
impl Publication {
	pub fn permits(&self, target: &MemoryScope) -> bool {
		matches!(target, MemoryScope::Personal(_))
			|| matches!(self, Self::Own | Self::Tenant)
			|| matches!((self,target),(Self::Node(a),MemoryScope::Node(b)) if a==b)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;
	#[test]
	fn memory_amend_only_changes_the_named_section() {
		let mut input = json!({"scope":"personal","path":"a.md","operation":"create","expected_revision":0,"reason":"rule","idempotency_key":"a","content":"# Rules\nA"});
		for flag in [json!(true), json!(false), json!(null)] {
			input["verified"] = flag;
			assert!(serde_json::from_value::<Amend>(input.clone()).is_err());
		}
		input.as_object_mut().unwrap().remove("verified");
		let mut edit: Amend = serde_json::from_value(input).unwrap();
		let date = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
		let first = edit.preview("", false, date).unwrap();
		assert!(edit.preview(&first, false, date).is_err());
		edit.operation = Operation::AppendAmendment;
		edit.expected_revision = 1;
		edit.content = Some("# Rules\nB".into());
		let next = edit.preview(&first, false, date).unwrap();
		assert!(next.starts_with(&first) && next.contains("2026-12-19 — rule"));
		edit.operation = Operation::ReplaceSection;
		edit.section_id = Some("Rules".into());
		assert!(edit.preview(&next, false, date).is_err());
		edit.section_id = Some("section-1".into());
		edit.content = Some("C".into());
		assert!(edit.preview(&next, true, date).is_err());
		assert!(edit.preview(&next.repeat(2), false, date).is_err());
		let changed = edit.preview(&next, false, date).unwrap();
		assert!(changed.starts_with(&first));
		assert_eq!(edit.wording(&changed).unwrap(), "C");
		edit.operation = Operation::MarkSuperseded;
		edit.content = None;
		assert!(edit.preview(&changed, true, date).is_err());
		assert!(
			edit.preview(&changed, false, date)
				.unwrap()
				.contains("C\n\n**Superseded")
		);
	}

	#[test]
	fn memory_amend_rejects_index_path_and_validates_summary() {
		let index_edit: Amend = serde_json::from_value(json!({
			"scope": "tenant",
			"path": "INDEX.md",
			"operation": "create",
			"expected_revision": 0,
			"reason": "manual index edit",
			"idempotency_key": "idx",
			"content": "- [Deploy](topics/deploy.md)"
		}))
		.unwrap();
		let err = index_edit.validate().unwrap_err();
		assert!(
			err.to_string()
				.contains("INDEX.md is managed automatically")
		);

		let with_summary: Amend = serde_json::from_value(json!({
			"scope": "tenant",
			"path": "topics/deploy.md",
			"operation": "create",
			"expected_revision": 0,
			"reason": "record deploy rule",
			"idempotency_key": "sum-ok",
			"content": "Run smoke tests before promoting.",
			"summary": "Release smoke-test checklist"
		}))
		.unwrap();
		assert!(with_summary.validate().is_ok());
		assert_eq!(
			with_summary.summary.as_deref(),
			Some("Release smoke-test checklist")
		);

		let blank_summary: Amend = serde_json::from_value(json!({
			"scope": "tenant",
			"path": "topics/deploy.md",
			"operation": "create",
			"expected_revision": 0,
			"reason": "record deploy rule",
			"idempotency_key": "sum-blank",
			"content": "Run smoke tests before promoting.",
			"summary": "   "
		}))
		.unwrap();
		assert!(blank_summary.validate().is_err());

		// A model never writes the label that the host puts on confirmed wording.
		for field in ["content", "summary"] {
			let mut input = json!(with_summary);
			input[field] = json!("Ship now. [vErIfIeD] approved");
			let spoof: Amend = serde_json::from_value(input).unwrap();
			assert!(spoof.validate().is_err(), "{field}");
		}
		// Later parts of a split topic own these names.
		let mut input = json!(with_summary);
		input["path"] = json!("topics/deploy-part2.md");
		let part: Amend = serde_json::from_value(input).unwrap();
		assert!(part.validate().is_err());
		// A section has to fit in one part.
		let mut input = json!(with_summary);
		input["content"] = json!("x".repeat(MAX_SECTION_BYTES));
		let large: Amend = serde_json::from_value(input).unwrap();
		assert!(large.validate().is_err());
	}

	#[test]
	fn a_body_splits_into_sections_and_lines_without_losing_text() {
		let body = format!(
			"intro\n\n{}\n### Amendment 2026-12-19 — why\n\n{}\n<!-- memory-section:cut -->\ntail",
			block("a", "# Rules\nA"),
			block("b", "B")
		);
		assert_eq!(
			pieces(&body),
			vec![
				Piece::Line("intro"),
				Piece::Line(""),
				Piece::Section {
					id: "a",
					content: "# Rules\nA"
				},
				Piece::Line(""),
				Piece::Line("### Amendment 2026-12-19 — why"),
				Piece::Line(""),
				Piece::Section {
					id: "b",
					content: "B"
				},
				Piece::Line(""),
				Piece::Line("tail"),
			]
		);
		assert_eq!(
			statements(&body).collect::<Vec<_>>(),
			["intro", "# Rules", "A", "B", "tail"]
		);
	}

	#[test]
	fn host_lines_follow_the_directions_in_force_and_nothing_else_changes() {
		let body = format!(
			"intro\n\n{}\n### Amendment 2026-12-19 — why\n\n{}",
			block("a", "Sign off"),
			block("b", "Sign off")
		);
		let of = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
			entries
				.iter()
				.map(|(id, when)| ((*id).to_owned(), (*when).to_owned()))
				.collect()
		};
		assert_eq!(mark_confirmed(&body, &of(&[])), body);
		// Only the confirmed one of two sections with the same wording is marked.
		let marked = mark_confirmed(&body, &of(&[("b", "production\n\non  Fridays")]));
		assert_eq!(
			marked,
			body.replace(
				&block("b", "Sign off"),
				&format!(
					"[Verified] Applies when: production\n[Verified] Applies when: on  Fridays\n{}",
					block("b", "Sign off")
				)
			)
		);
		assert_eq!(
			statements(&marked).collect::<Vec<_>>(),
			statements(&body).collect::<Vec<_>>()
		);
		let changed = mark_confirmed(&marked, &of(&[("b", "always")]));
		assert_eq!(changed.matches("[Verified]").count(), 1);
		assert!(changed.contains("[Verified] Applies when: always\n"));
		assert_eq!(mark_confirmed(&changed, &of(&[])), body);

		// A direction that could not stay in one part is refused.
		let mut edit: Amend = serde_json::from_value(json!({
			"scope":"personal","path":"a.md","operation":"propose_verification",
			"expected_revision":1,"reason":"policy","idempotency_key":"v",
			"section_id":"b","applicability":"production"
		}))
		.unwrap();
		let date = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
		edit.preview(&body, false, date).unwrap();
		edit.applicability = Some("x".repeat(PAGE_BYTES));
		assert!(edit.preview(&body, false, date).is_err());
	}
}

#[cfg(test)]
mod publication_tests {
	use super::*;
	use crate::memory::documents::PersonalOwner;

	#[test]
	fn memory_amend_respects_the_narrowest_input_even_for_administrators() {
		let node = NodeName::derived("acme");
		let personal = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		let local = MemoryScope::Node(node.clone());
		let other = MemoryScope::Node(NodeName::derived("other"));
		for scope in [&personal, &local, &other, &MemoryScope::Tenant] {
			assert!(Publication::Own.permits(scope));
			assert!(Publication::Tenant.permits(scope));
			assert_eq!(Publication::Restricted.permits(scope), scope == &personal);
			assert_eq!(
				Publication::Node(node.clone()).permits(scope),
				scope == &personal || scope == &local
			);
		}
	}
}
