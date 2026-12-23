//! Reads of stored files, planned and answered apart (ADR 0234). Under the
//! Run's authority a call decides which files it may read and what it asks of
//! them, from the database alone, and hands that over as a [`StoredQuery`].
//! The owner of the authority's transaction answers it with none open. The call
//! is then made again and takes the answer only if it plans the same.
use super::{Cursor, FileEntry, files, reference_of, require_usable};
use crate::{
	Error, Result,
	ports::capabilities::files::{FileScopePort, Limits, StoredFiles},
};
use aidash_domain::{
	capabilities::{
		files::{FileRead, FileSearch, Representation, SearchMode},
		operations::FileScope,
		sessions::Area,
	},
	provider::ContentPart,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet},
	time::Duration,
};
use uuid::Uuid;

/// The most bytes of one file a search asks for at once.
const PART_BYTES: u64 = 4 << 20;

/// What a call came to under the Run's authority.
pub enum Attempt<T> {
	/// The manifest, the database or an answer drawn before was enough.
	Done(T),
	/// It needs stored bytes first; the call is then made again with them.
	Read(Box<StoredQuery>),
}

impl From<Value> for Attempt<Value> {
	fn from(value: Value) -> Self {
		Self::Done(value)
	}
}

/// One read of stored files, to be answered with no transaction open.
#[derive(Clone, Debug)]
pub struct StoredQuery(Query);

#[derive(Clone, Debug)]
enum Query {
	Text(Text),
	Search(Box<Search>),
	/// Every byte of some files, such as the pinned Skills'.
	Whole(Vec<FileEntry>),
}

#[derive(Clone, Debug)]
pub enum StoredAnswer {
	/// The result of a tool call.
	Value(Value),
	/// What each file of [`StoredQuery::whole`] holds, by its id.
	Files(BTreeMap<Uuid, Vec<u8>>),
}

impl StoredQuery {
	pub fn whole(files: Vec<FileEntry>) -> Self {
		Self(Query::Whole(files))
	}

	/// Two queries with one key ask the same of the same bytes.
	pub fn key(&self) -> String {
		aidash_domain::registry::rules::digest(&match &self.0 {
			Query::Text(plan) => json!(["text", plan.file, plan.requested, plan.limit]),
			Query::Search(plan) => json!([
				"search",
				plan.input,
				plan.files,
				plan.revoked,
				plan.cursor,
				[plan.limits.search_bytes as u64, plan.limits.search_seconds],
			]),
			Query::Whole(files) => json!(["whole", files]),
		})
	}

	/// The files this may read.
	pub fn files(&self) -> Vec<&FileEntry> {
		match &self.0 {
			Query::Text(plan) => vec![&plan.file],
			Query::Search(plan) => plan
				.files
				.iter()
				.skip(plan.cursor.file)
				.filter(|file| plan.covers(file))
				.collect(),
			Query::Whole(files) => files.iter().collect(),
		}
	}

	/// How long the answer may take, and what to say when it took longer. A
	/// search returns at its slice with a cursor, so its limit only ends one
	/// whose file stopped answering mid-read.
	pub fn time_limit(&self) -> Option<(Duration, Error)> {
		match &self.0 {
			Query::Text(plan) => Some((
				Duration::from_secs(plan.seconds),
				Error::Invalid("READ_TIME_LIMIT".into()),
			)),
			Query::Search(plan) => {
				let stalled = 2 * plan.limits.search_seconds;
				Some((
					Duration::from_secs(stalled),
					Error::Invalid(format!(
						"SEARCH_STALLED: a Reference file did not answer within {stalled} s; retry"
					)),
				))
			}
			Query::Whole(_) => None,
		}
	}

	pub async fn run(&self, stored: &mut dyn StoredFiles) -> Result<StoredAnswer> {
		match &self.0 {
			Query::Text(plan) => {
				let bytes = stored
					.read_range(&plan.file, plan.read_start as u64, plan.read_limit())
					.await?;
				plan.answer(bytes).map(StoredAnswer::Value)
			}
			Query::Search(plan) => plan.run(stored).await.map(StoredAnswer::Value),
			Query::Whole(files) => {
				let mut read = BTreeMap::new();
				for file in files {
					let mut bytes = Vec::new();
					loop {
						let part = stored
							.read_range(file, bytes.len() as u64, PART_BYTES)
							.await?;
						bytes.extend_from_slice(&part);
						if part.is_empty() || bytes.len() as u64 >= file.size {
							break;
						}
					}
					read.insert(file.file_id, bytes);
				}
				Ok(StoredAnswer::Files(read))
			}
		}
	}

