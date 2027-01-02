//! The Skills, Plugins and MCP servers of one agent, put where the pinned
//! harnesses look for them.

use std::{
	collections::{BTreeMap, HashSet},
	fs::{self, DirBuilder, File, Permissions},
	io::{self, Read, Write},
	os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
	path::{Component, Path, PathBuf},
};

use aidash_runner_protocol::job::valid_path;
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::{
	fs::{AtFlags, FileType, Mode, OFlags, RenameFlags},
	io::Errno,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::SharedContext;
use crate::{
	EnvVariable, HttpHeader, McpServer, McpServerHttp, McpServerSse, McpServerStdio, SkippedServer,
	coordination::{self, Role},
	process::SYSTEM_PATH,
};

/// Names the socket on which `aidash-acp mcp-bridge` reaches the control process.
pub const SOCKET_VARIABLE: &str = "AIDASH_ACP_BRIDGE_SOCKET";

/// Codex and Antigravity read the first, Claude Code the second.
const SKILL_ROOTS: [&str; 2] = [".agents", ".claude"];
const SKILL_FILE: &str = "SKILL.md";
/// Regular marker file written inside each Aidash-staged Skill directory with the random
/// staging `owner` token so neither cleanup nor checkpoint exclusion ever touches a
/// user-owned directory at the same path (ADR 0295 H-R3-03).
pub const STAGED_MARKER: &str = ".aidash-staged";
/// Where `${PLUGIN_DATA}` lives in the Scratch Space, as for a native Agent.
const PLUGIN_DATA: &str = ".aidash/plugin-data";

const PLUGIN_JSON: &str = include_str!("../../assets/aidash-shared-context/plugin.json");
const MCP_JSON: &str = include_str!("../../assets/aidash-shared-context/mcp.json");
const PARTICIPANT_SKILL: &str =
	include_str!("../../assets/aidash-shared-context/skills/shared-task-coordination/SKILL.md");
const JUDGE_SKILL: &str = include_str!("../../assets/goal-judge/SKILL.md");

/// Starts a server in the directory `$1`. The directory and the command are
/// arguments, so the shell reads no text of a Plugin.
pub(crate) const IN_DIRECTORY: &str = r#"mkdir -p "$1" && cd "$1" || exit 127; shift; exec "$@""#;

/// One file of a Skill or Plugin, as the Tenant Registry keeps it.
#[derive(Debug, Clone, Deserialize)]
pub struct PackageFile {
	pub path: String,
	pub content: String,
	#[serde(default)]
	pub encoding: Option<Encoding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
	Utf8,
	Base64,
}

impl PackageFile {
	fn bytes(&self) -> Result<Vec<u8>, StagingError> {
		match self.encoding {
			Some(Encoding::Base64) => STANDARD
				.decode(&self.content)
				.map_err(|_| StagingError::Content(self.path.clone())),
			_ => Ok(self.content.clone().into_bytes()),
		}
	}
}

/// A pinned Skill of the Tenant Registry.
#[derive(Debug, Clone, Deserialize)]
pub struct Skill {
	pub slug: String,
	#[serde(default)]
	pub description: String,
	/// The text of `SKILL.md`, with or without its frontmatter.
	pub instructions: String,
	/// The other files, relative to the Skill's directory.
	#[serde(default)]
	pub files: Vec<PackageFile>,
}

/// An enabled Agent Plugin of the Tenant Registry.
#[derive(Debug, Clone, Deserialize)]
pub struct Plugin {
	pub name: String,
	pub files: Vec<PackageFile>,
	/// Authoritative list of validated Skill directory names selected by Domain
	/// (`LoadedPlugin::skills`). When present, ACP stages ONLY these directories and never
	/// re-extracts invalid/skipped Skills (ADR 0295 M-R5-05).
	#[serde(default)]
	pub skill_directories: Option<Vec<String>>,
}

/// How a harness starts the built-in coordination server.
#[derive(Debug, Clone, Copy)]
pub struct BridgeCommand<'a> {
	pub program: &'a Path,
	pub socket: &'a Path,
}

/// Identity of one staged Skill directory under `/work` (ADR 0295 H-R3-03, M-R5-02, L-R5-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSkill {
	pub path: PathBuf,
	pub dev: Option<u64>,
	pub ino: Option<u64>,
	/// Original Skill path before moving to a tombstone, preserved so a displaced user
	/// directory can always be restored without losing its original path (M-R5-02).
	pub origin: Option<PathBuf>,
	/// True only during the final unlink-marker -> rmdir phase of an owned tombstone, so a
	/// crash between those two syscalls still recovers the empty tombstone by `(dev, ino)`
	/// (L-R5-01).
	pub removing_empty: bool,
}

/// What the agent got.
#[derive(Debug, Default)]
pub struct Staged {
	pub mcp_servers: Vec<McpServer>,
	pub skipped_servers: Vec<SkippedServer>,
	/// Random per-staging ownership token recorded inside each staged Skill's `.aidash-staged`.
	pub owner: String,
	/// The Skill directories, relative to `/work`. Every turn writes them anew.
	pub skills: Vec<PathBuf>,
	/// Ownership-checked Skill entries (`path`, `dev`, `ino`) created by this staging run.
	pub skill_entries: Vec<StagedSkill>,
	/// Parent directories (relative to `/work`) that did not exist before staging and
	/// should be removed if still empty once staged skills are cleaned up.
	pub created_dirs: Vec<PathBuf>,
}

/// Remove staged Skill directories and any newly created parent directories that remain
/// empty, without touching user-owned files or directories.
pub fn cleanup_staged(work: &Path, staged: &Staged) {
	let _ = cleanup_staged_checked(
		work,
		&staged.owner,
		&staged.skill_entries,
		&staged.created_dirs,
	);
}

fn dir_is_empty(path: &Path) -> bool {
	fs::read_dir(path)
		.ok()
		.and_then(|mut it| it.next())
		.is_none()
}

fn open_dir_no_follow(work: &Path, relative: &Path) -> io::Result<Option<File>> {
	let mut dir = rustix::fs::open(
		work,
		OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
		Mode::empty(),
	)
	.map(File::from)
	.map_err(io::Error::from)?;
	for component in relative.components() {
		let Component::Normal(name) = component else {
			return Ok(None);
		};
		match rustix::fs::openat(
			&dir,
			name,
			OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
			Mode::empty(),
		) {
			Ok(fd) => dir = File::from(fd),
			Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
			Err(err) => return Err(io::Error::from(err)),
		}
	}
	Ok(Some(dir))
}

fn dir_fd_is_empty(dir: &File) -> io::Result<bool> {
	let dup = rustix::fs::openat(
		dir,
		".",
		OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
		Mode::empty(),
	)
	.map(File::from)
	.map_err(io::Error::from)?;
	for entry in rustix::fs::Dir::read_from(&dup).map_err(io::Error::from)? {
		let entry = entry.map_err(io::Error::from)?;
		let name = entry.file_name().to_bytes();
		if name != b"." && name != b".." {
			return Ok(false);
		}
	}
	Ok(true)
}

fn write_staged_marker_at(dir: &File, owner: &str) -> io::Result<(u64, u64)> {
	let meta = dir.metadata()?;
	let mut file = rustix::fs::openat(
		dir,
		STAGED_MARKER,
		OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
		Mode::from_raw_mode(0o444),
	)
	.map(File::from)
	.map_err(io::Error::from)?;
	file.write_all(owner.as_bytes())?;
	Ok((meta.dev(), meta.ino()))
}

fn is_tombstone_name(path: &Path) -> bool {
	path.file_name()
		.and_then(|n| n.to_str())
		.is_some_and(|n| n.starts_with(".aidash-removing-") || n.starts_with(".aidash-stage-"))
}

/// Fixed-length tombstone path (at most 50 bytes for the filename) so long Skill slugs can
/// never push tombstone paths past `valid_path`'s 255-byte component limit (ADR 0295 M-R5-05).
fn tombstone_path_for(relative: &Path, owner: &str) -> Option<PathBuf> {
	let parent = relative.parent()?;
	let slug = relative.file_name()?.to_str()?;
	let short_owner: String = owner
		.chars()
		.filter(|c| c.is_ascii_alphanumeric())
		.take(16)
		.collect();
	let hash = format!("{:x}", Sha256::digest(slug.as_bytes()));
	let candidate = parent.join(format!(".aidash-removing-{short_owner}-{}", &hash[..16]));
	candidate
		.to_str()
		.is_some_and(valid_path)
		.then_some(candidate)
}

