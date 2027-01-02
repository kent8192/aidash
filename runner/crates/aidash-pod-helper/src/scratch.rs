//! Work-only checkpoints. No bytes leave the helper until the entire gzip
//! stream has been closed and read back with the shared recovery reader.
use super::*;
use aidash_runner_protocol::task::{
	ObservedPackage, PackageInventoryResponse, ScratchArchiveErrorDetail as Detail,
	ScratchArchiveFacts, ScratchArchiveWritten, ScratchFingerprint,
};
use aidash_scratch_archive::{self as archive, ArchiveError, Options};
use rustix::{
	fs::{AtFlags, FileType, Mode, OFlags, RenameFlags},
	io::Errno,
};
use sha2::{Digest, Sha256};
use std::{io::Seek, os::unix::fs::MetadataExt, path::Component};

const STAGED_MARKER: &str = ".aidash-staged";

fn refusal(error: ArchiveError) -> anyhow::Error {
	let detail = match error {
		ArchiveError::InvalidRules { line } => Detail::InvalidRules { line },
		ArchiveError::QuotaExceeded {
			bytes,
			limit,
			largest,
		} => Detail::QuotaExceeded {
			bytes,
			limit,
			largest,
		},
		ArchiveError::TooManyFiles { limit } => Detail::TooManyFiles { limit },
		ArchiveError::UnsupportedFile { path } => Detail::UnsupportedFile { path },
		ArchiveError::Unstable | ArchiveError::Cancelled | ArchiveError::Io(_) => Detail::Unstable,
	};
	anyhow::anyhow!("{}", json!(detail))
}

pub fn staged_dir() -> PathBuf {
	env::var_os("AIDASH_ACP_STAGED_DIR")
		.filter(|v| !v.is_empty())
		.map(PathBuf::from)
		// M-R4-02: Keep staged exclusion manifests outside `operations/` so `terminate_all`'s
		// operation-directory cleanup can never wipe preserved or corrupt manifests.
		.unwrap_or_else(|| operations::base().join("acp-staged"))
}

/// Private guest-inaccessible directory (`0o700`) on the same mount as `/scratch-system/scratch`
/// where `aidash-acp` constructs Skills before atomic `NOREPLACE` publish (ADR 0295 H-R5-02).
pub fn stage_root_dir() -> PathBuf {
	env::var_os("AIDASH_ACP_STAGE_ROOT")
		.filter(|v| !v.is_empty())
		.map(PathBuf::from)
		.unwrap_or_else(|| operations::base().join("acp-stage"))
}

pub fn delegated_staged_dir() -> PathBuf {
	stage_root_dir().join("manifests")
}

pub fn delegated_staged_manifest_path(operation_id: &str) -> PathBuf {
	delegated_staged_dir().join(format!("{operation_id}.json"))
}

fn staged_dirs() -> Vec<PathBuf> {
	let mut dirs = vec![staged_dir()];
	let include_delegated = env::var_os("AIDASH_ACP_STAGED_DIR").is_none()
		|| env::var_os("AIDASH_ACP_STAGE_ROOT").is_some();
	if include_delegated {
		let delegated = delegated_staged_dir();
		if !dirs.contains(&delegated) {
			dirs.push(delegated);
		}
	}
	dirs
}

#[cfg(target_os = "linux")]
pub fn cleanup_stage_root() {
	let dir = stage_root_dir();
	let Ok(entries) = fs::read_dir(&dir) else {
		return;
	};
	for entry in entries.flatten() {
		// Preserve `manifests/` so corrupt or uncleaned delegated staged-skill
		// exclusion manifests remain on disk and force checkpointing to fail closed.
		if entry.file_name() == "manifests" {
			continue;
		}
		let path = entry.path();
		if entry.file_type().is_ok_and(|t| t.is_dir()) {
			let _ = fs::remove_dir_all(path);
		} else {
			let _ = fs::remove_file(path);
		}
	}
}