	/// Answer a query over Reference Documents under the authority that planned
	/// it: their text is in the database.
	pub(super) async fn run_in(&self, scope: &mut dyn FileScopePort) -> Result<Value> {
		match self.run(&mut Documents { scope, open: None }).await? {
			StoredAnswer::Value(value) => Ok(value),
			StoredAnswer::Files(_) => Err(Error::Conflict("FILE_CHANGED".into())),
		}
	}
}

/// Every byte of `files`, or the query that asks for them.
pub(crate) fn whole(
	scope: &mut dyn FileScopePort,
	files: Vec<FileEntry>,
) -> Result<Attempt<BTreeMap<Uuid, Vec<u8>>>> {
	if files.is_empty() {
		return Ok(Attempt::Done(BTreeMap::new()));
	}
	let query = StoredQuery::whole(files);
	Ok(match scope.stored(&query)? {
		Some(StoredAnswer::Files(files)) => Attempt::Done(files),
		Some(StoredAnswer::Value(_)) | None => Attempt::Read(Box::new(query)),
	})
}

/// Reference Documents, whose text is held whole while a search reads it.
struct Documents<'a> {
	scope: &'a mut dyn FileScopePort,
	open: Option<(Uuid, Vec<u8>)>,
}

#[async_trait::async_trait]
impl StoredFiles for Documents<'_> {
	async fn read_range(&mut self, file: &FileEntry, offset: u64, limit: u64) -> Result<Vec<u8>> {
		if self.open.as_ref().is_none_or(|(id, _)| *id != file.file_id) {
			let text = self.scope.reference_document_text(file).await?;
			self.open = Some((file.file_id, text));
		}
		let (_, text) = self.open.as_ref().expect("opened above");
		let start = usize::try_from(offset)
			.unwrap_or(usize::MAX)
			.min(text.len());
		let end = text
			.len()
			.min(start.saturating_add(usize::try_from(limit).unwrap_or(usize::MAX)));
		Ok(text[start..end].to_vec())
	}
}

/// For a slice that opens no file.
struct NoFiles;

#[async_trait::async_trait]
impl StoredFiles for NoFiles {
	async fn read_range(&mut self, _: &FileEntry, _: u64, _: u64) -> Result<Vec<u8>> {
		Err(Error::Internal("a path search opened a file".into()))
	}
}

