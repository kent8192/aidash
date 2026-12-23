//! One page of a line search over stored files. A page ends at its deadline
//! even while the blob store is slow, and says where the next one continues.
//!
//! A file counts as text only when all of it is, as for the Runner, so a large
//! file is checked before its first match is given. What a page learned of a
//! large file is remembered by its content, so later pages neither check it
//! again nor read it from its start.
use super::{Result, StoredFile, StoredTree, component_order, refused, transport, under};
use crate::{
	capabilities::pod::patterns,
	ports::{
		blob_store::BlobReader,
		capabilities::execution_pod::{
			FileMatch, FileSearchRequest, FileSearchResult, SearchPosition,
		},
	},
};
use aidash_domain::capabilities::Digest;
use std::{
	collections::VecDeque,
	future::Future,
	sync::{Mutex, PoisonError},
	time::Duration,
};
use tokio::{
	io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, BufReader},
	time::{Instant, timeout_at},
};

/// A longer line is skipped and the page marked truncated. A page must be able
/// to read one such piece: a store too slow for that is reported unavailable.
const MAX_LINE: u64 = (1 << 20) + 1;
const SNIPPET_CHARS: usize = 2000;
/// A file up to this size is read whole, in one request.
const SMALL_FILE: u64 = 1 << 20;
const CHUNK: usize = 64 << 10;
/// The large files whose progress is remembered, and the places in each.
const REMEMBERED_FILES: usize = 256;
const REMEMBERED_PLACES: usize = 8;

/// A place between two reads of a file.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Place {
	/// The lines read completely.
	lines: u64,
	offset: u64,
	/// Whether the offset lies inside an overlong line.
	inside: bool,
}

/// What earlier pages learned of one file. Its content never changes.
#[derive(Clone, Default)]
struct Progress {
	/// Whether all of it is text, once known.
	text: Option<bool>,
	/// The bytes found to be text, and the start of a character at their end.
	checked: u64,
	tail: Vec<u8>,
	/// Where pages ended.
	places: VecDeque<Place>,
}

type Key = (String, Digest);

static PROGRESS: Mutex<VecDeque<(Key, Progress)>> = Mutex::new(VecDeque::new());

impl Progress {
	fn recall(key: &Key) -> Self {
		let files = PROGRESS.lock().unwrap_or_else(PoisonError::into_inner);
		files
			.iter()
			.find(|(known, _)| known == key)
			.map(|(_, progress)| progress.clone())
			.unwrap_or_default()
	}

	/// Keep this beside what another search learned meanwhile.
	fn remember(mut self, key: Key) {
		let mut files = PROGRESS.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(index) = files.iter().position(|(known, _)| *known == key)
			&& let Some((_, other)) = files.remove(index)
		{
			if other.text.is_some() || (self.text.is_none() && other.checked > self.checked) {
				self.text = other.text;
				self.checked = other.checked;
				self.tail = other.tail;
			}
			for place in other.places {
				if !self.places.contains(&place) {
					self.places.push_front(place);
				}
			}
			while self.places.len() > REMEMBERED_PLACES {
				self.places.pop_front();
			}
		}
		files.push_back((key, self));
		while files.len() > REMEMBERED_FILES {
			files.pop_front();
		}
	}

	/// The furthest known place from which every line after `line` is ahead.
	fn before(&self, line: u64) -> Place {
		self.places
			.iter()
			.copied()
			.filter(|place| place.lines <= line)
			.max_by_key(|place| place.offset)
			.unwrap_or_default()
	}
}

/// Take in the next chunk of a text; `false` when it is not text. `tail` keeps
/// a character that the chunk's end cut.
fn is_text(tail: &mut Vec<u8>, chunk: &[u8]) -> bool {
	if chunk.contains(&0) {
		return false;
	}
	tail.extend_from_slice(chunk);
	let valid = match std::str::from_utf8(tail) {
		Ok(_) => tail.len(),
		Err(error) if error.error_len().is_none() => error.valid_up_to(),
		Err(_) => return false,
	};
	tail.drain(..valid);
	true
}