pub fn staged_manifest_path(operation_id: &str) -> PathBuf {
	staged_dir().join(format!("{operation_id}.json"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StagedSkillEntry {
	path: String,
	dev: Option<u64>,
	ino: Option<u64>,
	origin: Option<String>,
	removing_empty: bool,
}

struct StagedManifest {
	owner: String,
	skills: Vec<StagedSkillEntry>,
	created_dirs: Vec<String>,
}

/// Read and strictly validate an ACP staged-skill manifest. Returns `Ok(None)` ONLY when the
/// file does not exist (`NotFound`), and `Err(e)` on I/O errors or corrupt/invalid JSON so
/// callers fail closed instead of ignoring or deleting the manifest (ADR 0295 M-R3-02).
fn read_staged_manifest(path: &Path) -> io::Result<Option<StagedManifest>> {
	let data = match fs::read(path) {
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
		let rel = entry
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
				Some(s.to_owned())
			}
		};
		let removing_empty = match entry.get("removing_empty") {
			None | Some(Value::Null) => false,
			Some(v) => v
				.as_bool()
				.ok_or_else(|| invalid("manifest skill entry removing_empty must be bool"))?,
		};
		skills.push(StagedSkillEntry {
			path: rel.to_owned(),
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
		let rel = item
			.as_str()
			.filter(|s| aidash_runner_protocol::job::valid_path(s))
			.ok_or_else(|| invalid("manifest created_dirs entry is invalid"))?;
		created_dirs.push(rel.to_owned());
	}
	Ok(Some(StagedManifest {
		owner,
		skills,
		created_dirs,
	}))
}

fn valid_staged_rel(path: &str) -> Option<PathBuf> {
	aidash_runner_protocol::job::valid_path(path).then(|| PathBuf::from(path))
}

fn open_dir_no_follow(work_root: &Path, relative: &Path) -> io::Result<Option<File>> {
	let mut dir = rustix::fs::open(
		work_root,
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

fn check_open_dir_ownership(dir: &File, entry: &StagedSkillEntry, owner: &str) -> io::Result<bool> {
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
	// M-R5-07: Open `.aidash-staged` with `O_NONBLOCK` so a crafted FIFO never blocks
	// checkpointing, cleanup, or `terminate_all` before `is_file()` rejects it.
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

fn is_owned_empty_tombstone(work_root: &Path, entry: &StagedSkillEntry) -> io::Result<bool> {
	let Some(rel) = valid_staged_rel(&entry.path) else {
		return Ok(false);
	};
	if !entry.removing_empty || !is_tombstone_name(&rel) {
		return Ok(false);
	}
	let (Some(dev), Some(ino)) = (entry.dev, entry.ino) else {
		return Ok(false);
	};
	let Some(dir) = open_dir_no_follow(work_root, &rel)? else {
		return Ok(false);
	};
	let meta = dir.metadata()?;
	if !meta.is_dir() || meta.dev() != dev || meta.ino() != ino {
		return Ok(false);
	}
	dir_fd_is_empty(&dir)
}

/// Verify that `entry` under `work_root` is still the exact Aidash-staged Skill directory
/// created by `owner` (no symlinks, matching `(dev, ino)` when recorded, and a regular
/// `.aidash-staged` marker file matching `owner`). Returns `Ok(false)` if absent or replaced
/// by a user-owned entry, and `Err` on I/O errors so callers fail closed (ADR 0295 H-R3-03,
/// H-R4-03, M-R5-07).
fn is_owned_staged_skill(
	work_root: &Path,
	entry: &StagedSkillEntry,
	owner: &str,
) -> io::Result<bool> {
	let Some(rel) = valid_staged_rel(&entry.path) else {
		return Ok(false);
	};
	if owner.is_empty() {
		return Ok(false);
	}
	let Some(dir) = open_dir_no_follow(work_root, &rel)? else {
		return Ok(false);
	};
	check_open_dir_ownership(&dir, entry, owner)
}

/// Load all active Aidash-owned ACP staged-skill paths and staging-created parent dirs so
/// `scratch-fingerprint`, `scratch-archive` (filtered and raw), and `files manifest`
/// never capture Aidash-staged Skills into Scratch checkpoints while never hiding
/// user-owned directories. Fails closed on manifest read/parse errors (ADR 0295 H7,
/// H-R3-03, M-R3-02, M-R5-02, L-R5-01).
pub fn load_staged_exclusions(work_root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
	let mut skills = Vec::new();
	let mut created_dirs = Vec::new();
	for dir in staged_dirs() {
		let entries = match fs::read_dir(&dir) {
			Ok(entries) => entries,
			Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
			Err(e) => return Err(e.into()),
		};
		for entry in entries {
			let path = entry?.path();
			if path.extension().and_then(|e| e.to_str()) != Some("json") {
				continue;
			}
			let Some(manifest) = read_staged_manifest(&path)? else {
				continue;
			};
			for skill in &manifest.skills {
				let should_exclude = if skill.removing_empty {
					is_owned_empty_tombstone(work_root, skill)?
				} else if skill.dev.is_none() && skill.ino.is_none() && skill.origin.is_some() {
					// M-R5-02: Displaced user directory awaiting restore — never hide user data.
					false
				} else {
					is_owned_staged_skill(work_root, skill, &manifest.owner)?
				};
				if should_exclude
					&& let Some(p) = valid_staged_rel(&skill.path)
					&& !skills.contains(&p)
				{
					skills.push(p);
				}
			}
			for rel in manifest.created_dirs {
				if let Some(p) = valid_staged_rel(&rel)
					&& !created_dirs.contains(&p)
				{
					created_dirs.push(p);
				}
			}
		}
	}
	Ok((skills, created_dirs))
}

fn write_staged_manifest(
	manifest_path: &Path,
	owner: &str,
	skills: &[StagedSkillEntry],
	created_dirs: &[String],
) -> io::Result<()> {
	if owner.is_empty() || owner.len() > 256 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"invalid staged manifest owner",
		));
	}
	let mut skill_items = Vec::with_capacity(skills.len());
	for s in skills {
		if !aidash_runner_protocol::job::valid_path(&s.path) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("invalid staged skill path `{}`", s.path),
			));
		}
		let mut obj = json!({
			"path": s.path,
			"dev": s.dev,
			"ino": s.ino,
		});
		if let Some(origin) = &s.origin {
			if !aidash_runner_protocol::job::valid_path(origin) {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					format!("invalid staged origin path `{origin}`"),
				));
			}
			obj["origin"] = json!(origin);
		}
		if s.removing_empty {
			obj["removing_empty"] = json!(true);
		}
		skill_items.push(obj);
	}
	for d in created_dirs {
		if !aidash_runner_protocol::job::valid_path(d) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("invalid staged dir path `{d}`"),
			));
		}
	}
	let payload = json!({
		"owner": owner,
		"skills": skill_items,
		"created_dirs": created_dirs,
	})
	.to_string();
	let temp = manifest_path.with_extension("tmp");
	fs::write(&temp, payload.as_bytes())?;
	fs::rename(&temp, manifest_path)
}

fn dir_is_empty(path: &Path) -> bool {
	fs::read_dir(path)
		.ok()
		.and_then(|mut it| it.next())
		.is_none()
}

fn is_tombstone_name(path: &Path) -> bool {
	path.file_name()
		.and_then(|n| n.to_str())
		.is_some_and(|n| n.starts_with(".aidash-removing-") || n.starts_with(".aidash-stage-"))
}

/// Fixed-length tombstone path (at most 50 bytes for filename; ADR 0295 M-R5-05).
fn tombstone_rel_for(relative: &Path, owner: &str) -> Option<String> {
	let parent = relative.parent()?;
	let slug = relative.file_name()?.to_str()?;
	let short_owner: String = owner
		.chars()
		.filter(|c| c.is_ascii_alphanumeric())
		.take(16)
		.collect();
	let hash = format!("{:x}", Sha256::digest(slug.as_bytes()));
	let rel = parent.join(format!(".aidash-removing-{short_owner}-{}", &hash[..16]));
	rel.to_str()
		.filter(|s| aidash_runner_protocol::job::valid_path(s))
		.map(str::to_owned)
}

