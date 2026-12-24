//! `file_search` of Drive files. Which files a Run may search is decided under
//! its authority, their text is read with no transaction open (ADR 0234), and
//! what the answer names is authorized again before the Run sees it.
use super::{Fetch, Step, because, bytes_gone, db, raise};
use crate::apps::execution::{
	capabilities::serializers::contracts::{SearchMode, ToolFileSearch},
	repositories::stored_files::StoredBlob,
};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::OutsideTx;
use aidash_domain::{
	Run,
	agent_result::Explain,
	drive::refusal::{DriveItemError, DriveReason, DriveRefusal},
	nodes::NodeName,
};
use reinhardt::query::{Alias, Expr, ExprTrait, Order};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Drive content one `file_search` call reads. Above it the call returns what
/// it found with a cursor, so a search of a large Drive answers in parts
/// instead of holding one call open; nothing is skipped.
const SEARCH_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Longest line a match shows, in characters.
const SNIPPET_CHARS: usize = 2000;

/// Where a Drive search continues: the next line of one file in Drive order.
#[derive(serde::Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SearchCursor {
	query: String,
	node: String,
	path: String,
	line: usize,
}

impl SearchCursor {
	fn encode(&self) -> String {
		use base64::Engine as _;
		base64::engine::general_purpose::URL_SAFE_NO_PAD
			.encode(serde_json::to_vec(self).expect("cursor serialization"))
	}
	fn decode(encoded: &str, query: &str) -> Result<Self> {
		use base64::Engine as _;
		let invalid = || because(DriveReason::CursorInvalid);
		let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(encoded)
			.map_err(|_| invalid())?;
		let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
		if cursor.query != query {
			return Err(because(DriveReason::CursorStale));
		}
		Ok(cursor)
	}
	/// Whether a file comes before this cursor in Drive order.
	fn passed(&self, node: &str, path: &str) -> bool {
		(node, path) < (self.node.as_str(), self.path.as_str())
	}
}

/// One file a search may read, in Drive order.
struct Candidate {
	entry: Uuid,
	node: String,
	path: String,
	version: i64,
	digest: String,
	media_type: String,
	/// The text to scan; none when its media type never holds text.
	text: Option<StoredBlob>,
	/// Lines an earlier part of this search already covered.
	skip: usize,
}

/// The text a search has left to read.
pub(crate) struct Scan {
	query: String,
	needle: String,
	matcher: Option<regex::Regex>,
	limit: usize,
	files: Vec<Candidate>,
	/// The file the search continues with when every planned file is read.
	rest: Option<(Uuid, SearchCursor)>,
}

/// The matches a search collects, up to its limit.
pub(crate) struct Found {
	limit: usize,
	matches: Vec<Value>,
	unavailable: Vec<Value>,
	/// Files whose content the answer shows.
	reads: BTreeSet<Uuid>,
	/// Files the answer names, with or without content.
	named: BTreeSet<Uuid>,
	next: Option<SearchCursor>,
}

impl Found {
	fn new(limit: usize) -> Self {
		Self {
			limit,
			matches: Vec::new(),
			unavailable: Vec::new(),
			reads: BTreeSet::new(),
			named: BTreeSet::new(),
			next: None,
		}
	}

	fn is_full(&self) -> bool {
		self.matches.len() + self.unavailable.len() >= self.limit
	}

	fn matched(&mut self, entry: Uuid, value: Value) {
		self.reads.insert(entry);
		self.named.insert(entry);
		self.matches.push(value);
	}

	fn unavailable(&mut self, entry: Uuid, value: Value) {
		self.named.insert(entry);
		self.unavailable.push(value);
	}

	async fn answer(self, access: &mut Access, run: &Run) -> Result<Step> {
		db::record_reads(access, run, self.reads).await?;
		Ok(Step::Ready(json!({
			"matches": self.matches,
			"unavailable": self.unavailable,
			"truncated": self.next.is_some(),
			"next_cursor": self.next.map(|cursor| cursor.encode()),
		})))
	}
}