/// Plan one `file_read` of a manifest file under the Run's authority.
pub(super) async fn read(
	scope: &mut dyn FileScopePort,
	area: &Area,
	input: FileRead,
) -> Result<Attempt<Value>> {
	let file = files(area)?
		.into_iter()
		.find(|f| f.file_id == input.file_id)
		.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
	require_usable(scope, &file).await?;
	if input
		.expected_digest
		.as_ref()
		.is_some_and(|digest| digest != &file.digest)
	{
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	if matches!(input.representation, Representation::ModelInput) {
		if input.expected_digest.as_deref() != Some(file.digest.as_str())
			|| input.offset.is_some()
			|| input.max_bytes.is_some()
		{
			return Err(Error::Invalid(
				"model input requires an exact digest and no read range".into(),
			));
		}
		// No size is checked beforehand: a provider that refuses the size says so
		// as `provider_input_too_large` (#1168 decision 12).
		ContentPart::modality_for_media_type(&file.media_type)?;
		return Ok(Attempt::Done(
			json!({"metadata":file,"digest":file.digest,"truncated":false}),
		));
	}
	if matches!(input.representation, Representation::Metadata) {
		return Ok(Attempt::Done(
			json!({"metadata":file,"digest":file.digest,"truncated":false}),
		));
	}
	if matches!(input.representation, Representation::PageImage)
		|| input.page.is_some()
		|| input.visual.is_some()
	{
		return Err(Error::Invalid(
			"PAGE_IMAGE_UNSUPPORTED: page images are drawn from Reference files".into(),
		));
	}
	let requested = input.offset.unwrap_or(0);
	let offset = requested.min(usize::try_from(file.size).unwrap_or(usize::MAX));
	let read_start = offset.saturating_sub(3);
	// A larger request reads the Run's most; `truncated` and `next_offset` say
	// where the rest starts (#1168 decision 9).
	let read_bytes = scope.limits()?.read_bytes;
	let limit = input.max_bytes.unwrap_or(read_bytes).min(read_bytes);
	if limit == 0 {
		return Err(Error::Invalid("INVALID_READ_RANGE".into()));
	}
	let plan = Text {
		file,
		requested,
		offset,
		read_start,
		limit,
		seconds: scope.limits()?.search_seconds,
	};
	if plan.file.scope == FileScope::ReferenceDocuments {
		let bytes = scope
			.reference_document_range(&plan.file, plan.read_start as u64, plan.read_limit())
			.await?;
		return plan.answer(bytes).map(Attempt::Done);
	}
	Ok(Attempt::Read(Box::new(StoredQuery(Query::Text(plan)))))
}

/// A `file_read` whose range is known and whose bytes are not.
#[derive(Clone, Debug)]
struct Text {
	file: FileEntry,
	requested: usize,
	offset: usize,
	read_start: usize,
	limit: usize,
	seconds: u64,
}

impl Text {
	fn read_limit(&self) -> u64 {
		self.limit.saturating_add(self.offset - self.read_start) as u64
	}

	/// Shape the bytes of the planned range as the call's result.
	fn answer(&self, bytes: Vec<u8>) -> Result<Value> {
		let Self {
			file,
			requested,
			offset,
			read_start,
			limit,
			..
		} = self;
		let (requested, offset, read_start, limit) = (*requested, *offset, *read_start, *limit);
		let mut start = offset - read_start;
		if start > bytes.len() {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		while !super::super::projection::boundary(&bytes, start) {
			start -= 1;
		}
		let offset = read_start + start;
		let bytes = &bytes[start..bytes.len().min(start.saturating_add(limit))];
		let text = match std::str::from_utf8(bytes) {
			Ok(text) => text,
			Err(error) if error.error_len().is_none() => {
				std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| Error::Forbidden)?
			}
			Err(_) => {
				return Err(Error::Invalid(
					"REPRESENTATION_UNAVAILABLE_OR_INVALID_UTF8_OFFSET".into(),
				));
			}
		};
		let end = offset + text.len();
		if end == offset && (offset as u64) < file.size {
			return Err(Error::Invalid(
				"READ_BUDGET: max_bytes cannot contain the next UTF-8 character".into(),
			));
		}
		let mut result = json!({"content":text,"metadata":file,"digest":file.digest,"encoding":"utf8","next_offset":((end as u64)<file.size).then_some(end),"truncated":(end as u64)<file.size});
		if offset != requested {
			result["input_correction"] =
				json!({"field":"offset","requested":requested,"used":offset});
		}
		Ok(result)
	}
}

/// Plan one `file_search` slice over a manifest under the Run's authority.
pub(super) async fn search(
	scope: &mut dyn FileScopePort,
	area: &Area,
	input: FileSearch,
) -> Result<Attempt<Value>> {
	// Without a limit a page holds as many results as its bytes allow.
	let limit = input.limit.unwrap_or(usize::MAX);
	// An empty query lists paths; only path mode has a meaning for it.
	if (input.query.is_empty() && !matches!(input.mode, SearchMode::Path))
		|| input.query.len() > 1024
		|| limit == 0
	{
		return Err(Error::Invalid("INVALID_SEARCH_BUDGET".into()));
	}
	if let Some(path) = &input.path {
		aidash_domain::registry::rules::validate_path(path)?;
	}
	// Refused here, before anything is read.
	pattern(&input)?;
	let hash = aidash_domain::registry::rules::digest(&json!([
		input.query,
		input.mode,
		input.scope,
		input.path,
		&area.manifest
	]));
	let cursor = match input
		.cursor
		.as_deref()
		.filter(|value| !value.trim().is_empty())
	{
		Some(encoded) if encoded.len() <= 2048 => serde_json::from_slice::<Cursor>(
			&URL_SAFE_NO_PAD
				.decode(encoded)
				.map_err(|_| Error::Invalid("INVALID_CURSOR".into()))?,
		)
		.map_err(|_| Error::Invalid("INVALID_CURSOR".into()))?,
		Some(_) => return Err(Error::Invalid("INVALID_CURSOR".into())),
		None => Cursor {
			area: area.id,
			generation: area.generation,
			revision: area.revision,
			query: hash.clone(),
			file: 0,
			line: 0,
		},
	};
	if cursor.area != area.id
		|| cursor.generation != area.generation
		|| cursor.revision != area.revision
		|| cursor.query != hash
	{
		return Err(Error::Conflict("STALE_CURSOR".into()));
	}
	let files = files(area)?;
	// A Reference file revoked after the Area was given it drops out of the search
	// and the rest stay searchable. One query covers the whole Reference set.
	let revoked = if input.scope == FileScope::References {
		let ids = files.iter().filter_map(reference_of).collect::<Vec<_>>();
		if ids.is_empty() {
			BTreeSet::new()
		} else {
			scope.unusable_references(&ids).await?
		}
	} else {
		BTreeSet::new()
	};
	let plan = Search {
		input,
		files,
		revoked,
		cursor,
		limit,
		limits: scope.limits()?,
	};
	if matches!(plan.input.mode, SearchMode::Path) {
		// Paths come from the manifest; no file is opened.
		return plan.run(&mut NoFiles).await.map(Attempt::Done);
	}
	Ok(Attempt::Read(Box::new(StoredQuery(Query::Search(
		Box::new(plan),
	)))))
}

/// A `file_search` slice whose files and start are known.
#[derive(Clone, Debug)]
struct Search {
	input: FileSearch,
	files: Vec<FileEntry>,
	revoked: BTreeSet<Uuid>,
	cursor: Cursor,
	limit: usize,
	limits: Limits,
}

impl Search {
	/// Whether the slice may read `file` at all.
	fn covers(&self, file: &FileEntry) -> bool {
		file.scope == self.input.scope
			&& self
				.input
				.path
				.as_ref()
				.is_none_or(|path| file.path == *path || file.path.starts_with(&format!("{path}/")))
			&& reference_of(file).is_none_or(|id| !self.revoked.contains(&id))
	}

	/// Return what was found when the slice ends, with a cursor to continue.
	/// Always make some progress first.
	async fn run(&self, stored: &mut dyn StoredFiles) -> Result<Value> {
		let Self {
			input,
			files,
			limit,
			limits,
			..
		} = self;
		let limit = *limit;
		let mut cursor = self.cursor.clone();
		let pattern = pattern(input)?;
		let started = std::time::Instant::now();
		let budget = std::time::Duration::from_secs(limits.search_seconds);
		let page_budget = limits.search_bytes.saturating_sub(2768);
		let mut page_bytes = 0;
		let mut scanned = false;
		let mut matches = vec![];
		let mut unavailable: Vec<Value> = vec![];
		'files: while cursor.file < files.len() {
			if scanned && started.elapsed() > budget {
				break;
			}
			let file = &files[cursor.file];
			if !self.covers(file) {
				cursor.file += 1;
				cursor.line = 0;
				continue;
			}
			let mut reader = if matches!(input.mode, SearchMode::Path) {
				Lines::of(file.path.as_bytes().to_vec())
			} else {
				Lines::new(file)
			};
			let mut exhausted = true;
			let mut index = 0;
			loop {
				let line = match reader.next(stored).await {
					Ok(Some(line)) => line,
					Ok(None) => break,
					// A file with a very long line, such as minified JSON, must not
					// stop a search of everything else.
					Err(Error::Invalid(message))
						if message.starts_with("SEARCH_LINE_LIMIT")
							&& input.path.as_deref() != Some(&file.path) =>
					{
						// A full page must not lose what it found: stop here with a cursor, and
						// the next page, which starts empty, reports this file and moves on.
						let item = json!({"file_id":file.file_id,"error":"SEARCH_LINE_LIMIT"});
						let bytes = page_bytes + item.to_string().len() + 1;
						if matches.len() + unavailable.len() >= limit || bytes > page_budget {
							cursor.line = index;
							exhausted = false;
							break;
						}
						page_bytes = bytes;
						unavailable.push(item);
						scanned = true;
						break;
					}
					Err(error) => return Err(error),
				};
				let index = {
					let current = index;
					index += 1;
					current
				};
				if index < cursor.line {
					continue;
				}
				let Ok(line) = std::str::from_utf8(&line) else {
					if input.path.as_deref() == Some(&file.path) {
						return Err(Error::Invalid(
							"REPRESENTATION_UNAVAILABLE: invalid UTF-8".into(),
						));
					}
					let item = json!({"file_id":file.file_id,"error":"REPRESENTATION_UNAVAILABLE"});
					let bytes = page_bytes + item.to_string().len() + 1;
					if matches.len() + unavailable.len() >= limit || bytes > page_budget {
						cursor.line = index;
						exhausted = false;
						break;
					}
					page_bytes = bytes;
					scanned = true;
					unavailable.push(item);
					break;
				};
				if scanned && index % 64 == 0 && started.elapsed() > budget {
					cursor.line = index;
					break 'files;
				}
				scanned = true;
				let found = pattern
					.as_ref()
					.map_or_else(|| line.contains(&input.query), |p| p.is_match(line));
				if found {
					let mut end = line.len().min(512);
					while !line.is_char_boundary(end) {
						end -= 1;
					}
					let item = json!({"file_id":file.file_id,"path":file.path,"digest":file.digest,"location":{"line":index+1,"source":file.provenance},"snippet":&line[..end]});
					let byte_count = page_bytes + item.to_string().len() + 1;
					if matches.len() + unavailable.len() >= limit || byte_count > page_budget {
						if matches.is_empty() && unavailable.is_empty() {
							return Err(Error::Invalid(
								"SEARCH_RESULT_LIMIT: one match exceeds the configured page budget"
									.into(),
							));
						}
						cursor.line = index;
						exhausted = false;
						break;
					}
					page_bytes = byte_count;
					matches.push(item);
				}
				cursor.line = index + 1;
			}
			if !exhausted {
				break;
			}
			cursor.file += 1;
			cursor.line = 0;
		}
		let next = (cursor.file < files.len()).then(|| {
			URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("cursor serialization"))
		});
		Ok(
			json!({"matches":matches,"unavailable":unavailable,"truncated":next.is_some(),"next_cursor":next}),
		)
	}
}

