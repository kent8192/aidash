//! Read OS package databases from an Execution Pod root filesystem and compute
//! deterministic package change deltas (ADR 0295).
//!
//! All parsing is bounded and treats guest-controlled files and command outputs
//! as untrusted: userinfo, query strings, fragments, and control characters are
//! stripped from every source string.

use rustix::{
	fs::{Mode, OFlags},
	io::Errno,
};
use std::{
	collections::BTreeMap,
	fs,
	io::Read,
	path::{Component, Path},
};

/// Maximum bytes read from a single dpkg/apk database or apt list file (16 MiB).
const MAX_DB_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum total bytes scanned across `/var/lib/apt/lists` (64 MiB).
const MAX_APT_LISTS_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum directory entries inspected in `/var/lib/apt/lists` before treating sources as unknown.
const MAX_APT_LIST_ENTRIES: usize = 4_096;
/// Maximum `*_Packages` files collected from `/var/lib/apt/lists`.
const MAX_APT_LIST_FILES: usize = 512;
/// Maximum combined filename/path bytes collected from `/var/lib/apt/lists`.
const MAX_APT_LIST_PATH_BYTES: usize = 256 * 1024;
/// Maximum bytes accepted from guest `rpm -qa` output (4 MiB).
pub const MAX_RPM_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum packages tracked in one inventory snapshot.
const MAX_PACKAGES: usize = 50_000;
/// Maximum length of a sanitized package source string.
const MAX_SOURCE_LEN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PackageManager {
	Dpkg,
	Apk,
	Rpm,
}

