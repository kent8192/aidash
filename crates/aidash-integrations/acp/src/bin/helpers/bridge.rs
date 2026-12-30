//! Answers the agent's coordination tools (ADR 0291). The harness starts
//! `aidash-acp mcp-bridge`, which only carries its stdio to the control process
//! over a Unix socket. The control token, the copies in `/context` and the right
//! to end the turn stay with the control process.

use std::{
	convert::Infallible,
	env,
	error::Error,
	fmt::Display,
	fs::{DirBuilder, File},
	io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
	net::Shutdown,
	os::unix::{fs::DirBuilderExt, net::UnixStream as BlockingStream},
	path::{Path, PathBuf},
	str, thread,
	time::{Duration, Instant},
};

use aidash_acp::{
	CancellationToken,
	beneath::remove,
	coordination::{self, Answer, Interrupt, Role},
	shared_context::{Destination, Document, SOCKET_VARIABLE, SharedContext, copy_name},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream::FuturesUnordered};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

use super::{
	client::{ControlClient, Failure, Patience},
	pod::Directories,
};

/// How long a call keeps trying while Aidash does not answer.
const OUTAGE: Duration = Duration::from_secs(120);
const REFRESH_LIMIT: Duration = Duration::from_secs(30);
/// How much of a version one answer to `file_import` carries.
const PAGE_BYTES: u64 = 4 << 20;
/// `file_read` answers as much as it does for a native Agent.
const READ_BYTES: u64 = 256 << 10;
const MAX_READ_BYTES: u64 = 1 << 20;
/// The largest Artifact that Aidash takes in one call.
const MAX_PUBLISHED_BYTES: u64 = 64 << 20;

/// The Task as `/context` shows it.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct ContextIndex {
	goal: Value,
	files: Value,
	artifacts: Value,
}

impl ContextIndex {
	pub(crate) fn write(&self, shared: &SharedContext) -> io::Result<()> {
		shared.write(Document::Goal, &self.goal)?;
		shared.write(Document::Files, &self.files)?;
		shared.write(Document::Artifacts, &self.artifacts)
	}
}

/// Where the harness's coordination server reaches the control process.
pub(crate) struct Socket {
	listener: UnixListener,
	directory: PathBuf,
	path: PathBuf,
}

impl Socket {
	pub(crate) fn open(temp: &Path) -> io::Result<Self> {
		// The path is short, because macOS allows a socket 104 bytes.
		let directory = temp.join(format!("aidash-acp-{}", std::process::id()));
		remove(&directory)?;
		DirBuilder::new().mode(0o700).create(&directory)?;
		let path = directory.join("bridge.sock");
		Ok(Self {
			listener: UnixListener::bind(&path)?,
			directory,
			path,
		})
	}

	pub(crate) fn path(&self) -> &Path {
		&self.path
	}
}

impl Drop for Socket {
	fn drop(&mut self) {
		let _ = remove(&self.directory);
	}
}

pub(crate) struct Bridge<'a> {
	pub(crate) control: &'a ControlClient,
	pub(crate) shared: &'a SharedContext,
	/// When the turn is over at the latest.
	pub(crate) deadline: Instant,
	pub(crate) cancel: &'a CancellationToken,
	/// Adds what the agent read to the turn's records.
	pub(crate) record: &'a dyn Fn(Value),
}

/// What Aidash says beside the results of a call.
#[derive(Default)]
struct News {
	notices: Vec<Value>,
	interrupt: Option<Interrupt>,
}