fn rename_noreplace_in_parent(work_root: &Path, from_rel: &Path, to_rel: &Path) -> io::Result<()> {
	let from_parent = from_rel.parent().unwrap_or_else(|| Path::new(""));
	let to_parent = to_rel.parent().unwrap_or_else(|| Path::new(""));
	let from_name = from_rel
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing source filename"))?;
	let to_name = to_rel
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target filename"))?;
	let Some(old_dir) = open_dir_no_follow(work_root, from_parent)? else {
		return Err(io::Error::from(io::ErrorKind::NotFound));
	};
	let Some(new_dir) = open_dir_no_follow(work_root, to_parent)? else {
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

fn rmdir_at_relative(work_root: &Path, rel: &Path) -> io::Result<()> {
	let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
	let name = rel
		.file_name()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing tombstone filename"))?;
	let Some(parent) = open_dir_no_follow(work_root, parent_rel)? else {
		return Ok(());
	};
	match rustix::fs::unlinkat(&parent, name, AtFlags::REMOVEDIR) {
		Ok(()) | Err(Errno::NOENT) => Ok(()),
		Err(err) => Err(io::Error::from(err)),
	}
}

fn remove_verified_tombstone(
	work_root: &Path,
	tombstone: &StagedSkillEntry,
	owner: &str,
	mut persist_empty_phase: impl FnMut(&StagedSkillEntry) -> io::Result<()>,
) -> io::Result<Result<bool, StagedSkillEntry>> {
	let Some(rel) = valid_staged_rel(&tombstone.path) else {
		return Ok(Ok(true));
	};
	let Some(dir) = open_dir_no_follow(work_root, &rel)? else {
		return Ok(Ok(true));
	};
	if !check_open_dir_ownership(&dir, tombstone, owner)? {
		return Ok(Ok(false));
	}
	let meta = dir.metadata()?;
	remove_dir_children_except_root_marker(&dir, true)?;
	let empty_entry = StagedSkillEntry {
		path: tombstone.path.clone(),
		dev: Some(meta.dev()),
		ino: Some(meta.ino()),
		origin: None,
		removing_empty: true,
	};
	// L-R5-01 & M-R5-01: Record final empty-removal phase BEFORE unlinking `.aidash-staged`.
	persist_empty_phase(&empty_entry)?;
	match rustix::fs::unlinkat(&dir, STAGED_MARKER, AtFlags::empty()) {
		Ok(()) | Err(Errno::NOENT) => {}
		Err(err) => return Err(io::Error::from(err)),
	}
	drop(dir);
	match rmdir_at_relative(work_root, &rel) {
		Ok(()) => Ok(Ok(true)),
		Err(_) => Ok(Err(empty_entry)),
	}
}

fn path_exists_no_follow(work_root: &Path, rel: &Path) -> io::Result<bool> {
	let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
	let Some(name) = rel.file_name() else {
		return Ok(false);
	};
	let Some(parent) = open_dir_no_follow(work_root, parent_rel)? else {
		return Ok(false);
	};
	match rustix::fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
		Ok(_) => Ok(true),
		Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
		Err(err) => Err(io::Error::from(err)),
	}
}

fn try_restore_displaced(
	work_root: &Path,
	tomb_rel: &Path,
	tomb_str: &str,
	origin_str: &str,
) -> Option<StagedSkillEntry> {
	let origin_rel = valid_staged_rel(origin_str)?;
	let displaced = || StagedSkillEntry {
		path: tomb_str.to_owned(),
		dev: None,
		ino: None,
		origin: Some(origin_str.to_owned()),
		removing_empty: false,
	};
	match rename_noreplace_in_parent(work_root, tomb_rel, &origin_rel) {
		Ok(()) => None,
		Err(e) if e.kind() == io::ErrorKind::NotFound => {
			if matches!(path_exists_no_follow(work_root, tomb_rel), Ok(false)) {
				None
			} else {
				Some(displaced())
			}
		}
		Err(_) => Some(displaced()),
	}
}

fn remove_staged_manifest(manifest_path: &Path, work_root: &Path) {
	let manifest = match read_staged_manifest(manifest_path) {
		Ok(Some(manifest)) => manifest,
		Ok(None) => return,
		Err(_) => {
			// M-R3-02: Never delete an unreadable or corrupt exclusion manifest; keeping it
			// on disk forces `load_staged_exclusions` to fail closed rather than silently
			// capturing uncleaned staged Skills into Scratch checkpoints.
			return;
		}
	};
	// M-R2-03, H-R3-03, H-R4-03, M-R4-03, M-R5-01, M-R5-02 & L-R5-01:
	// Persist tombstone (with `origin`) BEFORE rename (failing closed without renaming on error),
	// re-verify ownership on the renamed tombstone (restoring or preserving mapping on mismatch),
	// record `removing_empty` BEFORE unlinking `.aidash-staged`, and keep manifest until clean.
	let mut remaining_skills = Vec::new();
	for (idx, skill) in manifest.skills.iter().enumerate() {
		let Some(p) = valid_staged_rel(&skill.path) else {
			continue;
		};
		// M-R5-02: Displaced user directory awaiting restore — never delete.
		if skill.dev.is_none()
			&& skill.ino.is_none()
			&& !skill.removing_empty
			&& let Some(origin) = &skill.origin
		{
			if let Some(kept) = try_restore_displaced(work_root, &p, &skill.path, origin) {
				remaining_skills.push(kept);
			}
			continue;
		}
		// L-R5-01: Empty tombstone interrupted between unlinking `.aidash-staged` and `rmdir`.
		if skill.removing_empty && is_tombstone_name(&p) {
			match is_owned_empty_tombstone(work_root, skill) {
				Ok(true) => {
					if rmdir_at_relative(work_root, &p).is_err() {
						remaining_skills.push(skill.clone());
					}
				}
				Ok(false) => {}
				Err(_) => remaining_skills.push(skill.clone()),
			}
			continue;
		}
		let pending_after = &manifest.skills[idx + 1..];
		let mut persist_phase = |phase: &StagedSkillEntry| -> io::Result<()> {
			let mut persisted = remaining_skills.clone();
			if !phase.removing_empty {
				persisted.push(skill.clone());
			}
			persisted.push(phase.clone());
			persisted.extend_from_slice(pending_after);
			write_staged_manifest(
				manifest_path,
				&manifest.owner,
				&persisted,
				&manifest.created_dirs,
			)
		};
		if is_tombstone_name(&p) {
			match is_owned_staged_skill(work_root, skill, &manifest.owner) {
				Ok(true) => match remove_verified_tombstone(
					work_root,
					skill,
					&manifest.owner,
					&mut persist_phase,
				) {
					Ok(Ok(true)) => {}
					Ok(Ok(false)) => {
						if let Some(origin) = &skill.origin
							&& let Some(kept) =
								try_restore_displaced(work_root, &p, &skill.path, origin)
						{
							remaining_skills.push(kept);
						}
					}
					Ok(Err(empty_entry)) => remaining_skills.push(empty_entry),
					Err(_) => remaining_skills.push(skill.clone()),
				},
				Ok(false) => {
					if let Some(origin) = &skill.origin
						&& let Some(kept) =
							try_restore_displaced(work_root, &p, &skill.path, origin)
					{
						remaining_skills.push(kept);
					}
				}
				Err(_) => remaining_skills.push(skill.clone()),
			}
			continue;
		}
		match is_owned_staged_skill(work_root, skill, &manifest.owner) {
			Ok(false) => continue,
			Err(_) => {
				remaining_skills.push(skill.clone());
				continue;
			}
			Ok(true) => {}
		}
		let Some(tomb_str) = tombstone_rel_for(&p, &manifest.owner) else {
			remaining_skills.push(skill.clone());
			continue;
		};
		let tomb_rel = PathBuf::from(&tomb_str);
		let tombstone = StagedSkillEntry {
			path: tomb_str.clone(),
			dev: skill.dev,
			ino: skill.ino,
			origin: Some(skill.path.clone()),
			removing_empty: false,
		};
		// M-R5-01: Do NOT rename if persisting the tombstone to manifest fails!
		if persist_phase(&tombstone).is_err() {
			remaining_skills.push(skill.clone());
			continue;
		}
		match rename_noreplace_in_parent(work_root, &p, &tomb_rel) {
			Ok(()) => {}
			Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
			Err(_) => {
				remaining_skills.push(skill.clone());
				continue;
			}
		}
		// H-R4-03 & M-R5-02: Re-verify ownership on the renamed tombstone before deleting any byte.
		match is_owned_staged_skill(work_root, &tombstone, &manifest.owner) {
			Ok(false) => {
				if let Some(kept) =
					try_restore_displaced(work_root, &tomb_rel, &tomb_str, &skill.path)
				{
					remaining_skills.push(kept);
				}
			}
			Err(_) => {
				if rename_noreplace_in_parent(work_root, &tomb_rel, &p).is_ok() {
					remaining_skills.push(skill.clone());
				} else {
					remaining_skills.push(tombstone);
				}
			}
			Ok(true) => match remove_verified_tombstone(
				work_root,
				&tombstone,
				&manifest.owner,
				&mut persist_phase,
			) {
				Ok(Ok(true)) => {}
				Ok(Ok(false)) => {
					if let Some(kept) =
						try_restore_displaced(work_root, &tomb_rel, &tomb_str, &skill.path)
					{
						remaining_skills.push(kept);
					}
				}
				Ok(Err(empty_entry)) => remaining_skills.push(empty_entry),
				Err(_) => remaining_skills.push(tombstone),
			},
		}
	}
	let mut dirs: Vec<(String, PathBuf)> = manifest
		.created_dirs
		.iter()
		.filter_map(|rel| valid_staged_rel(rel).map(|p| (rel.clone(), p)))
		.collect();
	dirs.sort_by_key(|(_, dir)| std::cmp::Reverse(dir.components().count()));
	dirs.dedup_by(|a, b| a.1 == b.1);
	let mut remaining_dirs = Vec::new();
	for (rel_str, rel) in dirs {
		let target = work_root.join(&rel);
		match open_dir_no_follow(work_root, &rel) {
			Ok(Some(_)) => {
				if fs::remove_dir(&target).is_err() {
					let still_exists = !matches!(fs::symlink_metadata(&target), Err(e) if e.kind() == io::ErrorKind::NotFound);
					let holds_remaining = !remaining_skills.is_empty();
					if still_exists && (holds_remaining || dir_is_empty(&target)) {
						remaining_dirs.push(rel_str);
					}
				}
			}
			Ok(None) => {}
			Err(_) => remaining_dirs.push(rel_str),
		}
	}
	if remaining_skills.is_empty() && remaining_dirs.is_empty() {
		let _ = fs::remove_file(manifest_path);
	} else {
		let _ = write_staged_manifest(
			manifest_path,
			&manifest.owner,
			&remaining_skills,
			&remaining_dirs,
		);
	}
}

pub fn cleanup_staged_operation(operation_id: &str) {
	let work_root = operations::base().join("scratch");
	for manifest in [
		staged_manifest_path(operation_id),
		delegated_staged_manifest_path(operation_id),
	] {
		if manifest.try_exists().unwrap_or(true) {
			remove_staged_manifest(&manifest, &work_root);
		}
	}
}

#[cfg(target_os = "linux")]
pub fn cleanup_all_staged(work_root: &Path) {
	for dir in staged_dirs() {
		let Ok(entries) = fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			let path = entry.path();
			if path.extension().and_then(|e| e.to_str()) == Some("json") {
				remove_staged_manifest(&path, work_root);
			}
		}
	}
}