fn unreadable(error: std::io::Error) -> super::ExecutionPodError {
	transport(crate::Error::upstream(
		crate::upstream::Service::BlobStore,
		"search stored file",
		error,
	))
}

struct Page<'a> {
	request: &'a FileSearchRequest,
	regex: Option<fancy_regex::Regex>,
	deadline: Instant,
	matches: Vec<FileMatch>,
	truncated: bool,
	/// Whether anything was read, so that the next page starts further on.
	progressed: bool,
}

impl Page<'_> {
	/// `work`, or `None` when the page's time ends first.
	async fn within<T>(&self, work: impl Future<Output = Result<T>>) -> Result<Option<T>> {
		match timeout_at(self.deadline, work).await {
			Ok(result) => result.map(Some),
			Err(_) => Ok(None),
		}
	}

	fn over(&self) -> bool {
		self.progressed && Instant::now() >= self.deadline
	}

	fn finds(&self, line: &str) -> Result<bool> {
		match &self.regex {
			Some(regex) => regex
				.is_match(line)
				.map_err(|_| refused("regular expression exceeded its search limit")),
			None => Ok(line.contains(&self.request.pattern)),
		}
	}
}

/// How the search of one file ended.
enum Scanned {
	Whole,
	/// The page ends here; the next one continues after this line.
	Until(u64),
}

impl StoredTree {
	pub async fn file_search(&self, request: &FileSearchRequest) -> Result<FileSearchResult> {
		let regex = if request.regex {
			let regex = fancy_regex::Regex::new(&request.pattern)
				.map_err(|_| refused("invalid regular expression"))?;
			Some(regex)
		} else {
			None
		};
		let glob = request
			.glob
			.as_deref()
			.filter(|glob| !glob.is_empty())
			.map(|glob| patterns::glob(glob, true))
			.transpose()
			.map_err(|_| refused("invalid glob"))?;
		let mut page = Page {
			request,
			regex,
			deadline: Instant::now() + Duration::from_secs(request.seconds.clamp(1, 3600)),
			matches: Vec::new(),
			truncated: false,
			progressed: false,
		};
		let mut entries: Vec<_> = self.files.iter().collect();
		entries.sort_by(|(a, _), (b, _)| component_order(a, b));
		let mut next = None;
		for (path, file) in entries {
			let after = request.after.as_ref();
			if after.is_some_and(|after| component_order(path, &after.path).is_lt())
				|| request
					.path
					.as_deref()
					.is_some_and(|root| !under(path, root))
				|| glob.as_ref().is_some_and(|glob| !glob.is_match(path))
			{
				continue;
			}
			let skip = after
				.filter(|after| after.path == *path)
				.map_or(0, |after| after.line);
			let scanned = if page.over() {
				Scanned::Until(skip)
			} else {
				self.scan(path, file, skip, &mut page).await?
			};
			match scanned {
				Scanned::Whole => page.progressed = true,
				Scanned::Until(line) => {
					next = Some(SearchPosition {
						path: path.clone(),
						line,
					});
					break;
				}
			}
		}
		if next.is_some() && !page.progressed {
			return Err(transport(crate::Error::Unavailable(
				"a stored file could not be read within the search time".into(),
			)));
		}
		Ok(FileSearchResult {
			truncated: page.truncated || next.is_some(),
			matches: page.matches,
			next,
		})
	}

	async fn open(&self, file: &StoredFile, offset: u64) -> Result<BlobReader> {
		self.blobs
			.get(
				&self.tenant,
				file.digest,
				(offset > 0).then_some(offset..file.size),
			)
			.await
			.map_err(transport)?
			.ok_or_else(|| refused("the stored file is no longer available"))
	}