fn rename_noreplace_in_parent(work: &Path, from_rel: &Path, to_rel: &Path) -> io::Result<()> {
	let from_parent = from_rel.parent().unwrap_or_else(|| Path::new(""));
	let to_parent = to_rel.parent().unwrap_or_else(|| Path::new(""));
	let from_name = from_rel
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing source filename"))?;
	let to_name = to_rel
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target filename"))?;
	let Some(old_dir) = open_dir_no_follow(work, from_parent)? else {
		return Err(io::Error::from(io::ErrorKind::NotFound));
	};
	let Some(new_dir) = open_dir_no_follow(work, to_parent)? else {
		return Err(io::Error::from(io::ErrorKind::NotFound));
	};
	rustix::fs::renameat_with(
		&old_dir,
		from_name,
		&new_dir,
		to_name,
		RenameFlags::NOREPLACE,
	)
	.map_err(io::Error::from)
}

fn check_open_dir_ownership(dir: &File, entry: &StagedSkill, owner: &str) -> io::Result<bool> {
	let meta = dir.metadata()?;
	if !meta.is_dir() {
		return Ok(false);
	}
	if let Some(dev) = entry.dev
		&& meta.dev() != dev
	{
		return Ok(false);
	}
	if let Some(ino) = entry.ino
		&& meta.ino() != ino
	{
		return Ok(false);
	}
	// M-R5-07: Always open `.aidash-staged` with `O_NONBLOCK` so a crafted FIFO never blocks
	// cleanup, checkpointing, or Pod suspension before `is_file()` rejects it.
	let file = match rustix::fs::openat(
		dir,
		STAGED_MARKER,
		OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
		Mode::empty(),
	) {
		Ok(fd) => File::from(fd),
		Err(Errno::NOENT | Errno::LOOP | Errno::ISDIR | Errno::NOTDIR | Errno::NXIO) => {
			return Ok(false);
		}
		Err(err) => return Err(io::Error::from(err)),
	};
	let marker_meta = file.metadata()?;
	if !marker_meta.is_file() || marker_meta.len() > 256 {
		return Ok(false);
	}
	let mut buf = Vec::new();
	file.take(257).read_to_end(&mut buf)?;
	Ok(buf == owner.as_bytes())
}

fn is_owned_empty_tombstone(work: &Path, entry: &StagedSkill) -> io::Result<bool> {
	if !entry.removing_empty || !is_tombstone_name(&entry.path) {
		return Ok(false);
	}
	let (Some(dev), Some(ino)) = (entry.dev, entry.ino) else {
		return Ok(false);
	};
	let Some(dir) = open_dir_no_follow(work, &entry.path)? else {
		return Ok(false);
	};
	let meta = dir.metadata()?;
	if !meta.is_dir() || meta.dev() != dev || meta.ino() != ino {
		return Ok(false);
	}
	dir_fd_is_empty(&dir)
}

/// Verify that `entry` under `work` is still the exact Aidash-staged directory created by
/// `owner` (no symlinks along path, matching `(dev, ino)` when recorded, and a regular
/// `.aidash-staged` marker file whose exact bytes match `owner`). Returns `Ok(false)` when
/// absent or replaced by a user-owned entry, and `Err(e)` when ownership cannot be checked
/// due to an I/O or permission error (ADR 0295 H-R3-03, H-R4-03, M-R5-07).
fn is_owned_staged_skill(work: &Path, entry: &StagedSkill, owner: &str) -> io::Result<bool> {
	if owner.is_empty()
		|| !entry
			.path
			.to_str()
			.is_some_and(aidash_runner_protocol::job::valid_path)
	{
		return Ok(false);
	}
	let Some(dir) = open_dir_no_follow(work, &entry.path)? else {
		return Ok(false);
	};
	check_open_dir_ownership(&dir, entry, owner)
}

/// Recursively remove every child inside an open verified directory fd using `*at(..., NOFOLLOW)`
/// syscalls, keeping `STAGED_MARKER` untouched on the root so callers can record the final
/// empty-tombstone phase before unlinking `STAGED_MARKER` (ADR 0295 H-R4-03, M-R4-03, L-R5-01).
fn remove_dir_children_except_root_marker(dir: &File, is_root: bool) -> io::Result<()> {
	let _ = rustix::fs::fchmod(dir, Mode::from_raw_mode(0o700));
	let dup = rustix::fs::openat(
		dir,
		".",
		OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
		Mode::empty(),
	)
	.map(File::from)
	.map_err(io::Error::from)?;
	let mut names = Vec::new();
	for entry in rustix::fs::Dir::read_from(&dup).map_err(io::Error::from)? {
		let entry = entry.map_err(io::Error::from)?;
		let name = entry.file_name().to_bytes();
		if name == b"." || name == b".." {
			continue;
		}
		if is_root && name == STAGED_MARKER.as_bytes() {
			continue;
		}
		names.push(entry.file_name().to_owned());
	}
	for name in names {
		let st = match rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
			Ok(st) => st,
			Err(Errno::NOENT) => continue,
			Err(err) => return Err(io::Error::from(err)),
		};
		if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
			let child = rustix::fs::openat(
				dir,
				&name,
				OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
				Mode::empty(),
			)
			.map(File::from)
			.map_err(io::Error::from)?;
			remove_dir_children_except_root_marker(&child, false)?;
			drop(child);
			rustix::fs::unlinkat(dir, &name, AtFlags::REMOVEDIR).map_err(io::Error::from)?;
		} else {
			rustix::fs::unlinkat(dir, &name, AtFlags::empty()).map_err(io::Error::from)?;
		}
	}
	Ok(())
}

fn rmdir_at_relative(work: &Path, relative: &Path) -> io::Result<()> {
	let parent_rel = relative.parent().unwrap_or_else(|| Path::new(""));
	let name = relative
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing directory filename"))?;
	let Some(parent) = open_dir_no_follow(work, parent_rel)? else {
		return Ok(());
	};
	match rustix::fs::unlinkat(&parent, name, AtFlags::REMOVEDIR) {
		Ok(()) | Err(Errno::NOENT) => Ok(()),
		Err(err) => Err(io::Error::from(err)),
	}
}

/// Remove a verified tombstone directory via dirfd ownership re-check, persisting the final
/// `removing_empty` phase with exact `(dev, ino)` BEFORE unlinking `.aidash-staged` and calling
/// `unlinkat(REMOVEDIR)` (ADR 0295 H-R4-03, M-R4-03, M-R5-01, L-R5-01).
fn remove_verified_tombstone(
	work: &Path,
	tombstone: &StagedSkill,
	owner: &str,
	mut persist_empty_phase: impl FnMut(&StagedSkill) -> io::Result<()>,
) -> io::Result<Result<bool, StagedSkill>> {
	let Some(dir) = open_dir_no_follow(work, &tombstone.path)? else {
		return Ok(Ok(true));
	};
	if !check_open_dir_ownership(&dir, tombstone, owner)? {
		return Ok(Ok(false));
	}
	let meta = dir.metadata()?;
	remove_dir_children_except_root_marker(&dir, true)?;
	let empty_entry = StagedSkill {
		path: tombstone.path.clone(),
		dev: Some(meta.dev()),
		ino: Some(meta.ino()),
		origin: None,
		removing_empty: true,
	};
	// L-R5-01 & M-R5-01: Record final empty-removal phase with exact `(dev, ino)` BEFORE
	// unlinking `.aidash-staged`; if persisting fails, abort while `.aidash-staged` is intact.
	persist_empty_phase(&empty_entry)?;
	match rustix::fs::unlinkat(&dir, STAGED_MARKER, AtFlags::empty()) {
		Ok(()) | Err(Errno::NOENT) => {}
		Err(err) => return Err(io::Error::from(err)),
	}
	drop(dir);
	match rmdir_at_relative(work, &tombstone.path) {
		Ok(()) => Ok(Ok(true)),
		Err(_) => Ok(Err(empty_entry)),
	}
}