pub(super) async fn files(
	access: &mut Access,
	run: &Run,
	input: Value,
	found: Option<Found>,
) -> Result<Step> {
	if let Some(found) = found {
		let mut visible = true;
		for entry in &found.named {
			visible = visible && db::source_visible(access, *entry).await?;
		}
		if visible {
			return found.answer(access, run).await;
		}
		// Something it names is no longer readable: search what still is.
	}
	let input: ToolFileSearch = serde_json::from_value(input)?;
	let limit = input.limit.unwrap_or(50);
	if input.query.len() > 1024 || !(1..=100).contains(&limit) {
		return Err(because(DriveReason::FileSearchLimit));
	}
	let matcher = match input.mode {
		SearchMode::Regex => Some(regex::Regex::new(&input.query).map_err(|error| {
			raise(DriveRefusal::PatternInvalid {
				detail: error.to_string(),
			})
		})?),
		_ => None,
	};
	let query = crate::registry::digest(&json!([input.query, input.mode, input.path, input.glob]));
	let resume = input
		.cursor
		.as_deref()
		.filter(|cursor| !cursor.trim().is_empty())
		.map(|cursor| SearchCursor::decode(cursor, &query))
		.transpose()?;
	let tenant = access.identity.tenant.clone();
	let drives_query = db::select("drives", &tenant)
		.order_by(Alias::new("node"), Order::Asc)
		.to_owned();
	let mut drives = db::rows::<db::Drive>(access.tx.as_mut(), &drives_query).await?;
	// The cursor compares bytes, so the walk sorts by bytes too, whatever the
	// database collation orders.
	drives.sort_by(|a, b| a.node.cmp(&b.node));
	let glob = input.glob.as_deref().map(simple_glob).transpose()?;
	let mut paths = Found::new(limit);
	let mut planned = Plan::new(limit);
	let mut rest = None;
	'drives: for drive in drives {
		if resume
			.as_ref()
			.is_some_and(|cursor| drive.node.as_str() < cursor.node.as_str())
		{
			continue;
		}
		let grant = match db::grant(access, &NodeName::parse(&drive.node)?).await {
			Ok(grant) if grant.authority().reads(drive.closed, "") => grant,
			Ok(_) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
				continue;
			}
			Err(error) => return Err(error),
		};
		let mut entries_query = db::snapshot(&drive, &grant.tenant, drive.head)?;
		db::readable(&mut entries_query, &grant);
		if let Some(prefix) = &input.path {
			let prefix = prefix.trim_matches('/');
			if !prefix.is_empty() {
				aidash_domain::registry::rules::validate_path(prefix)?;
				entries_query.cond_where(
					reinhardt::query::Condition::any()
						.add(db::col("path").eq(Expr::value(prefix)))
						.add(db::col("path").like(format!("{}/%", db::escape_like(prefix)))),
				);
			}
		}
		entries_query.order_by(Alias::new("path"), Order::Asc);
		let mut readable = BTreeMap::new();
		let mut entries = db::rows::<db::Entry>(access.tx.as_mut(), &entries_query).await?;
		entries.sort_by(|a, b| a.file.path.cmp(&b.file.path));
		for entry in entries {
			let path = entry.file.path;
			if resume
				.as_ref()
				.is_some_and(|cursor| cursor.passed(&drive.node, &path))
			{
				continue;
			}
			let version = entry.file.added_in_version;
			if let std::collections::btree_map::Entry::Vacant(slot) = readable.entry(version) {
				slot.insert(db::producer_readable(access, &tenant, drive.id, version).await?);
			}
			if !readable[&version] || glob.as_ref().is_some_and(|glob| !glob.is_match(&path)) {
				continue;
			}
			let full = if matches!(input.mode, SearchMode::Path) {
				if !path.contains(&input.query) {
					continue;
				}
				paths.is_full()
			} else {
				planned.is_full()
			};
			if full {
				let next = SearchCursor {
					query: query.clone(),
					node: drive.node.clone(),
					path,
					line: 0,
				};
				rest = Some((entry.id, next));
				break 'drives;
			}
			if matches!(input.mode, SearchMode::Path) {
				paths.matched(
					entry.id,
					json!({"drive":{"node":drive.node,"path":path,"version":version},"digest":entry.file.digest,"size":entry.file.size}),
				);
				continue;
			}
			let size = entry.file.size as u64;
			planned.push(Candidate {
				entry: entry.id,
				skip: resume
					.as_ref()
					.filter(|cursor| cursor.node == drive.node && cursor.path == path)
					.map_or(0, |cursor| cursor.line),
				node: drive.node.clone(),
				path,
				version,
				// A file without text says so; it is never skipped silently. Every
				// other file is read until it shows it is not UTF-8 text.
				text: (!binary_media(&entry.file.media_type))
					.then(|| StoredBlob::new(&tenant, &entry.file.digest, size)),
				digest: entry.file.digest,
				media_type: entry.file.media_type,
			});
		}
	}
	if planned.files.is_empty() {
		paths.next = rest.map(|(_, next)| next);
		return paths.answer(access, run).await;
	}
	Ok(Step::Outside(Fetch::Search(Scan {
		query,
		needle: input.query,
		matcher,
		limit,
		files: planned.files,
		rest,
	})))
}