pub fn run(args: &[&str]) -> Result<()> {
	let [op, root, quota, flags @ ..] = args else {
		bail!("invalid scratch arguments")
	};
	let quota: u64 = quota.parse()?;
	let root = Path::new(root);
	let invalid_root = || refusal(ArchiveError::UnsupportedFile { path: ".".into() });
	directory(root).map_err(|_| invalid_root())?;
	// The supervisor's work mount is the only replaceable part of Pod storage.
	let state = operations::base();
	let spool = if root.starts_with(&state) {
		if root != state.join("image-root/rootfs/work") && root != state.join("scratch") {
			return Err(invalid_root());
		}
		state
	} else {
		env::temp_dir()
	};
	let result = match (*op, flags) {
		("scratch-fingerprint", []) => {
			let (staged_skills, staged_dirs) =
				load_staged_exclusions(root).map_err(|_| refusal(ArchiveError::Unstable))?;
			let options = Options::work(quota)
				.without(staged_skills)
				.without_empty_dirs(staged_dirs);
			fingerprint(root, &options)
		}
		("scratch-archive", flags) => {
			let (staged_skills, staged_dirs) =
				load_staged_exclusions(root).map_err(|_| refusal(ArchiveError::Unstable))?;
			let mut unfiltered = false;
			let mut require_quiet = false;
			let mut expected_fingerprint: Option<&str> = None;
			let mut iter = flags.iter().copied();
			while let Some(flag) = iter.next() {
				match flag {
					"--unfiltered" if !unfiltered => unfiltered = true,
					"--require-quiet" if !require_quiet => require_quiet = true,
					"--expected-fingerprint" if expected_fingerprint.is_none() => {
						let digest = iter
							.next()
							.filter(|d| {
								d.len() == 64
									&& d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
							})
							.ok_or_else(|| anyhow::anyhow!("invalid expected fingerprint"))?;
						expected_fingerprint = Some(digest);
					}
					_ => bail!("invalid scratch arguments"),
				}
			}
			let capture_options = if unfiltered {
				Options::raw(quota)
					.without(staged_skills)
					.without_empty_dirs(staged_dirs)
			} else {
				Options::work(quota)
					.without(staged_skills)
					.without_empty_dirs(staged_dirs)
			};
			capture(
				root,
				&capture_options,
				&spool,
				expected_fingerprint,
				require_quiet,
			)
		}
		("scratch-restore", [] | ["--replace"]) => {
			restore(root, &Options::raw(quota), &spool, !flags.is_empty())
		}
		_ => bail!("invalid scratch arguments"),
	};
	result.map_err(refusal)
}