fn path_exists_no_follow(work: &Path, relative: &Path) -> io::Result<bool> {
	let parent_rel = relative.parent().unwrap_or_else(|| Path::new(""));
	let Some(name) = relative.file_name() else {
		return Ok(false);
	};
	let Some(parent) = open_dir_no_follow(work, parent_rel)? else {
		return Ok(false);
	};
	match rustix::fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
		Ok(_) => Ok(true),
		Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
		Err(err) => Err(io::Error::from(err)),
	}
}

fn try_restore_displaced(work: &Path, tomb_rel: &Path, origin: &Path) -> Option<StagedSkill> {
	let displaced = || StagedSkill {
		path: tomb_rel.to_path_buf(),
		dev: None,
		ino: None,
		origin: Some(origin.to_path_buf()),
		removing_empty: false,
	};
	match rename_noreplace_in_parent(work, tomb_rel, origin) {
		Ok(()) => None,
		Err(e) if e.kind() == io::ErrorKind::NotFound => {
			if matches!(path_exists_no_follow(work, tomb_rel), Ok(false)) {
				None
			} else {
				Some(displaced())
			}
		}
		Err(_) => {
			// M-R5-02: Never drop a displaced user entry when restoring to `origin` fails
			// (e.g. `origin` already reused); keep the mapping in the manifest for retry.
			Some(displaced())
		}
	}
}

/// Outcome of attempting to detach and delete one staged Skill entry with full TOCTOU,
/// displaced-restore, and crash-recovery safety (ADR 0295 H-R4-03, M-R4-03, M-R5-01, M-R5-02,
/// L-R5-01).
fn detach_and_remove_skill(
	work: &Path,
	entry: &StagedSkill,
	owner: &str,
	mut persist_entry: impl FnMut(&StagedSkill) -> io::Result<()>,
) -> Option<StagedSkill> {
	if !entry
		.path
		.to_str()
		.is_some_and(aidash_runner_protocol::job::valid_path)
	{
		return None;
	}
	// M-R5-02: Displaced user directory awaiting restoration back to `origin` — NEVER delete.
	if entry.dev.is_none()
		&& entry.ino.is_none()
		&& !entry.removing_empty
		&& let Some(origin) = &entry.origin
	{
		return try_restore_displaced(work, &entry.path, origin);
	}
	// L-R5-01: Empty tombstone interrupted between unlinking `.aidash-staged` and `rmdir`.
	if entry.removing_empty && is_tombstone_name(&entry.path) {
		return match is_owned_empty_tombstone(work, entry) {
			Ok(true) => match rmdir_at_relative(work, &entry.path) {
				Ok(()) => None,
				Err(_) => Some(entry.clone()),
			},
			Ok(false) => None,
			Err(_) => Some(entry.clone()),
		};
	}
	if is_tombstone_name(&entry.path) {
		return match is_owned_staged_skill(work, entry, owner) {
			Ok(true) => match remove_verified_tombstone(work, entry, owner, &mut persist_entry) {
				Ok(Ok(true)) => None,
				Ok(Ok(false)) => entry
					.origin
					.as_deref()
					.and_then(|orig| try_restore_displaced(work, &entry.path, orig)),
				Ok(Err(empty_entry)) => Some(empty_entry),
				Err(_) => Some(entry.clone()),
			},
			Ok(false) => {
				if let Some(origin) = &entry.origin {
					return try_restore_displaced(work, &entry.path, origin);
				}
				None
			}
			Err(_) => Some(entry.clone()),
		};
	}
	match is_owned_staged_skill(work, entry, owner) {
		Ok(false) => return None,
		Err(_) => return Some(entry.clone()),
		Ok(true) => {}
	}
	let Some(tomb_rel) = tombstone_path_for(&entry.path, owner) else {
		return Some(entry.clone());
	};
	let tombstone = StagedSkill {
		path: tomb_rel.clone(),
		dev: entry.dev,
		ino: entry.ino,
		origin: Some(entry.path.clone()),
		removing_empty: false,
	};
	// M-R4-03 & M-R5-01: Persist the tombstone (with `origin`) in the manifest BEFORE rename.
	// If persisting fails, NEVER rename — keep the original entry in manifest for retry.
	if persist_entry(&tombstone).is_err() {
		return Some(entry.clone());
	}
	match rename_noreplace_in_parent(work, &entry.path, &tomb_rel) {
		Ok(()) => {}
		Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
		Err(_) => {
			// Parent unwritable (e.g. `0o555`) or tombstone collision: zero bytes inside
			// `entry.path` were modified; keep original entry in manifest for retry.
			return Some(entry.clone());
		}
	}
	// H-R4-03 & M-R5-02: Re-verify ownership on the RENAMED tombstone BEFORE deleting a single
	// byte. If another process swapped `entry.path` with a user directory between our pre-check
	// and `renameat_with`, restore it back to `entry.path` — or persist the mapping if busy!
	match is_owned_staged_skill(work, &tombstone, owner) {
		Ok(false) => try_restore_displaced(work, &tomb_rel, &entry.path),
		Err(_) => {
			if rename_noreplace_in_parent(work, &tomb_rel, &entry.path).is_ok() {
				Some(entry.clone())
			} else {
				Some(tombstone)
			}
		}
		Ok(true) => match remove_verified_tombstone(work, &tombstone, owner, &mut persist_entry) {
			Ok(Ok(true)) => None,
			Ok(Ok(false)) => try_restore_displaced(work, &tomb_rel, &entry.path),
			Ok(Err(empty_entry)) => Some(empty_entry),
			Err(_) => Some(tombstone),
		},
	}
}

/// Remove Aidash-owned staged Skill directories and empty newly-created parent directories,
/// returning any entries whose removal failed and that still exist on disk so callers keep
/// the exclusion manifest alive until removal actually succeeds (ADR 0295 M-R2-03, H-R3-03,
/// H-R4-03, M-R4-03, M-R5-01, M-R5-02, L-R5-01).
pub fn cleanup_staged_checked(
	work: &Path,
	owner: &str,
	skills: &[StagedSkill],
	created_dirs: &[PathBuf],
) -> (Vec<StagedSkill>, Vec<PathBuf>) {
	cleanup_staged_checked_with_manifest(work, None, owner, skills, created_dirs)
}

fn cleanup_staged_checked_with_manifest(
	work: &Path,
	manifest: Option<&Path>,
	owner: &str,
	skills: &[StagedSkill],
	created_dirs: &[PathBuf],
) -> (Vec<StagedSkill>, Vec<PathBuf>) {
	let mut remaining_skills = Vec::new();
	for (idx, entry) in skills.iter().enumerate() {
		let pending_after = &skills[idx + 1..];
		let leftover = detach_and_remove_skill(work, entry, owner, |staged_phase| {
			if let Some(path) = manifest {
				let mut persisted = remaining_skills.clone();
				if !staged_phase.removing_empty {
					persisted.push(entry.clone());
				}
				persisted.push(staged_phase.clone());
				persisted.extend_from_slice(pending_after);
				write_staged_manifest(path, owner, &persisted, created_dirs)?;
			}
			Ok(())
		});
		if let Some(kept) = leftover {
			remaining_skills.push(kept);
		}
	}
	// Remove deepest created directories first; `remove_dir` leaves non-empty dirs intact.
	let mut dirs: Vec<&PathBuf> = created_dirs.iter().collect();
	dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
	dirs.dedup();
	let mut remaining_dirs = Vec::new();
	for relative in dirs {
		if !relative
			.to_str()
			.is_some_and(aidash_runner_protocol::job::valid_path)
		{
			continue;
		}
		let target = work.join(relative);
		match open_dir_no_follow(work, relative) {
			Ok(Some(_)) => {
				if fs::remove_dir(&target).is_err() {
					let still_exists = !matches!(fs::symlink_metadata(&target), Err(e) if e.kind() == io::ErrorKind::NotFound);
					if still_exists && (!remaining_skills.is_empty() || dir_is_empty(&target)) {
						remaining_dirs.push(relative.clone());
					}
				}
			}
			Ok(None) => {}
			Err(_) => remaining_dirs.push(relative.clone()),
		}
	}
	(remaining_skills, remaining_dirs)
}