fn pattern(input: &FileSearch) -> Result<Option<regex::Regex>> {
	match input.mode {
		SearchMode::Regex => regex::RegexBuilder::new(&input.query)
			.size_limit(65536)
			.build()
			.map(Some)
			.map_err(|_| Error::Invalid("INVALID_REGEX".into())),
		_ => Ok(None),
	}
}

/// The lines of one file, read a part at a time.
struct Lines<'a> {
	/// The file to read on from; none once its bytes are all here.
	file: Option<&'a FileEntry>,
	offset: u64,
	bytes: Vec<u8>,
	at: usize,
}

impl<'a> Lines<'a> {
	fn new(file: &'a FileEntry) -> Self {
		Self {
			file: Some(file),
			offset: 0,
			bytes: Vec::new(),
			at: 0,
		}
	}

	fn of(bytes: Vec<u8>) -> Self {
		Self {
			file: None,
			offset: 0,
			bytes,
			at: 0,
		}
	}

	/// The bytes read and not yet used; empty only at the end of the file.
	async fn fill(&mut self, stored: &mut dyn StoredFiles) -> Result<&[u8]> {
		if self.at == self.bytes.len()
			&& let Some(file) = self.file
		{
			self.bytes = stored.read_range(file, self.offset, PART_BYTES).await?;
			self.at = 0;
			self.offset += self.bytes.len() as u64;
			if self.bytes.is_empty() || self.offset >= file.size {
				self.file = None;
			}
		}
		Ok(&self.bytes[self.at..])
	}

	async fn next(&mut self, stored: &mut dyn StoredFiles) -> Result<Option<Vec<u8>>> {
		let mut output = vec![];
		loop {
			let bytes = self.fill(stored).await?;
			if bytes.is_empty() {
				return Ok((!output.is_empty()).then_some(output));
			}
			let end = bytes.iter().position(|b| *b == b'\n');
			let count = end.map_or(bytes.len(), |n| n + 1);
			if output.len() + count > 65536 {
				return Err(Error::Invalid(
					"SEARCH_LINE_LIMIT: select a smaller text representation".into(),
				));
			}
			output.extend_from_slice(&bytes[..count]);
			self.at += count;
			if end.is_some() {
				output.pop();
				return Ok(Some(output));
			}
		}
	}
}
