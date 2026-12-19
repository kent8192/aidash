//! The model chooses a scope name. Only the host supplies a Personal owner.
use super::{
	documents::DocumentPath,
	ere::{Ere, Limits},
};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const SCAN: Limits = Limits {
	max_pattern_bytes: 1024,
	max_nfa_size_bytes: 256 * 1024,
	max_scan_duration: Duration::from_millis(500),
	max_documents: 256,
	max_total_scanned_bytes: 4 * 1024 * 1024,
};
pub const PAGE: usize = 20;
const READ_TOKENS: usize = 2000;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
	Tenant,
	Node,
	Personal,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct List {
	pub scope: Scope,
	pub node: Option<String>,
	pub path_prefix: Option<String>,
	pub cursor: Option<String>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grep {
	pub scope: Scope,
	pub node: Option<String>,
	pub path_prefix: Option<String>,
	pub cursor: Option<String>,
	pub query: String,
	#[serde(default)]
	pub regex: bool,
	#[serde(default)]
	pub case_sensitive: bool,
	pub category: Option<String>,
	pub after: Option<DateTime<Utc>>,
	pub before: Option<DateTime<Utc>>,
	pub limit: Option<usize>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
	pub scope: Scope,
	pub node: Option<String>,
	pub path: DocumentPath,
	pub from_line: Option<usize>,
	pub through_line: Option<usize>,
	pub char_offset: Option<usize>,
	pub revision: Option<i64>,
}
#[derive(Debug, Serialize)]
pub enum Lookup {
	List(List),
	Grep(Grep),
	Read(Read),
}

impl Lookup {
	pub fn target(&self) -> (Scope, Option<&str>) {
		match self {
			Self::List(p) => (p.scope, p.node.as_deref()),
			Self::Grep(p) => (p.scope, p.node.as_deref()),
			Self::Read(p) => (p.scope, p.node.as_deref()),
		}
	}
	pub fn parse(operation: &str, input: serde_json::Value) -> Result<(Self, Option<Ere>)> {
		let invalid = || Error::Invalid("invalid memory lookup arguments".into());
		let mut ere = None;
		let request = match operation {
			"memory_list" => Self::List(serde_json::from_value(input).map_err(|_| invalid())?),
			"memory_grep" => {
				let p: Grep = serde_json::from_value(input).map_err(|_| invalid())?;
				if p.query.is_empty()
					|| p.query.contains('\0')
					|| p.limit.is_some_and(|v| !(1..=PAGE).contains(&v))
					|| p.category.as_deref().is_some_and(|c| {
						!matches!(c, "fact" | "preference" | "procedure" | "failure")
					}) || matches!((p.after,p.before),(Some(a),Some(b)) if a>=b)
				{
					return Err(invalid());
				}
				if p.regex {
					ere = Some(
						Ere::compile(&p.query, p.case_sensitive, SCAN)
							.map_err(|e| Error::Invalid(e.to_string()))?,
					);
				} else if p.query.len() > SCAN.max_pattern_bytes || p.query.contains('\n') {
					return Err(invalid());
				}
				Self::Grep(p)
			}
			"memory_read" => {
				let p: Read = serde_json::from_value(input).map_err(|_| invalid())?;
				let first = p.from_line.unwrap_or(1);
				if first == 0
					|| p.through_line.is_some_and(|last| last < first)
					|| p.revision.is_some_and(|v| v < 1)
				{
					return Err(invalid());
				}
				Self::Read(p)
			}
			_ => return Err(invalid()),
		};
		if request.target().0 != Scope::Node && request.target().1.is_some() {
			return Err(invalid());
		}
		Ok((request, ere))
	}
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Entry {
	pub path: String,
	pub title: String,
	pub revision: i64,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Hit {
	pub path: String,
	pub revision: i64,
	pub from_line: usize,
	pub through_line: usize,
	pub snippet: String,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
	pub entries: Vec<T>,
	pub cursor: Option<String>,
	pub truncated: bool,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Range {
	pub path: String,
	pub revision: i64,
	pub text: String,
	pub from_line: usize,
	pub through_line: usize,
	pub next_line: Option<usize>,
	pub char_offset: Option<usize>,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Data {
	List(Page<Entry>),
	Grep(Page<Hit>),
	Read(Range),
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Output {
	pub data: Data,
}

impl Read {
	/// One-based inclusive LF lines. Offsets count Unicode scalars in the
	/// starting line, including when the last chunk ended just before its LF.
	pub fn range(&self, body: &str, revision: i64) -> Option<Range> {
		let first = self.from_line.unwrap_or(1);
		let last = self.through_line.unwrap_or(usize::MAX);
		let mut lines = body.split('\n').skip(first.checked_sub(1)?).peekable();
		let mut line = lines.next()?;
		let offset = self.char_offset.unwrap_or_default();
		if offset > line.len() {
			return None;
		}
		line = line.get(
			line.char_indices()
				.map(|(i, _)| i)
				.chain([line.len()])
				.nth(offset)?..,
		)?;
		let mut result = Range {
			path: self.path.as_str().into(),
			revision,
			text: String::new(),
			from_line: first,
			through_line: first,
			next_line: None,
			char_offset: None,
		};
		let mut left = crate::context::bytes_within_tokens(READ_TOKENS);
		loop {
			if line.len() > left {
				let i = line.floor_char_boundary(left);
				result.text.push_str(&line[..i]);
				result.next_line = Some(result.through_line);
				result.char_offset = Some(
					line[..i].chars().count()
						+ if first == result.through_line {
							offset
						} else {
							0
						},
				);
				break;
			}
			result.text.push_str(line);
			left -= line.len();
			if result.through_line >= last || lines.peek().is_none() {
				break;
			}
			if left <= 1
				|| lines
					.peek()?
					.chars()
					.next()
					.is_some_and(|c| c.len_utf8() >= left)
			{
				result.next_line = Some(result.through_line + 1);
				break;
			}
			result.text.push('\n');
			left -= 1;
			result.through_line += 1;
			line = lines.next()?;
		}
		Some(result)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;
	#[test]
	fn memory_lookup_ranges_resume_on_unicode_scalars_and_stop_at_inclusive_end() {
		let mut read: Read = serde_json::from_value(
			json!({"scope":"tenant","path":"x","from_line":2,"through_line":3}),
		)
		.unwrap();
		let body = format!("skip\n{}終\nend\nskip", "日".repeat(1332));
		let mut chunks = Vec::new();
		for expected in [Some(666), Some(1332), None] {
			let part = read.range(&body, 7).unwrap();
			assert!(crate::context::estimated_tokens(&part.text) <= 2000);
			assert_eq!(part.char_offset, expected);
			assert_eq!(part.next_line, expected.map(|_| 2));
			chunks.push(part.text);
			read.from_line = part.next_line;
			read.char_offset = part.char_offset;
		}
		assert_eq!(chunks.concat(), format!("{}終\nend", "日".repeat(1332)));
		let part = read
			.range(&format!("{}\nnext", "a".repeat(2000)), 7)
			.unwrap();
		assert_eq!((part.next_line, part.char_offset), (Some(2), None));
	}
}