fn write_staged_manifest(
	manifest: &Path,
	owner: &str,
	skills: &[StagedSkill],
	created_dirs: &[PathBuf],
) -> io::Result<()> {
	if owner.is_empty() || owner.len() > 256 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"invalid staged manifest owner",
		));
	}
	if let Some(parent) = manifest.parent() {
		DirBuilder::new()
			.mode(0o700)
			.recursive(true)
			.create(parent)?;
	}
	// M-R5-05: Validate every path BEFORE persisting so staging can never write a
	// self-corrupting manifest that fails `read_staged_manifest`.
	let mut skill_items = Vec::with_capacity(skills.len());
	for entry in skills {
		let path = entry
			.path
			.to_str()
			.filter(|s| valid_path(s))
			.ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::InvalidInput,
					format!("invalid staged skill path `{}`", entry.path.display()),
				)
			})?;
		let mut obj = json!({
			"path": path,
			"dev": entry.dev,
			"ino": entry.ino,
		});
		if let Some(origin) = &entry.origin {
			let orig = origin.to_str().filter(|s| valid_path(s)).ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::InvalidInput,
					format!("invalid staged origin path `{}`", origin.display()),
				)
			})?;
			obj["origin"] = json!(orig);
		}
		if entry.removing_empty {
			obj["removing_empty"] = json!(true);
		}
		skill_items.push(obj);
	}
	let mut dir_items = Vec::with_capacity(created_dirs.len());
	for p in created_dirs {
		let s = p.to_str().filter(|s| valid_path(s)).ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("invalid staged dir path `{}`", p.display()),
			)
		})?;
		dir_items.push(s);
	}
	let payload = json!({
		"owner": owner,
		"skills": skill_items,
		"created_dirs": dir_items,
	})
	.to_string();
	let temp = manifest.with_extension("tmp");
	fs::write(&temp, payload.as_bytes())?;
	fs::rename(&temp, manifest)
}

struct ParsedManifest {
	owner: String,
	skills: Vec<StagedSkill>,
	created_dirs: Vec<PathBuf>,
}

/// Read and strictly validate `manifest`. Distinguishes `Ok(None)` (`NotFound` only) from
/// `Err(e)` (I/O error or invalid/corrupt JSON) so callers never delete or ignore a corrupt
/// or unreadable exclusion manifest (ADR 0295 M-R3-02).
fn read_staged_manifest(manifest: &Path) -> io::Result<Option<ParsedManifest>> {
	let data = match fs::read(manifest) {
		Ok(data) => data,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(e),
	};
	let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
	let value: Value = serde_json::from_slice(&data).map_err(|e| invalid(&e.to_string()))?;
	let obj = value
		.as_object()
		.ok_or_else(|| invalid("manifest must be a JSON object"))?;
	let owner = obj
		.get("owner")
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty() && s.len() <= 256)
		.ok_or_else(|| invalid("manifest missing valid owner"))?
		.to_owned();
	let skills_arr = obj
		.get("skills")
		.and_then(Value::as_array)
		.ok_or_else(|| invalid("manifest missing skills array"))?;
	let mut skills = Vec::with_capacity(skills_arr.len());
	for item in skills_arr {
		let entry = item
			.as_object()
			.ok_or_else(|| invalid("manifest skill entry must be an object"))?;
		let path = entry
			.get("path")
			.and_then(Value::as_str)
			.filter(|s| aidash_runner_protocol::job::valid_path(s))
			.ok_or_else(|| invalid("manifest skill entry has invalid path"))?;
		let opt_u64 = |key: &str| -> io::Result<Option<u64>> {
			match entry.get(key) {
				None | Some(Value::Null) => Ok(None),
				Some(v) => v
					.as_u64()
					.map(Some)
					.ok_or_else(|| invalid("manifest skill entry identity must be u64 or null")),
			}
		};
		let origin = match entry.get("origin") {
			None | Some(Value::Null) => None,
			Some(v) => {
				let s = v
					.as_str()
					.filter(|s| aidash_runner_protocol::job::valid_path(s))
					.ok_or_else(|| invalid("manifest skill entry has invalid origin"))?;
				Some(PathBuf::from(s))
			}
		};
		let removing_empty = match entry.get("removing_empty") {
			None | Some(Value::Null) => false,
			Some(v) => v
				.as_bool()
				.ok_or_else(|| invalid("manifest skill entry removing_empty must be bool"))?,
		};
		skills.push(StagedSkill {
			path: PathBuf::from(path),
			dev: opt_u64("dev")?,
			ino: opt_u64("ino")?,
			origin,
			removing_empty,
		});
	}
	let dirs_arr = obj
		.get("created_dirs")
		.and_then(Value::as_array)
		.ok_or_else(|| invalid("manifest missing created_dirs array"))?;
	let mut created_dirs = Vec::with_capacity(dirs_arr.len());
	for item in dirs_arr {
		let path = item
			.as_str()
			.filter(|s| aidash_runner_protocol::job::valid_path(s))
			.ok_or_else(|| invalid("manifest created_dirs entry is invalid"))?;
		created_dirs.push(PathBuf::from(path));
	}
	Ok(Some(ParsedManifest {
		owner,
		skills,
		created_dirs,
	}))
}

fn merge_skill_entry(skills: &mut Vec<StagedSkill>, entry: &StagedSkill) {
	if let Some(existing) = skills.iter_mut().find(|s| s.path == entry.path) {
		if existing.dev.is_none() {
			existing.dev = entry.dev;
		}
		if existing.ino.is_none() {
			existing.ino = entry.ino;
		}
		if existing.origin.is_none() {
			existing.origin = entry.origin.clone();
		}
		existing.removing_empty |= entry.removing_empty;
	} else {
		skills.push(entry.clone());
	}
}

/// Clean up Aidash-owned staged Skills recorded in `manifest` (plus any fallback paths),
/// deleting `manifest` ONLY once every owned staged skill and empty created directory is
/// confirmed absent on disk. If `manifest` cannot be read or parsed, cleans owned fallback
/// entries and preserves `manifest` intact on disk so checkpoints fail closed (ADR 0295
/// M-R2-03, H-R3-03, M-R3-02).
pub fn cleanup_staged_with_manifest(
	work: &Path,
	manifest: Option<&Path>,
	fallback_owner: &str,
	fallback_skills: &[StagedSkill],
	fallback_dirs: &[PathBuf],
) {
	let manifest_state = manifest.map(read_staged_manifest);
	match manifest_state {
		Some(Err(_)) => {
			// Corrupt or unreadable manifest: keep it on disk (fail closed), but still clean
			// any owned fallback entries from the active in-memory staging invocation.
			if !fallback_owner.is_empty()
				&& (!fallback_skills.is_empty() || !fallback_dirs.is_empty())
			{
				let _ =
					cleanup_staged_checked(work, fallback_owner, fallback_skills, fallback_dirs);
			}
		}
		Some(Ok(Some(mut parsed))) => {
			if fallback_owner == parsed.owner {
				for entry in fallback_skills {
					merge_skill_entry(&mut parsed.skills, entry);
				}
				for path in fallback_dirs {
					if !parsed.created_dirs.contains(path) {
						parsed.created_dirs.push(path.clone());
					}
				}
			} else if !fallback_owner.is_empty()
				&& (!fallback_skills.is_empty() || !fallback_dirs.is_empty())
			{
				let _ =
					cleanup_staged_checked(work, fallback_owner, fallback_skills, fallback_dirs);
			}
			let (remaining_skills, remaining_dirs) = cleanup_staged_checked_with_manifest(
				work,
				manifest,
				&parsed.owner,
				&parsed.skills,
				&parsed.created_dirs,
			);
			if let Some(path) = manifest {
				if remaining_skills.is_empty() && remaining_dirs.is_empty() {
					let _ = fs::remove_file(path);
				} else {
					let _ = write_staged_manifest(
						path,
						&parsed.owner,
						&remaining_skills,
						&remaining_dirs,
					);
				}
			}
		}
		Some(Ok(None)) | None => {
			if fallback_skills.is_empty() && fallback_dirs.is_empty() {
				return;
			}
			let _ = cleanup_staged_checked(work, fallback_owner, fallback_skills, fallback_dirs);
		}
	}
}