fn fingerprint(root: &Path, options: &Options) -> Result<(), ArchiveError> {
	let fp = archive::fingerprint(root, options)?;
	let newest_duration = fp
		.newest_change
		.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
	let newest_change_unix = newest_duration.map(|d| d.as_secs() as i64);
	// Round up sub-millisecond remainders so quiet-window enforcement never
	// cuts short a 5-second quiet period due to truncation (ADR 0295 R2-M2).
	let newest_change_unix_ms = newest_duration.map(|d| {
		(d.as_secs() as i64)
			.saturating_mul(1_000)
			.saturating_add(i64::from(d.subsec_millis()))
			.saturating_add(i64::from(d.subsec_nanos() % 1_000_000 != 0))
	});
	let answer = ScratchFingerprint {
		digest: fp.digest,
		newest_change_unix,
		newest_change_unix_ms,
		bytes: fp.bytes,
		open_writers: fp.open_writers,
		excluded: fp.excluded,
		excluded_more: fp.excluded_more,
	};
	writeln!(io::stdout().lock(), "{}", json!(answer))?;
	Ok(())
}

fn capture(
	root: &Path,
	options: &Options,
	spool: &Path,
	expected_fingerprint: Option<&str>,
	require_quiet: bool,
) -> Result<(), ArchiveError> {
	let mut file = tempfile::tempfile_in(spool)?;
	let written = archive::write_checked(
		root,
		options,
		expected_fingerprint,
		require_quiet,
		&mut file,
	)?;
	file.rewind()?;
	let mut hash = Sha256::new();
	io::copy(&mut file, &mut hash)?;
	file.rewind()?;
	if archive::verify(&mut file, options)? != written.sha256 {
		return Err(ArchiveError::Unstable);
	}
	let facts = ScratchArchiveFacts {
		sha256: written.sha256,
		bytes: written.bytes,
		fingerprint: written.fingerprint,
		excluded: written.excluded,
		excluded_more: written.excluded_more,
	};
	// One JSON line, then raw gzip. The transport digest covers the exact
	// compressed bytes and is stripped before publishing the facts over HTTP.
	let mut frame = json!(facts);
	frame["gzip_sha256"] = json!(format!("{:x}", hash.finalize()));
	file.rewind()?;
	let mut out = io::stdout().lock();
	writeln!(out, "{frame}")?;
	io::copy(&mut file, &mut out)?;
	Ok(())
}

fn restore(
	root: &Path,
	options: &Options,
	spool: &Path,
	replace: bool,
) -> Result<(), ArchiveError> {
	let mut file = tempfile::tempfile_in(spool)?;
	io::copy(&mut io::stdin().lock(), &mut file)?;
	file.rewind()?;
	// Reject a corrupt upload before deleting anything. The shared reader
	// requires an empty root, including when an old entry is a symlink.
	let expected =
		archive::verify(&mut file, options).map_err(|_| ArchiveError::UnsupportedFile {
			path: "<stdin>".into(),
		})?;
	file.rewind()?;
	if replace {
		archive::empty(root)?;
	} else if fs::read_dir(root)?.next().transpose()?.is_some() {
		return Err(ArchiveError::Unstable);
	}
	let sha256 = archive::read(file, root, options)?;
	if sha256 != expected {
		return Err(ArchiveError::Unstable);
	}
	let bytes = archive::fingerprint(root, options)?.bytes;
	writeln!(
		io::stdout().lock(),
		"{}",
		json!(ScratchArchiveWritten { bytes, sha256 })
	)?;
	Ok(())
}