impl Bridge<'_> {
	/// Serve whoever connects to `socket`. A harness may start its servers again.
	pub(crate) async fn listen(&self, socket: &Socket, role: Role) -> Infallible {
		let mut clients = FuturesUnordered::new();
		loop {
			tokio::select! {
				accepted = socket.listener.accept() => match accepted {
					Ok((stream, _)) => clients.push(self.serve(stream, role)),
					// Nothing but time brings back a file descriptor.
					Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
				},
				Some(()) = clients.next() => {}
			}
		}
	}

	async fn serve(&self, stream: UnixStream, role: Role) {
		let (reader, writer) = stream.into_split();
		let call = |tool, arguments| self.call(tool, arguments);
		if let Err(error) = coordination::serve(reader, writer, role, call).await {
			eprintln!("a coordination server broke off: {error}");
		}
	}

	async fn call(&self, tool: String, mut arguments: Map<String, Value>) -> Answer {
		// Some models write null for what they leave out.
		arguments.retain(|_, value| !value.is_null());
		let mut news = News::default();
		let (Ok(result) | Err(result)) = match &*tool {
			"file_search" => Ok(self.search(&arguments, &mut news).await),
			"file_import" => self.import(&arguments, &mut news).await,
			"file_read" => self.read(&arguments, &mut news).await,
			"artifact_publish" => self.publish(arguments, &mut news).await,
			_ => Ok(self.ask(&tool, &arguments, &mut news).await),
		};
		let mut notices = news.notices.iter();
		if notices.any(|notice| notice["kind"]["kind"] == "goal_revised")
			&& let Err(failure) = self.show_new_goal().await
		{
			let message = format!("/context/goal.json still has the earlier Goal: {failure}");
			let kind = json!({"kind": "goal_not_refreshed", "message": message});
			news.notices.push(json!({"kind": kind}));
		}
		Answer {
			result,
			notices: news.notices,
			interrupt: news.interrupt,
		}
	}

	/// Send one call to Aidash and return its result.
	async fn ask(&self, tool: &str, arguments: &impl Serialize, news: &mut News) -> Value {
		#[derive(Serialize)]
		struct Call<'a, A> {
			/// Stays the same when the request is repeated.
			call_id: String,
			name: &'a str,
			arguments: &'a A,
		}
		if self.cancel.is_cancelled() {
			return rejected("TURN_ENDING", "This turn is ending");
		}
		let call = Call {
			call_id: Uuid::new_v4().to_string(),
			name: tool,
			arguments,
		};
		let call = serde_json::to_string(&call).expect("a tool call is JSON");
		let patience = Patience::until(self.deadline, Duration::MAX).outage(OUTAGE);
		let answered = self.control.post("tools", call, patience).await;
		let answer =
			answered.and_then(|body| serde_json::from_slice(&body).map_err(Failure::Unreadable));
		match answer {
			Ok(Answer {
				result,
				notices,
				interrupt,
			}) => {
				news.notices.extend(notices);
				if let Some(interrupt) = interrupt {
					self.interrupt(interrupt, news);
				}
				result
			}
			Err(failure) => match failure.refusal() {
				Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
					self.interrupt(Interrupt::AccessLost, news);
					rejected("ACCESS_LOST", "This Run lost its access to the Task")
				}
				Some(_) => rejected("REQUEST_REFUSED", failure),
				None => json!({"status": "uncertain", "error": {
					"code": "NO_ANSWER",
					"message": format!("{failure}, so the call may have taken effect."),
					"may_have_run": true,
					"same_call": "unknown",
				}}),
			},
		}
	}

	fn interrupt(&self, interrupt: Interrupt, news: &mut News) {
		self.cancel.cancel();
		news.interrupt = Some(interrupt);
	}

	/// Replace the Goal and the indexes in `/context` by the current ones.
	async fn show_new_goal(&self) -> Result<(), Failure> {
		#[derive(Default, Deserialize)]
		#[serde(default)]
		struct Manifest {
			context_index: ContextIndex,
		}
		let patience = Patience::until(Instant::now() + REFRESH_LIMIT, REFRESH_LIMIT);
		let manifest: Option<Manifest> = self.control.get("manifest", patience).await?;
		if let Some(manifest) = manifest {
			manifest.context_index.write(self.shared)?;
		}
		Ok(())
	}

	/// List the versions, and keep the lists in `/context`.
	async fn search(&self, arguments: &Map<String, Value>, news: &mut News) -> Value {
		let result = self.ask("file_search", arguments, news).await;
		for (document, name) in [
			(Document::Files, "files"),
			(Document::Artifacts, "artifacts"),
		] {
			if let Some(list) = result["data"].get(name)
				&& let Err(error) = self.shared.write(document, list)
			{
				eprintln!("could not write the {name} index: {error}");
			}
		}
		result
	}

	/// Copy a version into the Pod.
	async fn import(
		&self,
		arguments: &Map<String, Value>,
		news: &mut News,
	) -> Result<Value, Value> {
		let version = Version::named(arguments)?;
		let wanted = arguments.get("path").map(text).transpose()?;
		let mut page = self.page(&version, 0, news).await?;
		let name = version.copy_name(&page);
		let destination = wanted.map_or(version.destination(&name), Destination::Work);
		let mut import = self
			.shared
			.import(destination, page.total)
			.map_err(unusable)?;
		loop {
			import.write(&page.bytes).map_err(unusable)?;
			if import.bytes() >= page.total {
				break;
			}
			page = self.page(&version, import.bytes(), news).await?;
		}
		if page.data["sha256"]
			.as_str()
			.is_some_and(|sha256| sha256 != import.sha256())
		{
			return Err(damaged());
		}
		let copy = import.finish().map_err(unusable)?;
		self.count("file_import", &version, Some(&copy.path), copy.bytes);
		Ok(done(json!({
			"path": copy.path,
			"bytes": copy.bytes,
			"sha256": copy.sha256,
			"source_bytes_read": copy.bytes,
		})))
	}

	/// The part of a version that begins at `offset`.
	async fn page(&self, version: &Version, offset: u64, news: &mut News) -> Result<Page, Value> {
		let arguments = json!({
			version.key: version.id.to_string(),
			"version": version.number,
			"offset": offset,
			"max_bytes": PAGE_BYTES,
		});
		let page = Page::take(self.ask("file_import", &arguments, news).await)?;
		let goes_on = !page.bytes.is_empty() || page.total == offset;
		if page.data["offset"] == offset && goes_on {
			Ok(page)
		} else {
			Err(damaged())
		}
	}

	/// Read a part of a file in the Pod or of a version in Aidash.
	async fn read(&self, arguments: &Map<String, Value>, news: &mut News) -> Result<Value, Value> {
		if let Some(path) = arguments.get("path") {
			if arguments.contains_key("file_id") || arguments.contains_key("artifact_id") {
				return Err(invalid("Give a path or an id, not both"));
			}
			let number = |name: &str| arguments.get(name).and_then(Value::as_u64);
			let offset = number("offset").unwrap_or_default();
			let limit = number("max_bytes").unwrap_or(READ_BYTES);
			let file = self.shared.open(text(path)?).map_err(unusable)?;
			return read_part(file, offset, limit).map(done).map_err(unusable);
		}
		let version = Version::named(arguments)?;
		let mut page = Page::take(self.ask("file_read", arguments, news).await)?;
		let bytes = page.bytes.len() as u64;
		let path = (bytes == page.total)
			.then(|| self.keep(&version, &page).ok())
			.flatten();
		self.count("file_read", &version, path.as_deref(), bytes);
		if let Some(path) = path {
			page.data["path"] = json!(path);
		}
		page.data["source_bytes_read"] = json!(bytes);
		Ok(done(page.data))
	}

	/// Put a version that came in one piece into `/context`.
	fn keep(&self, version: &Version, page: &Page) -> io::Result<PathBuf> {
		let name = version.copy_name(page);
		let mut import = self.shared.import(version.destination(&name), page.total)?;
		import.write(&page.bytes)?;
		import.finish().map(|copy| copy.path)
	}

	/// Record what the agent read from the Task's sources.
	fn count(&self, tool: &str, version: &Version, path: Option<&Path>, bytes: u64) {
		(self.record)(json!({
			"tool": tool,
			version.key: version.id.to_string(),
			"version": version.number,
			"path": path,
			"source_bytes_read": bytes,
		}));
	}

	/// Publish what the agent wrote, or a file from its Scratch Space.
	async fn publish(
		&self,
		mut arguments: Map<String, Value>,
		news: &mut News,
	) -> Result<Value, Value> {
		if let Some(path) = arguments.remove("path") {
			if arguments.contains_key("content") || arguments.contains_key("content_base64") {
				return Err(invalid("Give a path or the content, not both"));
			}
			let file = self.shared.open_scratch(text(&path)?);
			let content = file.and_then(encode).map_err(unusable)?;
			arguments.insert("content_base64".to_owned(), content.into());
		}
		Ok(self.ask("artifact_publish", &arguments, news).await)
	}
}