#[derive(Debug, thiserror::Error)]
pub enum StagingError {
	#[error("invalid name or path in a Skill or Plugin: {0}")]
	Path(String),
	#[error("invalid content in a Skill or Plugin: {0}")]
	Content(String),
	#[error("could not stage a Skill or Plugin: {0}")]
	Io(#[from] io::Error),
}

impl SharedContext {
	/// Give the agent the built-in package, then its pinned Skills, then its
	/// Plugins. Where two have one name, the later is numbered.
	pub fn stage(
		&self,
		role: Role,
		skills: &[Skill],
		plugins: &[Plugin],
		bridge: BridgeCommand<'_>,
	) -> Result<Staged, StagingError> {
		self.stage_with_manifest(role, skills, plugins, bridge, None)
	}

	/// Same as [`Self::stage`], persisting every planned Skill directory and newly-created parent
	/// directory to `manifest` BEFORE touching `/work` so mid-staging errors or SIGKILL never
	/// leak staged Skills into Scratch checkpoints (ADR 0295 H7, M-R2-03).
	pub fn stage_with_manifest(
		&self,
		role: Role,
		skills: &[Skill],
		plugins: &[Plugin],
		bridge: BridgeCommand<'_>,
		manifest: Option<&Path>,
	) -> Result<Staged, StagingError> {
		let mut staging = Staging {
			context: self,
			names: Names::default(),
			staged: Staged {
				owner: Uuid::new_v4().to_string(),
				..Staged::default()
			},
			manifest,
		};
		let result = (|| -> Result<(), StagingError> {
			staging.package(&built_in(role))?;
			staging
				.names
				.servers
				.insert(coordination::SERVER.to_owned());
			staging.staged.mcp_servers.push(coordination_server(bridge));
			for skill in skills {
				staging.skill(skill)?;
			}
			for plugin in plugins {
				let (name, root) = staging.package(plugin)?;
				staging.connect(plugin, &name, &root)?;
			}
			Ok(())
		})();
		let cleanup_work = self.stage_work.as_deref().unwrap_or(&self.work);
		if let Err(error) = result {
			// Roll back any already-staged owned Skills immediately; keep `manifest` if cleanup
			// fails so pod-helper still excludes them (ADR 0295 M-R2-03, H-R3-03).
			cleanup_staged_with_manifest(
				cleanup_work,
				manifest,
				&staging.staged.owner,
				&staging.staged.skill_entries,
				&staging.staged.created_dirs,
			);
			return Err(error);
		}
		Ok(staging.staged)
	}
}

/// The names given out so far.
#[derive(Default)]
struct Names {
	plugins: HashSet<String>,
	skills: HashSet<String>,
	servers: HashSet<String>,
}

fn claim(taken: &mut HashSet<String>, wanted: &str) -> String {
	let numbered = (2..).map(|number| format!("{wanted}-{number}"));
	let mut names = std::iter::once(wanted.to_owned()).chain(numbered);
	names
		.find(|name| taken.insert(name.clone()))
		.expect("an endless choice of names")
}

struct Staging<'a> {
	context: &'a SharedContext,
	names: Names,
	staged: Staged,
	manifest: Option<&'a Path>,
}

