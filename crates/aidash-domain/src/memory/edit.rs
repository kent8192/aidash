//! Model input and deterministic, section-local document changes (ADR 0217).
use super::documents::{DocumentPath, MemoryScope};
use crate::{Error, Result, nodes::NodeName};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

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

impl Amend {
	pub fn validate(&self) -> Result<()> {
		use Operation::*;
		if self.path.as_str() == super::documents::INDEX_PATH {
			return Err(Error::Invalid(
				"INDEX.md is managed automatically; edit a topic path such as topics/<slug>.md instead"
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
					text.push_str(&format!("\n\n### Amendment {date} — {}\n\n", self.reason));
				}
				text.push_str(&format!("{marker}\n{content}\n{END}"));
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