/// One version of a Workspace File or an Artifact.
struct Version {
	/// The argument that has the id.
	key: &'static str,
	id: Uuid,
	number: u64,
}

impl Version {
	fn named(arguments: &Map<String, Value>) -> Result<Self, Value> {
		let given = |key: &'static str| Some((key, arguments.get(key)?));
		let (key, id) = match (given("file_id"), given("artifact_id")) {
			(Some(one), None) | (None, Some(one)) => one,
			_ => return Err(invalid("Give a file_id or an artifact_id")),
		};
		let id = id.as_str().and_then(|id| id.parse().ok());
		let number = arguments.get("version").and_then(Value::as_u64);
		match (id, number) {
			(Some(id), Some(number)) => Ok(Self { key, id, number }),
			_ => Err(invalid(format!(
				"Take the {key} and its version from file_search"
			))),
		}
	}

	fn copy_name(&self, page: &Page) -> String {
		let title = page.data["name"].as_str().unwrap_or_default();
		copy_name(self.id, self.number, title)
	}

	fn destination<'a>(&self, name: &'a str) -> Destination<'a> {
		if self.key == "file_id" {
			Destination::Files(name)
		} else {
			Destination::Artifacts(name)
		}
	}
}

/// A part of a version, with what Aidash says about it.
struct Page {
	data: Value,
	bytes: Vec<u8>,
	/// The size of the whole version.
	total: u64,
}