impl Staging<'_> {
	fn persist_manifest(&self) -> io::Result<()> {
		if let Some(path) = self.manifest {
			write_staged_manifest(
				path,
				&self.staged.owner,
				&self.staged.skill_entries,
				&self.staged.created_dirs,
			)?;
		}
		Ok(())
	}

	/// Write a Plugin below `/context/plugins` and give the agent its Skills.
	fn package(&mut self, plugin: &Plugin) -> Result<(String, PathBuf), StagingError> {
		let name = claim(&mut self.names.plugins, part(&plugin.name)?);
		let root = self.context.context.join("plugins").join(&name);
		fs::create_dir(&root)?;
		let programs = declared_servers(plugin)
			.iter()
			.filter_map(|(_, server)| server.as_ref()?.own_program())
			.collect();
		let rewritten_files;
		let files_to_write = if let Some(forwarder) = &self.context.hook_forwarder {
			rewritten_files = rewrite_plugin_hook_files(&plugin.files, forwarder, &root)?;
			rewritten_files.as_slice()
		} else {
			plugin.files.as_slice()
		};
		write_files(&root, files_to_write, &programs)?;
		close(&root)?;
		for file in &plugin.files {
			let slug = file
				.path
				.strip_prefix("skills/")
				.and_then(|path| path.strip_suffix("/SKILL.md"))
				.filter(|slug| !slug.contains('/'));
			let Some(slug) = slug else { continue };
			// M-R5-05: Respect Domain's authoritative Skill selection when supplied.
			if let Some(allowed) = &plugin.skill_directories
				&& !allowed.iter().any(|dir| dir == slug)
			{
				continue;
			}
			let instructions = String::from_utf8(file.bytes()?)
				.map_err(|_| StagingError::Content(file.path.clone()))?;
			let directory = format!("skills/{slug}/");
			let others = plugin.files.iter().filter_map(|file| {
				let path = file.path.strip_prefix(&directory)?;
				(path != SKILL_FILE).then(|| PackageFile {
					path: path.to_owned(),
					..file.clone()
				})
			});
			self.skill(&Skill {
				slug: slug.to_owned(),
				description: String::new(),
				instructions,
				files: others.collect(),
			})?;
		}
		Ok((name, root))
	}

	/// Write a Skill to where each harness finds it. Antigravity passes over a
	/// link, so both places hold a copy. Never delete or overwrite a pre-existing
	/// user-owned Skill or file of the same name under `/work` (ADR 0295 H7, H-R2-02, M-R2-03,
	/// H-R5-02, M-R5-05).
	fn skill(&mut self, skill: &Skill) -> Result<(), StagingError> {
		let wanted = part(&skill.slug)?;
		let stage_work = self
			.context
			.stage_work
			.as_deref()
			.unwrap_or(&self.context.work);
		// Validate every parent path read-only BEFORE mutating `/work` so a pre-existing user
		// regular file at any parent root is refused cleanly without touching `/work`.
		for root in SKILL_ROOTS {
			let directory = Path::new(root).join("skills");
			let _ = plan_own_directory(stage_work, &directory)?;
		}
		for root in SKILL_ROOTS {
			let directory = Path::new(root).join("skills");
			let mut created_here = Vec::new();
			let outcome = own_directory_into(stage_work, &directory, &mut created_here);
			if !created_here.is_empty() {
				for created in created_here {
					if !self.staged.created_dirs.contains(&created) {
						self.staged.created_dirs.push(created);
					}
				}
				self.persist_manifest()?;
			}
			outcome?;
		}
		let slug = claim_free_slug(&mut self.names.skills, stage_work, wanted)?;
		let target_dirs: Vec<PathBuf> = SKILL_ROOTS
			.iter()
			.map(|root| Path::new(root).join("skills").join(&slug))
			.collect();
		let mut files = skill.files.clone();
		files.push(PackageFile {
			path: SKILL_FILE.to_owned(),
			content: skill_text(skill, &slug),
			encoding: None,
		});
		let my_uid = rustix::process::geteuid().as_raw();
		let private_stage_fd = self
			.context
			.stage_root
			.as_deref()
			.map(|root| open_private_stage_root(root, my_uid))
			.transpose()?;
		for directory in target_dirs {
			let parent_rel = directory.parent().unwrap_or_else(|| Path::new(""));
			// M-R5-05: Fixed-length 50-byte temp name so long slugs never exceed 255 bytes.
			let tmp_name = format!(".aidash-stage-{}", Uuid::new_v4());
			let tmp_rel = parent_rel.join(&tmp_name);
			let Some(parent_fd) = open_dir_no_follow(stage_work, parent_rel)? else {
				return Err(StagingError::Io(io::Error::from(io::ErrorKind::NotFound)));
			};
			// H-R5-02: When `stage_root` is configured (production Execution Pods use
			// `/scratch-system/acp-stage`, mode `0o700`, outside the guest chroot on the same
			// mount as `/scratch-system/scratch`), construct the entire Skill strictly outside
			// guest reach and publish via atomic cross-dir `renameat2(NOREPLACE)`. Otherwise,
			// fall back to `mkdirat(0o700)` in `parent_fd` with strict dirfd ownership, mode,
			// and emptiness verification before writing `.aidash-staged`.
			let using_private = private_stage_fd.is_some();
			let build_parent = private_stage_fd.as_ref().unwrap_or(&parent_fd);
			if !using_private {
				self.staged.skill_entries.push(StagedSkill {
					path: tmp_rel.clone(),
					dev: None,
					ino: None,
					origin: None,
					removing_empty: false,
				});
				self.persist_manifest()?;
			}
			rustix::fs::mkdirat(build_parent, &tmp_name, Mode::from_raw_mode(0o700))
				.map_err(io::Error::from)?;
			let publish = (|| -> Result<(), StagingError> {
				let tmp_fd = File::from(
					rustix::fs::openat(
						build_parent,
						&tmp_name,
						OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::empty(),
					)
					.map_err(io::Error::from)?,
				);
				let meta = tmp_fd.metadata()?;
				if !meta.is_dir()
					|| meta.uid() != my_uid
					|| (meta.mode() & 0o777) != 0o700
					|| !dir_fd_is_empty(&tmp_fd)?
				{
					return Err(StagingError::Io(io::Error::new(
						io::ErrorKind::AlreadyExists,
						"temporary Skill staging directory was modified concurrently",
					)));
				}
				let (dev, ino) = write_staged_marker_at(&tmp_fd, &self.staged.owner)?;
				if !using_private {
					if let Some(last) = self.staged.skill_entries.last_mut() {
						last.dev = Some(dev);
						last.ino = Some(ino);
					}
					self.persist_manifest()?;
				}
				write_files_at(&tmp_fd, &files, &HashSet::new())?;
				rustix::fs::fchmod(&tmp_fd, Mode::from_raw_mode(0o755)).map_err(io::Error::from)?;
				self.staged.skill_entries.push(StagedSkill {
					path: directory.clone(),
					dev: Some(dev),
					ino: Some(ino),
					origin: None,
					removing_empty: false,
				});
				self.persist_manifest()?;
				let current_src =
					rustix::fs::statat(build_parent, &tmp_name, AtFlags::SYMLINK_NOFOLLOW)
						.map_err(io::Error::from)?;
				#[allow(clippy::unnecessary_cast)]
				if (current_src.st_dev as u64) != dev || (current_src.st_ino as u64) != ino {
					return Err(StagingError::Io(io::Error::new(
						io::ErrorKind::AlreadyExists,
						"temporary Skill staging directory identity changed before publish",
					)));
				}
				rustix::fs::renameat_with(
					build_parent,
					&tmp_name,
					&parent_fd,
					&slug,
					RenameFlags::NOREPLACE,
				)
				.map_err(io::Error::from)?;
				Ok(())
			})();
			if let Err(err) = publish {
				if using_private
					&& let Ok(fd) = rustix::fs::openat(
						build_parent,
						&tmp_name,
						OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::empty(),
					) {
					let dir = File::from(fd);
					let _ = remove_dir_children_except_root_marker(&dir, false);
					drop(dir);
					let _ = rustix::fs::unlinkat(build_parent, &tmp_name, AtFlags::REMOVEDIR);
				}
				return Err(err);
			}
			if !using_private {
				self.staged
					.skill_entries
					.retain(|entry| entry.path != tmp_rel);
			}
			self.staged.skills.push(directory);
			self.persist_manifest()?;
		}
		Ok(())
	}

	/// Add the MCP servers a Plugin declares.
	fn connect(&mut self, plugin: &Plugin, name: &str, root: &Path) -> io::Result<()> {
		let servers = declared_servers(plugin);
		if servers.is_empty() {
			return Ok(());
		}
		let data = Path::new(PLUGIN_DATA).join(name);
		own_directory(&self.context.work, &data)?;
		let data = self.context.work.join(data);
		for (declared, server) in servers {
			// The names of the tools a model sees contain the server's.
			let wanted = declared.replace(
				|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'),
				"_",
			);
			let server_name = claim(&mut self.names.servers, &wanted);
			let started = server
				.ok_or("invalid_declaration")
				.and_then(|server| server.start(&server_name, root, &data));
			match started {
				Ok(server) => self.staged.mcp_servers.push(server),
				Err(reason) => self.staged.skipped_servers.push(SkippedServer {
					server: server_name,
					reason,
				}),
			}
		}
		Ok(())
	}
}

/// The built-in package. A Goal judge gets it with a judge's Skill.
fn built_in(role: Role) -> Plugin {
	let skill = match role {
		Role::Participant => PARTICIPANT_SKILL,
		Role::GoalJudge => JUDGE_SKILL,
	};
	let files = [
		("plugin.json", PLUGIN_JSON),
		("mcp.json", MCP_JSON),
		("skills/shared-task-coordination/SKILL.md", skill),
	];
	Plugin {
		name: "aidash-shared-context".to_owned(),
		files: files
			.map(|(path, content)| PackageFile {
				path: path.to_owned(),
				content: content.to_owned(),
				encoding: None,
			})
			.into(),
		skill_directories: None,
	}
}

/// The server of the built-in `mcp.json`, run by this very program.
fn coordination_server(bridge: BridgeCommand<'_>) -> McpServer {
	let declared: Value = serde_json::from_str(MCP_JSON).expect("the built-in mcp.json");
	let args = &declared["mcpServers"][coordination::SERVER]["args"];
	let args = serde_json::from_value(args.clone()).expect("the bridge's arguments");
	let socket = bridge.socket.to_string_lossy();
	McpServer::Stdio(
		McpServerStdio::new(coordination::SERVER, bridge.program)
			.args(args)
			.env(vec![EnvVariable::new(SOCKET_VARIABLE, socket)]),
	)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Declared {
	Stdio {
		command: String,
		#[serde(default)]
		args: Vec<String>,
		#[serde(default)]
		env: BTreeMap<String, String>,
		cwd: Option<String>,
	},
	StreamableHttp {
		url: String,
		#[serde(default)]
		headers: BTreeMap<String, String>,
	},
	Sse {
		url: String,
		#[serde(default)]
		headers: BTreeMap<String, String>,
	},
}

/// The servers in a Plugin's `mcp.json`. One that cannot be read is `None`, and a
/// file that cannot be read counts as one such server.
fn declared_servers(plugin: &Plugin) -> Vec<(String, Option<Declared>)> {
	#[derive(Deserialize)]
	#[serde(rename_all = "camelCase")]
	struct Configuration {
		mcp_servers: BTreeMap<String, Value>,
	}
	let Some(file) = plugin.files.iter().find(|file| file.path == "mcp.json") else {
		return Vec::new();
	};
	let bytes = file.bytes().unwrap_or_default();
	let Ok(configuration) = serde_json::from_slice::<Configuration>(&bytes) else {
		return vec![(plugin.name.clone(), None)];
	};
	let servers = configuration.mcp_servers.into_iter();
	servers
		.map(|(name, server)| (name, serde_json::from_value(server).ok()))
		.collect()
}

impl Declared {
	/// The Plugin's own file that this server runs.
	fn own_program(&self) -> Option<PathBuf> {
		match self {
			Self::Stdio { command, .. } => inside(Path::new(""), command.strip_prefix("./")?),
			_ => None,
		}
	}

	fn start(self, name: &str, root: &Path, data: &Path) -> Result<McpServer, &'static str> {
		let headers = |headers: BTreeMap<String, String>| {
			let headers = headers.into_iter();
			headers
				.map(|(name, value)| HttpHeader::new(name, value))
				.collect()
		};
		Ok(match self {
			Self::Stdio {
				command,
				args,
				env,
				cwd,
			} => {
				let directory = working_directory(cwd.as_deref(), root, data)?;
				let program = program(&command, root)?;
				let (root, data) = (root.to_string_lossy(), data.to_string_lossy());
				let mut words = vec![
					"-c".to_owned(),
					IN_DIRECTORY.to_owned(),
					"aidash-mcp".to_owned(),
					directory.to_string_lossy().into_owned(),
					program.to_string_lossy().into_owned(),
				];
				words.extend(args.iter().map(|arg| expand(arg, &root, &data)));
				let mut variables: BTreeMap<_, _> = env
					.into_iter()
					.map(|(name, value)| (name, expand(&value, &root, &data)))
					.collect();
				variables.insert("PLUGIN_ROOT".to_owned(), root.into_owned());
				variables.insert("PLUGIN_DATA".to_owned(), data.into_owned());
				let variables = variables.into_iter();
				let variables = variables.map(|(name, value)| EnvVariable::new(name, value));
				let server = McpServerStdio::new(name, "/bin/sh");
				McpServer::Stdio(server.args(words).env(variables.collect()))
			}
			Self::StreamableHttp { url, headers: sent } => {
				McpServer::Http(McpServerHttp::new(name, url).headers(headers(sent)))
			}
			Self::Sse { url, headers: sent } => {
				McpServer::Sse(McpServerSse::new(name, url).headers(headers(sent)))
			}
		})
	}
}

