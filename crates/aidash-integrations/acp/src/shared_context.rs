//! The Shared Task Context as files in an External Agent's Pod (ADR 0291).
//! `/context` holds the Goal, the indexes, the versions the agent imported and
//! its Plugins. The control process writes there and the agent reads.

use std::{
	fs::{self, DirBuilder, File, Permissions},
	io::{self, Write},
	os::unix::fs::{DirBuilderExt, PermissionsExt},
	path::{Component, Path, PathBuf},
	sync::Mutex,
};

use aidash_runner_protocol::job::valid_path;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::beneath::Entry;

mod staging;
pub(crate) use staging::IN_DIRECTORY;
pub use staging::{
	BridgeCommand, PackageFile, Plugin, SOCKET_VARIABLE, STAGED_MARKER, Skill, Staged, StagedSkill,
	StagingError, cleanup_staged, cleanup_staged_checked, cleanup_staged_with_manifest,
};

/// Files on their way into `/context`.
const INCOMING: &str = ".incoming";

/// What the imports in `/context` may hold together. Kubernetes evicts a Pod
/// whose volume outgrows its limit, so an import is refused before that.
const MAX_IMPORTED_BYTES: u64 = 512 << 20;

/// What `/context` says about the Task itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Document {
	Goal,
	Files,
	Artifacts,
}

impl Document {
	fn parts(self) -> (&'static str, &'static str) {
		match self {
			Self::Goal => ("goal", "goal.json"),
			Self::Files => ("files", "files-index.json"),
			Self::Artifacts => ("artifacts", "artifacts-index.json"),
		}
	}
}