impl Page {
	/// The page in a result, or the result itself if the call is not done.
	fn take(mut result: Value) -> Result<Self, Value> {
		if result["status"] != "done" {
			return Err(result);
		}
		let data = result["data"].take();
		let bytes = match (&data["content"], &data["content_base64"]) {
			(Value::String(text), Value::Null) => Some(text.clone().into_bytes()),
			(Value::Null, Value::String(encoded)) => STANDARD.decode(encoded).ok(),
			_ => None,
		};
		match (bytes, data["total_bytes"].as_u64()) {
			(Some(bytes), Some(total)) => Ok(Self { data, bytes, total }),
			_ => Err(damaged()),
		}
	}
}

fn text(value: &Value) -> Result<&str, Value> {
	value
		.as_str()
		.ok_or_else(|| invalid("The path must be text"))
}

/// Text ends at a whole character, and what is no text comes as base64.
fn read_part(mut file: File, offset: u64, limit: u64) -> io::Result<Value> {
	/// The longest character, so that every part has at least one.
	const CHARACTER: u64 = 4;
	let total = file.metadata()?.len();
	let offset = offset.min(total);
	file.seek(SeekFrom::Start(offset))?;
	let mut bytes = Vec::new();
	file.take(limit.clamp(CHARACTER, MAX_READ_BYTES))
		.read_to_end(&mut bytes)?;
	let end = |length: usize| offset + length as u64;
	let whole = match str::from_utf8(&bytes) {
		Ok(_) => Some(bytes.len()),
		Err(error) if error.error_len().is_none() && end(bytes.len()) < total => {
			Some(error.valid_up_to())
		}
		Err(_) => None,
	};
	let mut part = match whole {
		Some(length) => {
			bytes.truncate(length);
			json!({"content": str::from_utf8(&bytes).map_err(io::Error::other)?})
		}
		None => json!({"content_base64": STANDARD.encode(&bytes)}),
	};
	let next = end(bytes.len());
	part["total_bytes"] = json!(total);
	part["offset"] = json!(offset);
	part["next_offset"] = json!((next < total).then_some(next));
	Ok(part)
}

fn encode(file: File) -> io::Result<String> {
	let mut bytes = Vec::new();
	file.take(MAX_PUBLISHED_BYTES + 1).read_to_end(&mut bytes)?;
	if bytes.len() as u64 > MAX_PUBLISHED_BYTES {
		let reason = "an Artifact version has at most 64 MiB";
		return Err(io::Error::new(ErrorKind::FileTooLarge, reason));
	}
	Ok(STANDARD.encode(bytes))
}

fn done(data: Value) -> Value {
	json!({"status": "done", "data": data})
}

/// A call that did nothing.
fn rejected(code: &str, message: impl Display) -> Value {
	json!({"status": "rejected", "error": {
		"code": code,
		"message": format!("{message}."),
		"same_call": "fails_again",
	}})
}

fn invalid(message: impl Display) -> Value {
	rejected("INVALID_ARGUMENTS", message)
}

/// Why a file in the Pod cannot be used.
fn unusable(error: io::Error) -> Value {
	match error.kind() {
		ErrorKind::NotFound => rejected("FILE_MISSING", "There is no such file"),
		_ if error.raw_os_error().is_some() => {
			let hint = "The path must lead to a regular file without symbolic links";
			rejected("FILE_UNUSABLE", format!("{hint}: {error}"))
		}
		_ => rejected("FILE_UNUSABLE", error),
	}
}