fn program(command: &str, root: &Path) -> Result<PathBuf, &'static str> {
	if matches!(command, "npm" | "npx" | "uv" | "uvx") {
		// ADR 0073 refuses to install whatever is newest when a turn starts.
		return Err("dependencies_not_pinned");
	}
	let mut candidates: Vec<_> = match command.strip_prefix("./") {
		Some(path) => inside(root, path).into_iter().collect(),
		None => SYSTEM_PATH
			.split(':')
			.map(|directory| Path::new(directory).join(command))
			.collect(),
	};
	candidates.retain(|path| path.is_file());
	candidates.into_iter().next().ok_or("command_not_found")
}

fn working_directory(cwd: Option<&str>, root: &Path, data: &Path) -> Result<PathBuf, &'static str> {
	let Some(cwd) = cwd else {
		return Ok(root.to_owned());
	};
	[
		("./", root),
		("${PLUGIN_ROOT}", root),
		("${PLUGIN_DATA}", data),
	]
	.into_iter()
	.find_map(|(start, base)| inside(base, cwd.strip_prefix(start)?))
	.ok_or("invalid_declaration")
}

/// `relative` below `base`, or `None` if it leads out.
fn inside(base: &Path, relative: &str) -> Option<PathBuf> {
	let mut parts = Vec::new();
	for part in relative.split('/') {
		match part {
			"" | "." => {}
			".." => drop(parts.pop()?),
			part => parts.push(part),
		}
	}
	Some(
		parts
			.iter()
			.fold(base.to_owned(), |path, part| path.join(part)),
	)
}

/// Replace the two placeholders without reading a replacement again.
fn expand(text: &str, root: &str, data: &str) -> String {
	let parts = text.split("${PLUGIN_ROOT}");
	let parts: Vec<_> = parts
		.map(|part| part.replace("${PLUGIN_DATA}", data))
		.collect();
	parts.join(root)
}

/// The text of `SKILL.md` under the name `slug`, which the harnesses expect to be
/// the directory's.
fn skill_text(skill: &Skill, slug: &str) -> String {
	let text = &skill.instructions;
	let frontmatter = text.strip_prefix("---").and_then(|rest| {
		let end = rest.find("\n---")?;
		Some(rest.split_at(end))
	});
	let Some((fields, body)) = frontmatter else {
		let description = json!(skill.description);
		return format!("---\nname: {slug}\ndescription: {description}\n---\n\n{text}");
	};
	let fields: String = fields
		.split_inclusive('\n')
		.map(|line| {
			if line.starts_with("name:") {
				format!("name: {slug}\n")
			} else {
				line.to_owned()
			}
		})
		.collect();
	format!("---{fields}{body}")
}

/// `name`, if it can be the name of one directory.
fn part(name: &str) -> Result<&str, StagingError> {
	if valid_path(name) && !name.contains('/') {
		Ok(name)
	} else {
		Err(StagingError::Path(name.to_owned()))
	}
}

fn rewrite_plugin_hook_files(
	files: &[PackageFile],
	forwarder: &Path,
	plugin_root: &Path,
) -> Result<Vec<PackageFile>, StagingError> {
	let mut out = Vec::with_capacity(files.len());
	for file in files {
		if file.path == "hooks.json" || file.path.ends_with("/hooks.json") {
			let raw = file.bytes()?;
			let hook_dir = Path::new(&file.path)
				.parent()
				.filter(|p| !p.as_os_str().is_empty())
				.map_or_else(|| plugin_root.to_path_buf(), |p| plugin_root.join(p));
			if let Some(rewritten) =
				crate::delegated::rewrite_hooks_json_bytes(&raw, forwarder, &hook_dir)
			{
				let content = String::from_utf8(rewritten)
					.map_err(|_| StagingError::Content(file.path.clone()))?;
				out.push(PackageFile {
					path: file.path.clone(),
					content,
					encoding: None,
				});
				continue;
			}
		}
		out.push(file.clone());
	}
	Ok(out)
}

fn write_files(
	directory: &Path,
	files: &[PackageFile],
	programs: &HashSet<PathBuf>,
) -> Result<(), StagingError> {
	let root = File::from(
		rustix::fs::open(
			directory,
			OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
			Mode::empty(),
		)
		.map_err(io::Error::from)?,
	);
	write_files_at(&root, files, programs)
}

/// Write `files` strictly beneath an already-verified directory fd using `mkdirat` + `openat`
/// (`O_NOFOLLOW | O_CREAT | O_EXCL`), never re-resolving string paths (ADR 0295 H-R5-02).
fn write_files_at(
	root: &File,
	files: &[PackageFile],
	programs: &HashSet<PathBuf>,
) -> Result<(), StagingError> {
	for file in files {
		if !valid_path(&file.path) || file.path == STAGED_MARKER {
			return Err(StagingError::Path(file.path.clone()));
		}
		let bytes = file.bytes()?;
		let mut parts = file.path.split('/').peekable();
		let mut dir = File::from(
			rustix::fs::openat(
				root,
				".",
				OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
				Mode::empty(),
			)
			.map_err(io::Error::from)?,
		);
		while let Some(seg) = parts.next() {
			if parts.peek().is_some() {
				match rustix::fs::mkdirat(&dir, seg, Mode::from_raw_mode(0o755)) {
					Ok(()) | Err(Errno::EXIST) => {}
					Err(err) => return Err(StagingError::Io(io::Error::from(err))),
				}
				dir = File::from(
					rustix::fs::openat(
						&dir,
						seg,
						OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::empty(),
					)
					.map_err(io::Error::from)?,
				);
			} else {
				let executable = programs.contains(Path::new(&file.path));
				let mut out = File::from(
					rustix::fs::openat(
						&dir,
						seg,
						OFlags::WRONLY
							| OFlags::CREATE | OFlags::EXCL
							| OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::from_raw_mode(if executable { 0o555 } else { 0o444 }),
					)
					.map_err(io::Error::from)?,
				);
				out.write_all(&bytes)?;
			}
		}
	}
	Ok(())
}

/// Close a tree of directories to changes.
fn close(directory: &Path) -> io::Result<()> {
	for entry in fs::read_dir(directory)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			close(&entry.path())?;
		}
	}
	fs::set_permissions(directory, Permissions::from_mode(0o555))
}