pub fn packages(rootfs: &Path) -> Result<()> {
	directory(rootfs)?;
	#[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
	let mut inventory = archive::packages::inventory(rootfs);
	#[cfg(target_os = "linux")]
	if inventory.packages.is_empty()
		&& (rootfs.join("var/lib/rpm").try_exists()?
			|| rootfs.join("usr/lib/sysimage/rpm").try_exists()?)
	{
		let rpm_inventory = rpm(rootfs)?;
		inventory.complete &= rpm_inventory.complete;
		inventory.packages = rpm_inventory.packages;
		for manager in rpm_inventory.present_managers {
			if !inventory.present_managers.contains(&manager) {
				inventory.present_managers.push(manager);
			}
		}
	}
	let present_managers = inventory
		.present_managers
		.into_iter()
		.map(|m| m.as_str().into())
		.collect();
	let packages = inventory
		.packages
		.into_iter()
		.map(|p| ObservedPackage {
			manager: p.manager.as_str().into(),
			name: p.name,
			version: p.version,
			source: p.source,
		})
		.collect();
	serde_json::to_writer(
		io::stdout().lock(),
		&PackageInventoryResponse {
			packages,
			complete: inventory.complete,
			present_managers,
		},
	)?;
	Ok(())
}

#[cfg(target_os = "linux")]
fn rpm(rootfs: &Path) -> Result<archive::packages::PackageInventory> {
	use archive::packages::{MAX_RPM_OUTPUT_BYTES, parse_rpm_qa};
	use std::{
		os::unix::process::CommandExt,
		process::{Command, Stdio},
	};
	// Re-enter through guest-exec so the image's rpm only ever runs with the
	// normal guest's chroot, capability, descriptor and process restrictions.
	let mut child = Command::new(env::current_exe()?)
		.args(["guest-exec", "normal"])
		.arg(rootfs)
		.args([".", "rpm", "-qa", "--qf", r"%{NAME}\t%{EVR}\t%{VENDOR}\n"])
		.process_group(0)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()?;
	let result = (|| {
		let end = Instant::now() + Duration::from_secs(10);
		let mut pipe = child.stdout.take().context("missing rpm output")?;
		rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK)?;
		let mut output = Vec::new();
		let mut buffer = [0; 16384];
		loop {
			ensure!(Instant::now() < end, "rpm timed out");
			match pipe.read(&mut buffer) {
				Ok(0) => break,
				Ok(n) => {
					ensure!(
						output.len() + n <= MAX_RPM_OUTPUT_BYTES,
						"rpm output too large"
					);
					output.extend_from_slice(&buffer[..n]);
				}
				Err(e) if e.kind() == io::ErrorKind::WouldBlock => sleep(Duration::from_millis(5)),
				Err(e) => return Err(e.into()),
			}
		}
		loop {
			ensure!(Instant::now() < end, "rpm timed out");
			if let Some(status) = child.try_wait()? {
				ensure!(status.success(), "rpm query failed");
				return Ok(parse_rpm_qa(&String::from_utf8_lossy(&output)));
			}
			sleep(Duration::from_millis(5));
		}
	})();
	if result.is_err() {
		unsafe {
			libc::kill(-(child.id() as i32), libc::SIGKILL);
		}
		let _ = child.wait();
	}
	result
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::PermissionsExt;

	#[test]
	fn remove_staged_manifest_preserves_manifest_when_removal_fails() {
		let dir = tempfile::tempdir().unwrap();
		let work = dir.path().join("work");
		let skill = work.join(".claude/skills/staged-a");
		fs::create_dir_all(&skill).unwrap();
		let owner = "owner-unit-1";
		fs::write(skill.join(STAGED_MARKER), owner.as_bytes()).unwrap();
		fs::write(skill.join("SKILL.md"), b"staged").unwrap();
		let meta = fs::symlink_metadata(&skill).unwrap();
		let manifest = dir.path().join("op-1.json");
		write_staged_manifest(
			&manifest,
			owner,
			&[StagedSkillEntry {
				path: ".claude/skills/staged-a".into(),
				dev: Some(meta.dev()),
				ino: Some(meta.ino()),
				origin: None,
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();

		let parent = work.join(".claude/skills");
		fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
		remove_staged_manifest(&manifest, &work);
		if skill.exists() {
			assert!(
				manifest.exists(),
				"manifest must be preserved while staged skill could not be removed"
			);
			let parsed = read_staged_manifest(&manifest).unwrap().unwrap();
			assert_eq!(parsed.skills.len(), 1);
			assert_eq!(parsed.skills[0].path, ".claude/skills/staged-a");
		}
		if parent.exists() {
			fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
		}
		remove_staged_manifest(&manifest, &work);
		assert!(!skill.exists());
		assert!(!manifest.exists());
	}

	#[test]
	fn remove_staged_manifest_preserves_user_replaced_dir_and_corrupt_manifest() {
		let dir = tempfile::tempdir().unwrap();
		let work = dir.path().join("work");
		let skill = work.join(".claude/skills/user-owned");
		fs::create_dir_all(&skill).unwrap();
		fs::write(skill.join("SKILL.md"), b"user-content").unwrap();
		let manifest = dir.path().join("op-user.json");
		write_staged_manifest(
			&manifest,
			"owner-unit-2",
			&[StagedSkillEntry {
				path: ".claude/skills/user-owned".into(),
				dev: None,
				ino: None,
				origin: None,
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();
		remove_staged_manifest(&manifest, &work);
		assert_eq!(
			fs::read(skill.join("SKILL.md")).unwrap(),
			b"user-content",
			"user-owned directory must NEVER be deleted by helper cleanup"
		);
		assert!(!manifest.exists());

		// Corrupt manifest MUST NOT be deleted and MUST fail closed in `read_staged_manifest`.
		let corrupt = dir.path().join("op-corrupt.json");
		fs::write(&corrupt, b"{broken-json").unwrap();
		assert!(read_staged_manifest(&corrupt).is_err());
		remove_staged_manifest(&corrupt, &work);
		assert!(
			corrupt.exists(),
			"corrupt manifest must remain on disk so checkpoints fail closed"
		);
		assert_eq!(fs::read(&corrupt).unwrap(), b"{broken-json");

		// M-R4-03 & H-R4-03: Tombstone left after SIGKILL mid-delete is recovered on next cleanup,
		// while a user-owned directory at a tombstone path (wrong dev/ino / no marker) is untouched.
		let owner_tomb = "owner-tomb-helper";
		let tomb = work.join(".claude/skills/.aidash-removing-ownertomb-a");
		fs::create_dir_all(&tomb).unwrap();
		fs::write(tomb.join(STAGED_MARKER), owner_tomb.as_bytes()).unwrap();
		fs::write(tomb.join("SKILL.md"), b"interrupted").unwrap();
		let tomb_meta = fs::symlink_metadata(&tomb).unwrap();
		let tomb_manifest = dir.path().join("op-tomb.json");
		write_staged_manifest(
			&tomb_manifest,
			owner_tomb,
			&[StagedSkillEntry {
				path: ".claude/skills/.aidash-removing-ownertomb-a".into(),
				dev: Some(tomb_meta.dev()),
				ino: Some(tomb_meta.ino()),
				origin: None,
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();
		remove_staged_manifest(&tomb_manifest, &work);
		assert!(!tomb.exists(), "tombstone must be recovered and deleted");
		assert!(!tomb_manifest.exists());

		// Post-rename verification refuses to delete a directory without matching ownership.
		let user_dir = work.join(".claude/skills/.aidash-removing-other-user");
		fs::create_dir_all(&user_dir).unwrap();
		fs::write(user_dir.join("SKILL.md"), b"keep-user-dir").unwrap();
		let res = remove_verified_tombstone(
			&work,
			&StagedSkillEntry {
				path: ".claude/skills/.aidash-removing-other-user".into(),
				dev: Some(1),
				ino: Some(1),
				origin: None,
				removing_empty: false,
			},
			"expected-owner",
			|_| Ok(()),
		)
		.unwrap();
		assert_eq!(res, Ok(false));
		assert_eq!(
			fs::read(user_dir.join("SKILL.md")).unwrap(),
			b"keep-user-dir"
		);
	}

	/// M-R5-01: When persisting the tombstone to manifest fails, `remove_staged_manifest`
	/// MUST abort BEFORE renaming the Skill directory.
	#[test]
	fn remove_staged_manifest_aborts_before_rename_when_manifest_write_fails() {
		let dir = tempfile::tempdir().unwrap();
		let work = dir.path().join("work");
		let manifests = dir.path().join("manifests");
		fs::create_dir_all(&manifests).unwrap();
		let skill = work.join(".claude/skills/staged-no-rename");
		fs::create_dir_all(&skill).unwrap();
		let owner = "owner-m-r5-01";
		fs::write(skill.join(STAGED_MARKER), owner.as_bytes()).unwrap();
		fs::write(skill.join("SKILL.md"), b"staged").unwrap();
		let meta = fs::symlink_metadata(&skill).unwrap();
		let manifest = manifests.join("op.json");
		write_staged_manifest(
			&manifest,
			owner,
			&[StagedSkillEntry {
				path: ".claude/skills/staged-no-rename".into(),
				dev: Some(meta.dev()),
				ino: Some(meta.ino()),
				origin: None,
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();

		fs::set_permissions(&manifests, fs::Permissions::from_mode(0o555)).unwrap();
		let blocked = fs::write(manifests.join("probe"), b"x").is_err();
		if blocked {
			remove_staged_manifest(&manifest, &work);
			assert!(
				skill.is_dir(),
				"Skill must NOT be renamed if persisting tombstone fails"
			);
			let has_tomb = fs::read_dir(work.join(".claude/skills"))
				.unwrap()
				.flatten()
				.any(|e| {
					e.file_name()
						.to_string_lossy()
						.starts_with(".aidash-removing-")
				});
			assert!(!has_tomb);
			assert!(manifest.exists());
		}
		fs::set_permissions(&manifests, fs::Permissions::from_mode(0o755)).unwrap();
		let _ = fs::remove_file(manifests.join("probe"));
		remove_staged_manifest(&manifest, &work);
		assert!(!skill.exists());
		assert!(!manifest.exists());
	}

	/// M-R5-02, M-R5-05, M-R5-07 & L-R5-01 unit verification in `aidash-pod-helper`:
	/// - Displaced user dir with occupied `origin` is kept in manifest and restored once free.
	/// - Fixed-length tombstone stays `<= 50` bytes even for 224-byte slugs; invalid paths
	///   are rejected BEFORE writing manifest.
	/// - FIFO at `.aidash-staged` returns immediately without blocking.
	/// - `removing_empty: true` removes empty matching tombstone and preserves non-empty ones.
	#[test]
	fn round5_displaced_restore_long_slug_fifo_and_empty_tombstone() {
		let dir = tempfile::tempdir().unwrap();
		let work = dir.path().join("work");

		// M-R5-05: 224-byte slug produces valid fixed-length tombstone; >255-byte path fails write.
		let long_slug = "a".repeat(224);
		let long_rel = PathBuf::from(format!(".claude/skills/{long_slug}"));
		let tomb_rel = tombstone_rel_for(&long_rel, "owner-long-1234567890").unwrap();
		assert!(aidash_runner_protocol::job::valid_path(&tomb_rel));
		let tomb_name = Path::new(&tomb_rel).file_name().unwrap().to_str().unwrap();
		assert!(tomb_name.len() <= 50, "{tomb_name}");
		let bad_manifest = dir.path().join("bad-path.json");
		let over_limit = format!(".claude/skills/{}", "x".repeat(260));
		assert!(
			write_staged_manifest(
				&bad_manifest,
				"owner",
				&[StagedSkillEntry {
					path: over_limit,
					dev: None,
					ino: None,
					origin: None,
					removing_empty: false,
				}],
				&[],
			)
			.is_err()
		);
		assert!(!bad_manifest.exists());

		// M-R5-02: Displaced user dir preserved when origin occupied, then restored when free.
		let tomb_disp = work.join(".claude/skills/.aidash-removing-ownerr5-1234567890abcdef");
		let orig_disp = work.join(".claude/skills/user-keep");
		fs::create_dir_all(&tomb_disp).unwrap();
		fs::write(tomb_disp.join("SKILL.md"), b"original-user").unwrap();
		fs::create_dir_all(&orig_disp).unwrap();
		fs::write(orig_disp.join("SKILL.md"), b"occupant").unwrap();
		let disp_manifest = dir.path().join("disp.json");
		write_staged_manifest(
			&disp_manifest,
			"owner-r5",
			&[StagedSkillEntry {
				path: ".claude/skills/.aidash-removing-ownerr5-1234567890abcdef".into(),
				dev: Some(1),
				ino: Some(1),
				origin: Some(".claude/skills/user-keep".into()),
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();
		remove_staged_manifest(&disp_manifest, &work);
		assert_eq!(
			fs::read(tomb_disp.join("SKILL.md")).unwrap(),
			b"original-user"
		);
		assert_eq!(fs::read(orig_disp.join("SKILL.md")).unwrap(), b"occupant");
		let kept = read_staged_manifest(&disp_manifest).unwrap().unwrap();
		assert_eq!(kept.skills.len(), 1);
		assert_eq!(kept.skills[0].dev, None);
		assert_eq!(
			kept.skills[0].origin.as_deref(),
			Some(".claude/skills/user-keep")
		);
		fs::remove_dir_all(&orig_disp).unwrap();
		remove_staged_manifest(&disp_manifest, &work);
		assert!(!tomb_disp.exists());
		assert_eq!(
			fs::read(orig_disp.join("SKILL.md")).unwrap(),
			b"original-user"
		);
		assert!(!disp_manifest.exists());

		// M-R5-07: FIFO at `.aidash-staged` returns immediately and preserves directory.
		let fifo_dir = work.join(".claude/skills/fifo-case");
		fs::create_dir_all(&fifo_dir).unwrap();
		fs::write(fifo_dir.join("SKILL.md"), b"keep-fifo").unwrap();
		let fifo_path = fifo_dir.join(STAGED_MARKER);
		assert!(
			std::process::Command::new("mkfifo")
				.arg(&fifo_path)
				.status()
				.unwrap()
				.success()
		);
		let f_meta = fs::symlink_metadata(&fifo_dir).unwrap();
		let fifo_manifest = dir.path().join("fifo.json");
		write_staged_manifest(
			&fifo_manifest,
			"owner-fifo",
			&[StagedSkillEntry {
				path: ".claude/skills/fifo-case".into(),
				dev: Some(f_meta.dev()),
				ino: Some(f_meta.ino()),
				origin: None,
				removing_empty: false,
			}],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();
		remove_staged_manifest(&fifo_manifest, &work);
		assert_eq!(fs::read(fifo_dir.join("SKILL.md")).unwrap(), b"keep-fifo");
		assert!(!fifo_manifest.exists());

		// L-R5-01: Empty tombstone with `removing_empty: true` deleted; non-empty preserved.
		let empty_t = work.join(".claude/skills/.aidash-removing-ownerl-aaaaaaaaaaaaaaaa");
		let nonempty_t = work.join(".claude/skills/.aidash-removing-ownerl-bbbbbbbbbbbbbbbb");
		fs::create_dir_all(&empty_t).unwrap();
		fs::create_dir_all(&nonempty_t).unwrap();
		fs::write(nonempty_t.join("keep.txt"), b"user").unwrap();
		let m1 = fs::symlink_metadata(&empty_t).unwrap();
		let m2 = fs::symlink_metadata(&nonempty_t).unwrap();
		let empty_manifest = dir.path().join("empty.json");
		write_staged_manifest(
			&empty_manifest,
			"owner-l",
			&[
				StagedSkillEntry {
					path: ".claude/skills/.aidash-removing-ownerl-aaaaaaaaaaaaaaaa".into(),
					dev: Some(m1.dev()),
					ino: Some(m1.ino()),
					origin: None,
					removing_empty: true,
				},
				StagedSkillEntry {
					path: ".claude/skills/.aidash-removing-ownerl-bbbbbbbbbbbbbbbb".into(),
					dev: Some(m2.dev()),
					ino: Some(m2.ino()),
					origin: None,
					removing_empty: true,
				},
			],
			&[".claude/skills".into(), ".claude".into()],
		)
		.unwrap();
		remove_staged_manifest(&empty_manifest, &work);
		assert!(!empty_t.exists());
		assert_eq!(fs::read(nonempty_t.join("keep.txt")).unwrap(), b"user");
		assert!(!empty_manifest.exists());
	}

	#[test]
	fn delegated_staged_manifest_under_stage_root_cleans_up_owned_skills() {
		let tmp = tempfile::tempdir().unwrap();
		let work = tmp.path().join("work");
		let stage_root = tmp.path().join("acp-stage");
		let manifests = stage_root.join("manifests");
		fs::create_dir_all(work.join(".agents/skills/demo")).unwrap();
		fs::create_dir_all(&manifests).unwrap();
		fs::write(work.join(".agents/skills/demo/SKILL.md"), b"skill").unwrap();
		fs::write(
			work.join(".agents/skills/demo/.aidash-staged"),
			b"owner-deleg",
		)
		.unwrap();
		let meta = fs::metadata(work.join(".agents/skills/demo")).unwrap();
		let manifest_path = manifests.join("op-deleg.json");
		write_staged_manifest(
			&manifest_path,
			"owner-deleg",
			&[StagedSkillEntry {
				path: ".agents/skills/demo".into(),
				dev: Some(meta.dev()),
				ino: Some(meta.ino()),
				origin: None,
				removing_empty: false,
			}],
			&[".agents/skills".into(), ".agents".into()],
		)
		.unwrap();

		let entry = StagedSkillEntry {
			path: ".agents/skills/demo".into(),
			dev: Some(meta.dev()),
			ino: Some(meta.ino()),
			origin: None,
			removing_empty: false,
		};
		assert!(is_owned_staged_skill(&work, &entry, "owner-deleg").unwrap());
		remove_staged_manifest(&manifest_path, &work);
		assert!(!work.join(".agents/skills/demo").exists());
		assert!(!manifest_path.exists());
	}
}