/// The parts Aidash sent do not make the version.
fn damaged() -> Value {
	json!({"status": "failed", "error": {
		"code": "DAMAGED_COPY",
		"message": "The version did not arrive whole.",
		"may_have_run": true,
		"same_call": "may_succeed",
	}})
}

/// `aidash-acp mcp-bridge`, an MCP server on stdio.
pub(crate) async fn run() -> Result<(), Box<dyn Error>> {
	match env::var_os(SOCKET_VARIABLE) {
		Some(socket) => Ok(carry(BlockingStream::connect(socket)?)?),
		None => serve_alone().await,
	}
}

/// Carry stdio to and from the control process until either side ends.
fn carry(mut answers: BlockingStream) -> io::Result<()> {
	let mut requests = answers.try_clone()?;
	thread::spawn(move || {
		let _ = relay(&mut io::stdin().lock(), &mut requests);
		// The answers to earlier requests still come.
		let _ = requests.shutdown(Shutdown::Write);
	});
	relay(&mut answers, &mut io::stdout().lock())?;
	Ok(())
}

/// Copy by reading and writing. Where `io::copy` knows both types, it lets Linux
/// `splice` a socket into a pipe. The kernel then holds the pipe's lock until the
/// socket has data, and a harness that looks into the pipe cannot even be killed.
fn relay(from: &mut dyn Read, to: &mut dyn Write) -> io::Result<u64> {
	io::copy(from, to)
}

/// Serve without a control process, with the job's token in the environment.
async fn serve_alone() -> Result<(), Box<dyn Error>> {
	let control = ControlClient::from_env()?;
	let Directories {
		context,
		work,
		temp,
		..
	} = Directories::from_env()?;
	let role = match env::var("AIDASH_ACP_ROLE_KIND") {
		Ok(role) => serde_json::from_value(role.into())?,
		Err(_) => Role::default(),
	};
	let bridge = Bridge {
		control: &control,
		shared: &SharedContext::create(context, work, temp)?,
		deadline: Instant::now() + Duration::from_secs(24 * 60 * 60),
		cancel: &CancellationToken::new(),
		record: &|_| {},
	};
	let call = |tool, arguments| bridge.call(tool, arguments);
	coordination::serve(tokio::io::stdin(), tokio::io::stdout(), role, call).await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn part(content: &[u8], offset: u64, limit: u64) -> Value {
		let mut file = tempfile::tempfile().unwrap();
		io::Write::write_all(&mut file, content).unwrap();
		read_part(file, offset, limit).unwrap()
	}

	#[test]
	fn the_parts_of_a_text_join_at_whole_characters() {
		let text = "aé漢字🦀".repeat(3);
		let mut joined = String::new();
		let mut offset = 0;
		loop {
			let part = part(text.as_bytes(), offset, 5);
			assert_eq!(part["offset"], offset);
			assert_eq!(part["total_bytes"], text.len());
			joined += part["content"].as_str().unwrap();
			match part["next_offset"].as_u64() {
				Some(next) => offset = next,
				None => break,
			}
		}
		assert_eq!(joined, text);
	}

	#[test]
	fn a_part_that_is_no_text_comes_as_base64() {
		for (content, offset) in [(&b"\xff\xfe\x00binary"[..], 0), ("漢字".as_bytes(), 1)] {
			let part = part(content, offset, 1 << 20);
			let encoded = part["content_base64"].as_str().unwrap();
			assert_eq!(
				STANDARD.decode(encoded).unwrap(),
				content[offset as usize..]
			);
			assert_eq!(part.get("content"), None);
			assert_eq!(part["next_offset"], Value::Null);
		}
		// A character that the end of the file cuts is no text either.
		assert!(part(&"漢".as_bytes()[..2], 0, 4)["content_base64"].is_string());
	}

	#[test]
	fn a_part_has_a_character_however_little_is_asked_for_and_no_more_than_the_limit() {
		assert_eq!(part("🦀🦀".as_bytes(), 0, 0)["content"], "🦀");
		let large = vec![b'a'; 3 << 20];
		let part_of_large = part(&large, 0, u64::MAX);
		assert_eq!(part_of_large["next_offset"], MAX_READ_BYTES);
		let behind = part(b"abc", 9, 4);
		assert_eq!(behind["content"], "");
		assert_eq!(behind["offset"], 3);
	}
}