/// The files one call searches. It stops at what the call reads at most, so a
/// large Drive is not listed to its end for every part of a search.
struct Plan {
	limit: usize,
	files: Vec<Candidate>,
	bytes: u64,
	without_text: usize,
}

impl Plan {
	fn new(limit: usize) -> Self {
		Self {
			limit,
			files: Vec::new(),
			bytes: 0,
			without_text: 0,
		}
	}

	fn is_full(&self) -> bool {
		self.bytes >= SEARCH_SCAN_BYTES || self.without_text >= self.limit
	}

	fn push(&mut self, file: Candidate) {
		match &file.text {
			// How much is left of a file an earlier part began is not known here.
			Some(text) if file.skip == 0 => self.bytes += text.size(),
			Some(_) => {}
			None => self.without_text += 1,
		}
		self.files.push(file);
	}
}

impl Scan {
	pub(super) async fn run(self, store: &Store, outside: &mut OutsideTx) -> Result<Found> {
		let mut found = Found::new(self.limit);
		let mut scanned = 0_u64;
		for file in self.files {
			let location = json!({"node":file.node,"path":file.path,"version":file.version});
			let at = |line| SearchCursor {
				query: self.query.clone(),
				node: file.node.clone(),
				path: file.path.clone(),
				line,
			};
			let Some(mut text) = file.text else {
				if found.is_full() {
					return Ok(found.until(file.entry, at(0)));
				}
				found.unavailable(
					file.entry,
					json!({"drive":location,"error":DriveItemError::NoText.explain(),"media_type":file.media_type}),
				);
				continue;
			};
			let mut lines = Lines::default();
			let mut offset = 0;
			let mut index = 0_usize;
			loop {
				let line = match lines.next() {
					Line::More => {
						let part = text
							.read_from(store, outside, offset, SEARCH_PART_BYTES)
							.await?
							.ok_or_else(bytes_gone)?;
						offset += part.len() as u64;
						lines.push(&part, offset >= text.size());
						continue;
					}
					Line::End => break,
					Line::Read(line) => Some(line),
					// One very long line, such as minified JSON, names its file
					// and the search goes on with the next one.
					Line::TooLong => None,
				};
				index += 1;
				if line.is_some() && index <= file.skip {
					continue;
				}
				let read = match line.map(|line| (line.len(), std::str::from_utf8(line))) {
					None => Err(DriveItemError::LineTooLong),
					Some((_, Err(_))) => Err(DriveItemError::NoText),
					Some((bytes, Ok(line))) => Ok((bytes, line)),
				};
				let (bytes, line) = match read {
					Ok(read) => read,
					Err(error) => {
						if found.is_full() {
							return Ok(found.until(file.entry, at(index - 1)));
						}
						found.unavailable(
							file.entry,
							json!({"drive":location,"error":error.explain(),"line":index}),
						);
						break;
					}
				};
				scanned += bytes as u64;
				let body = line.trim_end_matches(['\n', '\r']);
				let matched = self
					.matcher
					.as_ref()
					.map_or_else(|| body.contains(&self.needle), |regex| regex.is_match(body));
				if matched {
					if found.is_full() {
						return Ok(found.until(file.entry, at(index - 1)));
					}
					found.matched(
						file.entry,
						json!({"drive":location,"digest":file.digest,"line":index,"text":body.chars().take(SNIPPET_CHARS).collect::<String>()}),
					);
				}
				if scanned >= SEARCH_SCAN_BYTES {
					return Ok(found.until(file.entry, at(index)));
				}
			}
		}
		Ok(match self.rest {
			Some((entry, next)) => found.until(entry, next),
			None => found,
		})
	}
}