/// Where an imported version goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination<'a> {
	/// Read-only in `/context/files`, under this name.
	Files(&'a str),
	/// Read-only in `/context/artifacts`, under this name.
	Artifacts(&'a str),
	/// An editable copy at this path below `/work`.
	Work(&'a str),
}

/// The directories one agent works in.
pub struct SharedContext {
	context: PathBuf,
	work: PathBuf,
	temp: PathBuf,
	/// Optional private staging directory (`0o700`, guest-inaccessible) on the same mount as
	/// `stage_work` (defaulting to `work`), used to construct Skills atomically before publishing
	/// into `work` via `renameat2(NOREPLACE)` (ADR 0295 H-R5-02).
	stage_root: Option<PathBuf>,
	stage_work: Option<PathBuf>,
	/// Optional forwarder executable path (`aidash-acp`) used in `delegated_sandbox` turns
	/// to rewrite Plugin `hooks.json` command hooks via `forward-exec` (ADR 0298).
	hook_forwarder: Option<PathBuf>,
	/// Held while a read-only directory is open for a change.
	changing: Mutex<()>,
}

impl SharedContext {
	/// Take over `/context`.
	pub fn create(context: PathBuf, work: PathBuf, temp: PathBuf) -> io::Result<Self> {
		for (name, mode) in [
			(INCOMING, 0o700),
			("plugins", 0o755),
			("files", 0o555),
			("artifacts", 0o555),
		] {
			let directory = context.join(name);
			DirBuilder::new()
				.mode(mode)
				.recursive(true)
				.create(directory)?;
		}
		Ok(Self {
			context,
			work,
			temp,
			stage_root: None,
			stage_work: None,
			hook_forwarder: None,
			changing: Mutex::default(),
		})
	}

	/// Configure a guest-inaccessible same-filesystem staging directory and optional same-mount
	/// work root so Skills are built outside guest reach before atomic `NOREPLACE` publish
	/// (ADR 0295 H-R5-02).
	pub fn with_stage_root(mut self, stage_root: PathBuf, stage_work: Option<PathBuf>) -> Self {
		self.stage_root = Some(stage_root);
		self.stage_work = stage_work;
		self
	}

	/// Configure the `aidash-acp` forwarder binary used in `delegated_sandbox` turns to wrap
	/// command hooks inside staged Plugins via `forward-exec` (ADR 0298).
	pub fn with_hook_forwarder(mut self, forwarder: PathBuf) -> Self {
		self.hook_forwarder = Some(forwarder);
		self
	}

	/// Replace a document. Others wrote its content, so it carries the marks of a
	/// tool's answer.
	pub fn write(&self, document: Document, content: &Value) -> io::Result<()> {
		let (name, file) = document.parts();
		let envelope = json!({
			"source": "task",
			"provenance": {"document": name},
			"trust": "data",
			"content": content,
		});
		let mut import = self.receive(Entry::find(&self.context, file, false)?)?;
		import.write(serde_json::to_string_pretty(&envelope)?.as_bytes())?;
		import.finish().map(drop)
	}

	/// Open a file the agent named in one of its directories. A relative path
	/// starts at `/work`.
	pub fn open(&self, path: &str) -> io::Result<File> {
		let readable = [&self.work, &self.temp, &self.context];
		let (root, rest) = readable
			.into_iter()
			.find_map(|root| Some((root, below(root, path)?)))
			.ok_or_else(|| refused("the path is outside /work, /tmp and /context"))?;
		Entry::find(root, &rest, false)?.open()
	}

	/// Open a file of the agent's private Scratch Space.
	pub fn open_scratch(&self, path: &str) -> io::Result<File> {
		Entry::find(&self.work, &self.scratch(path)?, false)?.open()
	}

	fn scratch(&self, path: &str) -> io::Result<String> {
		below(&self.work, path).ok_or_else(|| refused("the path is outside /work"))
	}

	/// Begin the copy of a version that has `size` bytes.
	pub fn import(&self, destination: Destination<'_>, size: u64) -> io::Result<Import<'_>> {
		let (directory, name) = match destination {
			Destination::Files(name) => ("files", name),
			Destination::Artifacts(name) => ("artifacts", name),
			Destination::Work(path) => {
				let path = self.scratch(path)?;
				let target = Entry::find(&self.work, &path, true)?;
				let partial = target.beside(format!(".{}.partial", Uuid::new_v4()))?;
				let mut import = Import::new(self, partial, target, self.work.join(path))?;
				import.expect(size)?;
				return Ok(import);
			}
		};
		if self.imported()?.saturating_add(size) > MAX_IMPORTED_BYTES {
			let reason = "/context has no room for it. Give a path to import it into /work, or \
				read a part of it with file_read";
			return Err(io::Error::new(io::ErrorKind::StorageFull, reason));
		}
		let directory = self.context.join(directory);
		let mut import = self.receive(Entry::find(&directory, name, false)?)?;
		import.expect(size)?;
		import.path = directory.join(name);
		import.closed = Some(directory);
		Ok(import)
	}

	/// The bytes of the imports, with the full size of those still arriving.
	fn imported(&self) -> io::Result<u64> {
		let mut bytes = 0;
		for directory in ["files", "artifacts", INCOMING] {
			for entry in fs::read_dir(self.context.join(directory))? {
				bytes += entry?.metadata().map_or(0, |found| found.len());
			}
		}
		Ok(bytes)
	}

	/// Begin a read-only file in `/context`.
	fn receive(&self, target: Entry) -> io::Result<Import<'_>> {
		let name = Uuid::new_v4().to_string();
		let partial = Entry::find(&self.context.join(INCOMING), &name, false)?;
		let import = Import::new(self, partial, target, PathBuf::new())?;
		import.file.set_permissions(Permissions::from_mode(0o444))?;
		Ok(import)
	}
}

/// A version on its way into the Pod. Dropped before [`finish`](Self::finish),
/// it leaves nothing behind.
pub struct Import<'a> {
	owner: &'a SharedContext,
	partial: Entry,
	target: Entry,
	path: PathBuf,
	/// The target's directory, if it is closed to changes.
	closed: Option<PathBuf>,
	file: File,
	size: Option<u64>,
	hash: Sha256,
	bytes: u64,
	finished: bool,
}

/// A version that arrived.
#[derive(Debug, PartialEq, Eq)]
pub struct Imported {
	pub path: PathBuf,
	pub bytes: u64,
	pub sha256: String,
}

impl<'a> Import<'a> {
	fn new(
		owner: &'a SharedContext,
		partial: Entry,
		target: Entry,
		path: PathBuf,
	) -> io::Result<Self> {
		let file = partial.create()?;
		Ok(Self {
			owner,
			partial,
			target,
			path,
			closed: None,
			file,
			size: None,
			hash: Sha256::new(),
			bytes: 0,
			finished: false,
		})
	}

	/// Give the file its final size at once, for [`SharedContext::imported`].
	fn expect(&mut self, size: u64) -> io::Result<()> {
		self.size = Some(size);
		self.file.set_len(size)
	}

	pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
		self.file.write_all(bytes)?;
		self.hash.update(bytes);
		self.bytes += bytes.len() as u64;
		Ok(())
	}

	pub fn bytes(&self) -> u64 {
		self.bytes
	}

	pub fn sha256(&self) -> String {
		format!("{:x}", self.hash.clone().finalize())
	}

	/// Put the copy in its place, over an earlier one.
	pub fn finish(mut self) -> io::Result<Imported> {
		if self.size.is_some_and(|size| size != self.bytes) {
			let reason = "the copy does not have the size of the version";
			return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
		}
		if let Some(directory) = &self.closed {
			let _changing = self.owner.changing.lock().expect("Shared Task Context");
			fs::set_permissions(directory, Permissions::from_mode(0o755))?;
			let renamed = self.partial.rename(&self.target);
			fs::set_permissions(directory, Permissions::from_mode(0o555))?;
			renamed?;
		} else {
			self.partial.rename(&self.target)?;
		}
		self.finished = true;
		Ok(Imported {
			path: std::mem::take(&mut self.path),
			bytes: self.bytes,
			sha256: self.sha256(),
		})
	}
}

impl Drop for Import<'_> {
	fn drop(&mut self) {
		if !self.finished {
			let _ = self.partial.remove();
		}
	}
}

fn refused(reason: &str) -> io::Error {
	io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

/// `path` relative to `root`, or `None` if it is not below it.
fn below(root: &Path, path: &str) -> Option<String> {
	let path = Path::new(path);
	let path = if path.is_absolute() {
		path.strip_prefix(root).ok()?
	} else {
		path
	};
	let mut parts = Vec::new();
	for part in path.components() {
		match part {
			Component::Normal(part) => parts.push(part.to_str()?),
			Component::CurDir => {}
			_ => return None,
		}
	}
	Some(parts.join("/")).filter(|path| valid_path(path))
}

/// The name of a copy in `/context`: `<id>_v<version>_<name>`, with the last part
/// of the path or title the version has in Aidash.
pub fn copy_name(id: Uuid, version: u64, title: &str) -> String {
	/// With the id and the version, a file name has at most 255 bytes.
	const MAX_BYTES: usize = 180;
	let last = title.rsplit(['/', '\\']).next().unwrap_or_default();
	let name: String = last
		.chars()
		.map(|c| if c.is_control() { '_' } else { c })
		.collect();
	// Cut the front, because the end is the extension.
	let start = name.ceil_char_boundary(name.len().saturating_sub(MAX_BYTES));
	match &name[start..] {
		"" => format!("{id}_v{version}"),
		name => format!("{id}_v{version}_{name}"),
	}
}

#[cfg(test)]
mod tests;