impl PackageManager {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Dpkg => "dpkg",
			Self::Apk => "apk",
			Self::Rpm => "rpm",
		}
	}

	pub fn parse(value: &str) -> Option<Self> {
		match value {
			"dpkg" => Some(Self::Dpkg),
			"apk" => Some(Self::Apk),
			"rpm" => Some(Self::Rpm),
			_ => None,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PackageChangeKind {
	Installed,
	Upgraded,
	Removed,
}

impl PackageChangeKind {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Installed => "installed",
			Self::Upgraded => "upgraded",
			Self::Removed => "removed",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRecord {
	pub manager: PackageManager,
	pub name: String,
	pub version: String,
	pub source: Option<String>,
}

/// Snapshot of installed packages together with whether every present package
/// database was read in full. Callers must not emit `Removed` deltas from an
/// incomplete snapshot or for a previously observed manager absent from `present_managers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInventory {
	pub packages: Vec<PackageRecord>,
	pub complete: bool,
	pub present_managers: Vec<PackageManager>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDelta {
	pub change: PackageChangeKind,
	pub manager: PackageManager,
	pub name: String,
	pub previous: Option<String>,
	pub version: Option<String>,
	pub source: Option<String>,
}

/// Strip credentials (`user:pass@`), query strings (`?...`), fragments (`#...`),
/// and control characters from a package repository/source string (ADR 0295 UI25).
pub fn sanitize_source(raw: &str) -> Option<String> {
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		return None;
	}
	let stripped = if let Some(scheme_end) = trimmed.find("://") {
		let scheme = &trimmed[..scheme_end + 3];
		let rest = &trimmed[scheme_end + 3..];
		// Cut query and fragment first so `@` inside a query cannot truncate the host.
		let without_qf = rest.split(['?', '#']).next().unwrap_or_default();
		let authority_end = without_qf.find('/').unwrap_or(without_qf.len());
		let authority = &without_qf[..authority_end];
		let path = &without_qf[authority_end..];
		let host = authority
			.rsplit_once('@')
			.map_or(authority, |(_, host)| host);
		if host.is_empty() {
			return None;
		}
		format!("{scheme}{host}{path}")
	} else {
		let without_qf = trimmed.split(['?', '#']).next().unwrap_or_default();
		// Drop any leading `user:pass@` even on schemeless host/path strings.
		let authority_end = without_qf.find('/').unwrap_or(without_qf.len());
		let authority = &without_qf[..authority_end];
		let path = &without_qf[authority_end..];
		let host = authority
			.rsplit_once('@')
			.map_or(authority, |(_, host)| host);
		if host.is_empty() {
			return None;
		}
		format!("{host}{path}")
	};
	let clean: String = stripped
		.chars()
		.filter(|c| !c.is_control())
		.take(MAX_SOURCE_LEN)
		.collect();
	let clean = clean.trim();
	if clean.is_empty() {
		None
	} else {
		Some(clean.to_owned())
	}
}

fn sanitize_token(raw: &str, max_len: usize) -> Option<String> {
	let clean: String = raw
		.trim()
		.chars()
		.filter(|c| !c.is_control())
		.take(max_len)
		.collect();
	let clean = clean.trim();
	if clean.is_empty() {
		None
	} else {
		Some(clean.to_owned())
	}
}

enum ReadOutcome {
	Missing,
	Complete(String),
	Incomplete,
}

/// Open a regular file relative to `rootfs` without following symlinks on any component
/// and with `O_NONBLOCK` so a guest-crafted FIFO fails immediately instead of blocking
/// (ADR 0295 EG19).
fn open_regular_under(rootfs: &Path, relative: &Path) -> ReadOutcomeOpen {
	let mut dir = match rustix::fs::open(
		rootfs,
		OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
		Mode::empty(),
	) {
		Ok(fd) => fs::File::from(fd),
		Err(Errno::NOENT) => return ReadOutcomeOpen::Missing,
		Err(_) => return ReadOutcomeOpen::Incomplete,
	};
	let mut components = relative.components().peekable();
	while let Some(component) = components.next() {
		let Component::Normal(name) = component else {
			return ReadOutcomeOpen::Incomplete;
		};
		if components.peek().is_some() {
			match rustix::fs::openat(
				&dir,
				name,
				OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
				Mode::empty(),
			) {
				Ok(fd) => dir = fs::File::from(fd),
				Err(Errno::NOENT) => return ReadOutcomeOpen::Missing,
				Err(_) => return ReadOutcomeOpen::Incomplete,
			}
		} else {
			let file = match rustix::fs::openat(
				&dir,
				name,
				OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
				Mode::empty(),
			) {
				Ok(fd) => fs::File::from(fd),
				Err(Errno::NOENT) => return ReadOutcomeOpen::Missing,
				// Symlink (`ELOOP`), FIFO (`ENXIO`), or directory (`EISDIR`) is refused.
				Err(_) => return ReadOutcomeOpen::Incomplete,
			};
			let Ok(meta) = file.metadata() else {
				return ReadOutcomeOpen::Incomplete;
			};
			if !meta.is_file() {
				return ReadOutcomeOpen::Incomplete;
			}
			return ReadOutcomeOpen::File(file);
		}
	}
	ReadOutcomeOpen::Incomplete
}

enum ReadOutcomeOpen {
	Missing,
	File(fs::File),
	Incomplete,
}

fn read_bounded_checked(rootfs: &Path, relative: &Path, limit: u64) -> ReadOutcome {
	let file = match open_regular_under(rootfs, relative) {
		ReadOutcomeOpen::Missing => return ReadOutcome::Missing,
		ReadOutcomeOpen::Incomplete => return ReadOutcome::Incomplete,
		ReadOutcomeOpen::File(file) => file,
	};
	let mut buf = Vec::new();
	if file
		.take(limit.saturating_add(1))
		.read_to_end(&mut buf)
		.is_err()
	{
		return ReadOutcome::Incomplete;
	}
	if (buf.len() as u64) > limit {
		return ReadOutcome::Incomplete;
	}
	ReadOutcome::Complete(String::from_utf8_lossy(&buf).into_owned())
}

fn read_bounded(rootfs: &Path, relative: &Path, limit: u64) -> Option<String> {
	let ReadOutcomeOpen::File(file) = open_regular_under(rootfs, relative) else {
		return None;
	};
	let mut buf = Vec::new();
	file.take(limit).read_to_end(&mut buf).ok()?;
	Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Convert an apt list filename like
/// `deb.debian.org_debian_dists_bookworm_main_binary-amd64_Packages`
/// into a clean origin label (`deb.debian.org/debian bookworm/main`).
fn apt_list_source_from_filename(file_name: &str) -> Option<String> {
	let stem = file_name.strip_suffix("_Packages")?;
	if let Some((prefix, dists_tail)) = stem.split_once("_dists_") {
		let origin = prefix.replace('_', "/");
		let mut parts = dists_tail.split('_');
		let suite = parts.next().unwrap_or_default();
		let component = parts.next().unwrap_or_default();
		let label = if !suite.is_empty() && !component.is_empty() {
			format!("{origin} {suite}/{component}")
		} else if !suite.is_empty() {
			format!("{origin} {suite}")
		} else {
			origin
		};
		sanitize_source(&label)
	} else {
		sanitize_source(&stem.replace('_', "/"))
	}
}

/// Scan `<rootfs>/var/lib/apt/lists/*_Packages` for `(name, version) -> source`.
/// Returns an empty map (unknown source) if directory enumeration exceeds bounded caps.
fn load_apt_sources(rootfs: &Path) -> BTreeMap<(String, String), String> {
	let mut sources = BTreeMap::new();
	let lists_dir = rootfs.join("var/lib/apt/lists");
	let Ok(entries) = fs::read_dir(lists_dir) else {
		return sources;
	};
	let mut files = Vec::new();
	let mut entries_seen = 0usize;
	let mut path_bytes = 0usize;
	for entry in entries {
		entries_seen += 1;
		if entries_seen > MAX_APT_LIST_ENTRIES {
			return BTreeMap::new();
		}
		let Ok(entry) = entry else {
			continue;
		};
		let name = entry.file_name().to_string_lossy().into_owned();
		if !name.ends_with("_Packages") {
			continue;
		}
		let path = entry.path();
		let cost = name.len().saturating_add(path.as_os_str().len());
		if files.len() >= MAX_APT_LIST_FILES
			|| path_bytes.saturating_add(cost) > MAX_APT_LIST_PATH_BYTES
		{
			return BTreeMap::new();
		}
		path_bytes += cost;
		files.push((name, path));
	}
	files.sort_by(|a, b| a.0.cmp(&b.0));

	let mut budget = MAX_APT_LISTS_TOTAL_BYTES;
	for (file_name, _) in files {
		if budget == 0 {
			break;
		}
		let Some(source) = apt_list_source_from_filename(&file_name) else {
			continue;
		};
		let cap = budget.min(MAX_DB_BYTES);
		let rel = Path::new("var/lib/apt/lists").join(&file_name);
		let Some(content) = read_bounded(rootfs, &rel, cap) else {
			continue;
		};
		budget = budget.saturating_sub(content.len() as u64);
		let mut pkg: Option<String> = None;
		let mut ver: Option<String> = None;
		for line in content.lines().chain(std::iter::once("")) {
			if line.is_empty() {
				if let (Some(name), Some(version)) = (pkg.take(), ver.take()) {
					sources
						.entry((name, version))
						.or_insert_with(|| source.clone());
				}
				continue;
			}
			if let Some(rest) = line.strip_prefix("Package:") {
				pkg = sanitize_token(rest, 128);
			} else if let Some(rest) = line.strip_prefix("Version:") {
				ver = sanitize_token(rest, 128);
			}
		}
	}
	sources
}

/// Parse a dpkg `Status: <want> <eflag> <status>` field strictly, returning `None`
/// on truncated or unrecognized status lines so incomplete DB reads fail closed (R3-M5).
fn parse_dpkg_status_value(rest: &str) -> Option<bool> {
	let mut parts = rest.split_whitespace();
	let want = parts.next()?;
	let eflag = parts.next()?;
	let status = parts.next()?;
	if parts.next().is_some() {
		return None;
	}
	if !matches!(want, "unknown" | "install" | "hold" | "deinstall" | "purge")
		|| !matches!(eflag, "ok" | "reinstreq")
		|| !matches!(
			status,
			"not-installed"
				| "config-files"
				| "half-installed"
				| "unpacked" | "half-configured"
				| "triggers-awaited"
				| "triggers-pending"
				| "installed"
		) {
		return None;
	}
	Some(eflag == "ok" && status == "installed")
}

fn parse_dpkg_status(
	content: &str,
	apt_sources: &BTreeMap<(String, String), String>,
	out: &mut BTreeMap<(PackageManager, String), PackageRecord>,
) -> bool {
	let mut pkg: Option<String> = None;
	let mut ver: Option<String> = None;
	let mut installed = false;
	let mut has_lines = false;
	let mut has_status = false;
	for line in content.lines().chain(std::iter::once("")) {
		if line.is_empty() {
			if has_lines {
				if !has_status {
					// Truncated or malformed stanza: do not treat this inventory as complete.
					return false;
				}
				if installed {
					let (Some(name), Some(version)) = (pkg.take(), ver.take()) else {
						// Installed record missing required Package or Version field.
						return false;
					};
					let key = (PackageManager::Dpkg, name.clone());
					if !out.contains_key(&key) && out.len() >= MAX_PACKAGES {
						return false;
					}
					let source = apt_sources.get(&(name.clone(), version.clone())).cloned();
					out.insert(
						key,
						PackageRecord {
							manager: PackageManager::Dpkg,
							name,
							version,
							source,
						},
					);
				} else {
					pkg = None;
					ver = None;
				}
			}
			installed = false;
			has_lines = false;
			has_status = false;
			continue;
		}
		has_lines = true;
		if let Some(rest) = line.strip_prefix("Package:") {
			pkg = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("Version:") {
			ver = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("Status:") {
			let Some(is_installed) = parse_dpkg_status_value(rest) else {
				return false;
			};
			has_status = true;
			installed = is_installed;
		}
	}
	true
}

fn load_apk_default_source(rootfs: &Path) -> Option<String> {
	let content = read_bounded(rootfs, Path::new("etc/apk/repositories"), 64 * 1024)?;
	let mut active = content
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#'));
	let first = active.next()?;
	// Multiple repositories make per-package origin ambiguous from `lib/apk/db/installed` alone.
	if active.next().is_some() {
		return None;
	}
	sanitize_source(first)
}

fn parse_apk_installed(
	content: &str,
	default_source: Option<&str>,
	out: &mut BTreeMap<(PackageManager, String), PackageRecord>,
) -> bool {
	let mut pkg: Option<String> = None;
	let mut ver: Option<String> = None;
	let mut has_lines = false;
	for line in content.lines().chain(std::iter::once("")) {
		if line.is_empty() {
			if has_lines {
				let (Some(name), Some(version)) = (pkg.take(), ver.take()) else {
					// Truncated or malformed APK stanza missing P: or V:.
					return false;
				};
				let key = (PackageManager::Apk, name.clone());
				if !out.contains_key(&key) && out.len() >= MAX_PACKAGES {
					return false;
				}
				out.insert(
					key,
					PackageRecord {
						manager: PackageManager::Apk,
						name,
						version,
						source: default_source.map(str::to_owned),
					},
				);
			}
			has_lines = false;
			continue;
		}
		has_lines = true;
		if let Some(rest) = line.strip_prefix("P:") {
			pkg = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("V:") {
			ver = sanitize_token(rest, 128);
		}
	}
	true
}

/// Read installed dpkg and apk packages directly from `rootfs` without executing
/// untrusted code in the guest.
pub fn inventory(rootfs: &Path) -> PackageInventory {
	let mut map = BTreeMap::new();
	let mut complete = true;
	let mut present_managers = Vec::new();
	match read_bounded_checked(rootfs, Path::new("var/lib/dpkg/status"), MAX_DB_BYTES) {
		ReadOutcome::Missing => {}
		ReadOutcome::Incomplete => complete = false,
		ReadOutcome::Complete(dpkg) => {
			present_managers.push(PackageManager::Dpkg);
			let apt_sources = load_apt_sources(rootfs);
			complete &= parse_dpkg_status(&dpkg, &apt_sources, &mut map);
		}
	}
	match read_bounded_checked(rootfs, Path::new("lib/apk/db/installed"), MAX_DB_BYTES) {
		ReadOutcome::Missing => {}
		ReadOutcome::Incomplete => complete = false,
		ReadOutcome::Complete(apk) => {
			present_managers.push(PackageManager::Apk);
			let default_source = load_apk_default_source(rootfs);
			complete &= parse_apk_installed(&apk, default_source.as_deref(), &mut map);
		}
	}
	PackageInventory {
		packages: map.into_values().collect(),
		complete,
		present_managers,
	}
}

/// Parse bounded output of `rpm -qa --qf '%{NAME}\t%{EVR}\t%{VENDOR}\n'`,
/// treating all lines as untrusted guest output.
pub fn parse_rpm_qa(raw: &str) -> PackageInventory {
	let mut complete = raw.len() <= MAX_RPM_OUTPUT_BYTES;
	let slice = if raw.len() > MAX_RPM_OUTPUT_BYTES {
		&raw[..raw.floor_char_boundary(MAX_RPM_OUTPUT_BYTES)]
	} else {
		raw
	};
	let mut map = BTreeMap::new();
	for line in slice.lines() {
		if line.trim().is_empty() {
			continue;
		}
		let mut cols = line.splitn(3, '\t');
		let Some(name) = cols.next().and_then(|s| sanitize_token(s, 128)) else {
			complete = false;
			continue;
		};
		let Some(version) = cols.next().and_then(|s| sanitize_token(s, 128)) else {
			complete = false;
			continue;
		};
		let key = (PackageManager::Rpm, name.clone());
		if !map.contains_key(&key) && map.len() >= MAX_PACKAGES {
			complete = false;
			break;
		}
		let source = cols
			.next()
			.filter(|s| {
				let t = s.trim();
				!t.is_empty() && t != "(none)"
			})
			.and_then(sanitize_source);
		map.insert(
			key,
			PackageRecord {
				manager: PackageManager::Rpm,
				name,
				version,
				source,
			},
		);
	}
	PackageInventory {
		packages: map.into_values().collect(),
		complete,
		present_managers: vec![PackageManager::Rpm],
	}
}

/// Compute the deterministic package diff from `before` to `after`.
pub fn diff(before: &[PackageRecord], after: &[PackageRecord]) -> Vec<PackageDelta> {
	let prev: BTreeMap<(PackageManager, &str), &PackageRecord> = before
		.iter()
		.map(|r| ((r.manager, r.name.as_str()), r))
		.collect();
	let next: BTreeMap<(PackageManager, &str), &PackageRecord> = after
		.iter()
		.map(|r| ((r.manager, r.name.as_str()), r))
		.collect();

	let mut changes = Vec::new();
	for (&key, after_rec) in &next {
		match prev.get(&key) {
			None => changes.push(PackageDelta {
				change: PackageChangeKind::Installed,
				manager: after_rec.manager,
				name: after_rec.name.clone(),
				previous: None,
				version: Some(after_rec.version.clone()),
				source: after_rec.source.clone(),
			}),
			Some(before_rec) if before_rec.version != after_rec.version => {
				changes.push(PackageDelta {
					change: PackageChangeKind::Upgraded,
					manager: after_rec.manager,
					name: after_rec.name.clone(),
					previous: Some(before_rec.version.clone()),
					version: Some(after_rec.version.clone()),
					source: after_rec
						.source
						.clone()
						.or_else(|| before_rec.source.clone()),
				});
			}
			Some(_) => {}
		}
	}
	for (&key, before_rec) in &prev {
		if !next.contains_key(&key) {
			changes.push(PackageDelta {
				change: PackageChangeKind::Removed,
				manager: before_rec.manager,
				name: before_rec.name.clone(),
				previous: Some(before_rec.version.clone()),
				version: None,
				source: before_rec.source.clone(),
			});
		}
	}
	changes
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::symlink;
	use std::process::Command;

	#[test]
	fn dpkg_status_as_symlink_is_refused_and_marks_incomplete() {
		let root = tempfile::tempdir().unwrap();
		let outside = tempfile::tempdir().unwrap();
		let secret = outside.path().join("status");
		fs::write(
			&secret,
			"Package: curl\nStatus: install ok installed\nVersion: 8.0.0-1\n\n",
		)
		.unwrap();
		let dpkg_dir = root.path().join("var/lib/dpkg");
		fs::create_dir_all(&dpkg_dir).unwrap();
		symlink(&secret, dpkg_dir.join("status")).unwrap();

		let inv = inventory(root.path());
		assert!(!inv.complete, "symlinked dpkg/status must fail closed");
		assert!(inv.packages.is_empty());
	}

	#[test]
	fn dpkg_status_as_fifo_is_refused_without_blocking() {
		let root = tempfile::tempdir().unwrap();
		let dpkg_dir = root.path().join("var/lib/dpkg");
		fs::create_dir_all(&dpkg_dir).unwrap();
		let fifo = dpkg_dir.join("status");
		let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
		assert!(status.success(), "mkfifo failed");

		let inv = inventory(root.path());
		assert!(!inv.complete, "FIFO dpkg/status must fail closed");
		assert!(inv.packages.is_empty());
	}

	#[test]
	fn install_upgrade_and_remove_are_reported_once() {
		let root = tempfile::tempdir().unwrap();
		let dpkg_dir = root.path().join("var/lib/dpkg");
		fs::create_dir_all(&dpkg_dir).unwrap();
		let status = dpkg_dir.join("status");

		fs::write(
			&status,
			"Package: base\nStatus: install ok installed\nVersion: 1.0-1\n\n",
		)
		.unwrap();
		let s0 = inventory(root.path());
		assert!(s0.complete);

		// Install curl
		fs::write(
			&status,
			"Package: base\nStatus: install ok installed\nVersion: 1.0-1\n\n\
			 Package: curl\nStatus: install ok installed\nVersion: 7.88.1-1\n\n",
		)
		.unwrap();
		let s1 = inventory(root.path());
		let d1 = diff(&s0.packages, &s1.packages);
		assert_eq!(d1.len(), 1);
		assert_eq!(d1[0].change, PackageChangeKind::Installed);
		assert_eq!(d1[0].name, "curl");
		assert!(diff(&s1.packages, &s1.packages).is_empty());

		// Upgrade curl
		fs::write(
			&status,
			"Package: base\nStatus: install ok installed\nVersion: 1.0-1\n\n\
			 Package: curl\nStatus: install ok installed\nVersion: 7.88.1-2\n\n",
		)
		.unwrap();
		let s2 = inventory(root.path());
		let d2 = diff(&s1.packages, &s2.packages);
		assert_eq!(d2.len(), 1);
		assert_eq!(d2[0].change, PackageChangeKind::Upgraded);
		assert_eq!(d2[0].previous.as_deref(), Some("7.88.1-1"));
		assert_eq!(d2[0].version.as_deref(), Some("7.88.1-2"));

		// Remove curl
		fs::write(
			&status,
			"Package: base\nStatus: install ok installed\nVersion: 1.0-1\n\n",
		)
		.unwrap();
		let s3 = inventory(root.path());
		let d3 = diff(&s2.packages, &s3.packages);
		assert_eq!(d3.len(), 1);
		assert_eq!(d3[0].change, PackageChangeKind::Removed);
		assert_eq!(d3[0].previous.as_deref(), Some("7.88.1-2"));
		assert_eq!(d3[0].version, None);
	}
}