impl Found {
	/// The answer so far, which continues at `next` in the file `entry`.
	fn until(mut self, entry: Uuid, next: SearchCursor) -> Self {
		self.named.insert(entry);
		self.next = Some(next);
		self
	}
}

/// The longest line a Drive search holds: one line is read into memory whole,
/// so a file without line breaks cannot make the server hold all of it.
const SEARCH_LINE_BYTES: usize = 64 * 1024;
/// Bytes one read of a searched file asks the store for.
const SEARCH_PART_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Line<'a> {
	/// The next line needs more of the file.
	More,
	End,
	/// A line with its line break.
	Read(&'a [u8]),
	TooLong,
}

/// Lines of a file that arrives in parts, one at most [`SEARCH_LINE_BYTES`].
#[derive(Default)]
struct Lines {
	bytes: Vec<u8>,
	at: usize,
	last: bool,
}

impl Lines {
	/// Add the next part of the file; `last` when nothing follows it.
	fn push(&mut self, part: &[u8], last: bool) {
		self.bytes.drain(..self.at);
		self.at = 0;
		self.bytes.extend_from_slice(part);
		self.last = last;
	}

	fn next(&mut self) -> Line<'_> {
		let left = &self.bytes[self.at..];
		let length = match left.iter().position(|byte| *byte == b'\n') {
			Some(end) => end + 1,
			None if left.len() > SEARCH_LINE_BYTES => return Line::TooLong,
			None if !self.last => return Line::More,
			None if left.is_empty() => return Line::End,
			None => left.len(),
		};
		if length > SEARCH_LINE_BYTES {
			return Line::TooLong;
		}
		let start = self.at;
		self.at += length;
		Line::Read(&self.bytes[start..self.at])
	}
}

/// Media types whose files never hold searchable text.
fn binary_media(media_type: &str) -> bool {
	media_type.starts_with("image/")
		|| media_type.starts_with("audio/")
		|| media_type.starts_with("video/")
		|| matches!(
			media_type,
			"application/pdf" | "application/zip" | "application/gzip" | "application/x-tar"
		) || media_type.starts_with("application/vnd.")
}

fn simple_glob(pattern: &str) -> Result<regex::Regex> {
	if pattern.len() > 1024 {
		return Err(because(DriveReason::GlobTooLong));
	}
	let mut regex = String::from("^");
	let mut chars = pattern.chars().peekable();
	while let Some(ch) = chars.next() {
		match ch {
			'*' if chars.next_if_eq(&'*').is_some() => regex.push_str(".*"),
			'*' => regex.push_str("[^/]*"),
			'?' => regex.push_str("[^/]"),
			ch => regex.push_str(&regex::escape(&ch.to_string())),
		}
	}
	regex.push('$');
	regex::Regex::new(&regex).map_err(|error| {
		raise(DriveRefusal::PatternInvalid {
			detail: error.to_string(),
		})
	})
}

#[cfg(test)]
mod tests;