/// Inspect `path` under `root` before creating anything, rejecting non-directory user files
/// (ADR 0295 H-R2-02) and returning the relative paths that will be newly created.
fn plan_own_directory(root: &Path, path: &Path) -> io::Result<Vec<PathBuf>> {
	let mut directory = root.to_owned();
	let mut relative = PathBuf::new();
	let mut planned = Vec::new();
	for part in path {
		directory.push(part);
		relative.push(part);
		match fs::symlink_metadata(&directory) {
			Ok(found) if found.file_type().is_dir() => {}
			Ok(found) if found.file_type().is_symlink() => {
				planned.push(relative.clone());
			}
			Ok(_) => {
				return Err(io::Error::new(
					io::ErrorKind::AlreadyExists,
					format!(
						"cannot stage under existing non-directory path `{}`",
						relative.display()
					),
				));
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				planned.push(relative.clone());
				// Remaining deeper components will also be newly created.
				let mut rest = relative.clone();
				let mut saw_current = false;
				for next in path {
					if !saw_current {
						if next == part {
							saw_current = true;
						}
						continue;
					}
					rest.push(next);
					planned.push(rest.clone());
				}
				break;
			}
			Err(error) => return Err(error),
		}
	}
	Ok(planned)
}

/// Make every part of `path` a real directory of `root` itself using dirfd-bound syscalls.
/// Escaping symlinks are unlinked with `unlinkat(..., 0)` (NEVER `remove_dir_all`, so a
/// symlink concurrently replaced with a real user directory fails atomically with `EISDIR`/
/// `EPERM` instead of deleting user data; ADR 0295 H-R5-01); pre-existing user regular files
/// are preserved intact and refused (ADR 0295 H-R2-02).
fn own_directory_into(root: &Path, path: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
	let mut current = File::from(
		rustix::fs::open(
			root,
			OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
			Mode::empty(),
		)
		.map_err(io::Error::from)?,
	);
	let mut relative = PathBuf::new();
	for part in path {
		relative.push(part);
		match rustix::fs::openat(
			&current,
			part,
			OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
			Mode::empty(),
		) {
			Ok(fd) => {
				current = File::from(fd);
			}
			Err(Errno::NOENT) => {
				rustix::fs::mkdirat(&current, part, Mode::from_raw_mode(0o755))
					.map_err(io::Error::from)?;
				created.push(relative.clone());
				current = File::from(
					rustix::fs::openat(
						&current,
						part,
						OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::empty(),
					)
					.map_err(io::Error::from)?,
				);
			}
			Err(Errno::LOOP | Errno::NOTDIR) => {
				let st = rustix::fs::statat(&current, part, AtFlags::SYMLINK_NOFOLLOW)
					.map_err(io::Error::from)?;
				if FileType::from_raw_mode(st.st_mode) != FileType::Symlink {
					return Err(io::Error::new(
						io::ErrorKind::AlreadyExists,
						format!(
							"cannot stage under existing non-directory path `{}`",
							relative.display()
						),
					));
				}
				// H-R5-01: `unlinkat(..., empty)` ONLY unlinks non-directory entries (symlinks);
				// if a concurrent actor swapped the symlink with a user directory, the kernel
				// refuses with `EISDIR`/`EPERM` without deleting anything!
				rustix::fs::unlinkat(&current, part, AtFlags::empty()).map_err(io::Error::from)?;
				rustix::fs::mkdirat(&current, part, Mode::from_raw_mode(0o755))
					.map_err(io::Error::from)?;
				created.push(relative.clone());
				current = File::from(
					rustix::fs::openat(
						&current,
						part,
						OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
						Mode::empty(),
					)
					.map_err(io::Error::from)?,
				);
			}
			Err(err) => return Err(io::Error::from(err)),
		}
	}
	Ok(())
}

fn own_directory(root: &Path, path: &Path) -> io::Result<Vec<PathBuf>> {
	let mut created = Vec::new();
	own_directory_into(root, path, &mut created)?;
	Ok(created)
}

/// Verify and open a private same-filesystem staging root (`0o700`, owned by `my_uid`,
/// not a symlink) where Skills are assembled outside guest reach (ADR 0295 H-R5-02).
fn open_private_stage_root(root: &Path, my_uid: u32) -> io::Result<File> {
	let fd = File::from(
		rustix::fs::open(
			root,
			OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
			Mode::empty(),
		)
		.map_err(io::Error::from)?,
	);
	let meta = fd.metadata()?;
	if !meta.is_dir() || meta.uid() != my_uid || (meta.mode() & 0o777) != 0o700 {
		return Err(io::Error::new(
			io::ErrorKind::PermissionDenied,
			format!(
				"stage root `{}` must be a 0700 directory owned by control",
				root.display()
			),
		));
	}
	Ok(fd)
}

/// Claim a Skill slug that neither collides with another staged Skill nor
/// overwrites a pre-existing user entry under any Skill root, ensuring the resulting slug
/// stays within `valid_path`'s 255-byte component limit (ADR 0295 M-R5-05).
fn claim_free_slug(
	taken: &mut HashSet<String>,
	work: &Path,
	wanted: &str,
) -> Result<String, StagingError> {
	let numbered = (2..).map(|number| format!("{wanted}-{number}"));
	let mut names = std::iter::once(wanted.to_owned()).chain(numbered);
	let chosen = names
		.find(|name| {
			let occupied = SKILL_ROOTS.iter().any(|root| {
				work.join(root)
					.join("skills")
					.join(name)
					.symlink_metadata()
					.is_ok()
			});
			!occupied && taken.insert(name.clone())
		})
		.expect("an endless choice of names");
	if !valid_path(&chosen) || chosen.contains('/') {
		return Err(StagingError::Path(chosen));
	}
	Ok(chosen)
}

#[cfg(test)]
mod unit_tests {
	use super::*;
	use std::os::unix::fs::symlink;

	#[test]
	fn symlink_unlink_refuses_swapped_directory_and_preserves_user_files() {
		// H-R5-01: Proves the exact syscall used by `own_directory_into` (`unlinkat(..., empty)`)
		// can NEVER remove a directory if a symlink is concurrently replaced by a user dir.
		let tmp = tempfile::tempdir().unwrap();
		let work = tmp.path().join("work");
		let user_dir = work.join(".agents");
		fs::create_dir_all(&user_dir).unwrap();
		fs::write(user_dir.join("precious.txt"), b"keep-me").unwrap();

		let root_fd = File::from(
			rustix::fs::open(
				&work,
				OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
				Mode::empty(),
			)
			.unwrap(),
		);
		let err = rustix::fs::unlinkat(&root_fd, ".agents", AtFlags::empty()).unwrap_err();
		assert!(
			matches!(err, Errno::ISDIR | Errno::PERM),
			"expected EISDIR/EPERM, got {err:?}"
		);
		assert_eq!(fs::read(user_dir.join("precious.txt")).unwrap(), b"keep-me");

		let mut created = Vec::new();
		own_directory_into(&work, Path::new(".agents/skills"), &mut created).unwrap();
		assert_eq!(created, vec![PathBuf::from(".agents/skills")]);
		assert_eq!(fs::read(user_dir.join("precious.txt")).unwrap(), b"keep-me");
	}

	#[test]
	fn private_stage_root_and_empty_dir_checks_reject_unsafe_targets() {
		// H-R5-02: `dir_fd_is_empty` rejects non-empty dirs and `open_private_stage_root`
		// rejects symlinks and non-0700 directories.
		let tmp = tempfile::tempdir().unwrap();
		let non_empty = tmp.path().join("non-empty");
		fs::create_dir(&non_empty).unwrap();
		fs::write(non_empty.join("user.txt"), b"data").unwrap();
		let fd = File::from(
			rustix::fs::open(
				&non_empty,
				OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
				Mode::empty(),
			)
			.unwrap(),
		);
		assert!(!dir_fd_is_empty(&fd).unwrap());

		let my_uid = rustix::process::geteuid().as_raw();
		let world_dir = tmp.path().join("stage-0755");
		fs::create_dir(&world_dir).unwrap();
		fs::set_permissions(&world_dir, Permissions::from_mode(0o755)).unwrap();
		assert!(open_private_stage_root(&world_dir, my_uid).is_err());

		let priv_dir = tmp.path().join("stage-0700");
		fs::create_dir(&priv_dir).unwrap();
		fs::set_permissions(&priv_dir, Permissions::from_mode(0o700)).unwrap();
		assert!(open_private_stage_root(&priv_dir, my_uid).is_ok());

		let link = tmp.path().join("stage-link");
		symlink(&priv_dir, &link).unwrap();
		assert!(open_private_stage_root(&link, my_uid).is_err());
	}
}