	/// Whether all of a large file is text; `None` when the page's time ended.
	async fn checked(
		&self,
		file: &StoredFile,
		key: &Key,
		known: &mut Progress,
		page: &mut Page<'_>,
	) -> Result<Option<bool>> {
		if known.text.is_some() {
			return Ok(known.text);
		}
		let mut text = true;
		if known.checked < file.size {
			let Some(mut reader) = page.within(self.open(file, known.checked)).await? else {
				return Ok(None);
			};
			let mut chunk = vec![0; CHUNK];
			loop {
				let read = async { reader.read(&mut chunk).await.map_err(unreadable) };
				let read = page.within(read).await?;
				if read == Some(0) {
					break;
				}
				if let Some(read) = read {
					page.progressed = true;
					known.checked += read as u64;
					text = is_text(&mut known.tail, &chunk[..read]);
					if !text {
						break;
					}
				}
				if read.is_none() || page.over() {
					known.clone().remember(key.clone());
					return Ok(None);
				}
			}
		}
		known.text = Some(text && known.tail.is_empty());
		known.tail.clear();
		known.clone().remember(key.clone());
		Ok(known.text)
	}

	async fn scan(
		&self,
		path: &str,
		file: &StoredFile,
		skip: u64,
		page: &mut Page<'_>,
	) -> Result<Scanned> {
		let large = file.size > SMALL_FILE;
		let key = (self.tenant.clone(), file.digest);
		let mut known = Progress::default();
		let mut at = Place::default();
		let mut reader: Box<dyn AsyncBufRead + Send + Unpin> = if large {
			known = Progress::recall(&key);
			match self.checked(file, &key, &mut known, page).await? {
				None => return Ok(Scanned::Until(skip)),
				Some(false) => return Ok(Scanned::Whole),
				Some(true) => {}
			}
			at = known.before(skip);
			if at.offset >= file.size {
				return Ok(Scanned::Whole);
			}
			let Some(reader) = page.within(self.open(file, at.offset)).await? else {
				return Ok(Scanned::Until(skip));
			};
			Box::new(BufReader::with_capacity(CHUNK, reader))
		} else {
			let Some(bytes) = page.within(self.bytes(file, 0, file.size)).await? else {
				return Ok(Scanned::Until(skip));
			};
			if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
				return Ok(Scanned::Whole);
			}
			Box::new(std::io::Cursor::new(bytes))
		};
		let mut raw = Vec::new();
		let end = loop {
			raw.clear();
			let read = async {
				(&mut reader)
					.take(MAX_LINE)
					.read_until(b'\n', &mut raw)
					.await
					.map_err(unreadable)
			};
			let Some(read) = page.within(read).await? else {
				break at;
			};
			if read == 0 {
				return Ok(Scanned::Whole);
			}
			let start = at;
			let cut = read as u64 == MAX_LINE && !raw.ends_with(b"\n");
			at = Place {
				lines: start.lines + u64::from(!cut),
				offset: start.offset + read as u64,
				inside: cut,
			};
			page.progressed = true;
			if start.inside || cut {
				page.truncated = true;
			} else if at.lines > skip {
				let line = std::str::from_utf8(&raw)
					.map_err(|_| refused("the stored file changed while it was read"))?
					.trim_end_matches(['\r', '\n']);
				if page.finds(line)? {
					if page.matches.len() == page.request.max_results as usize {
						break start;
					}
					let text: String = line.chars().take(SNIPPET_CHARS).collect();
					page.matches.push(FileMatch {
						path: path.to_owned(),
						line: at.lines,
						truncated: text.len() < line.len(),
						text,
					});
				}
			}
			if cut || at.lines.is_multiple_of(64) {
				if page.over() {
					break at;
				}
				tokio::task::yield_now().await;
			}
		};
		if large {
			known.places.push_back(end);
			known.remember(key);
		}
		Ok(Scanned::Until(end.lines.max(skip)))
	}
}
