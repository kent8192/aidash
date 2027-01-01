//! Read OS package databases from an Execution Pod root filesystem and compute
//! deterministic package change deltas (ADR 0295).
//!
//! All parsing is bounded and treats guest-controlled files and command outputs
//! as untrusted: userinfo, query strings, fragments, and control characters are
//! stripped from every source string.

use std::{collections::BTreeMap, fs, io::Read, path::Path};

/// Maximum bytes read from a single dpkg/apk database or apt list file (16 MiB).
const MAX_DB_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum total bytes scanned across `/var/lib/apt/lists` (64 MiB).
const MAX_APT_LISTS_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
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

fn read_bounded(path: &Path, limit: u64) -> Option<String> {
	let file = fs::File::open(path).ok()?;
	let meta = file.metadata().ok()?;
	if !meta.is_file() {
		return None;
	}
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
fn load_apt_sources(rootfs: &Path) -> BTreeMap<(String, String), String> {
	let mut sources = BTreeMap::new();
	let lists_dir = rootfs.join("var/lib/apt/lists");
	let Ok(entries) = fs::read_dir(lists_dir) else {
		return sources;
	};
	let mut files: Vec<_> = entries
		.flatten()
		.filter_map(|entry| {
			let name = entry.file_name().to_string_lossy().into_owned();
			name.ends_with("_Packages").then_some((name, entry.path()))
		})
		.collect();
	files.sort_by(|a, b| a.0.cmp(&b.0));

	let mut budget = MAX_APT_LISTS_TOTAL_BYTES;
	for (file_name, path) in files {
		if budget == 0 {
			break;
		}
		let Some(source) = apt_list_source_from_filename(&file_name) else {
			continue;
		};
		let cap = budget.min(MAX_DB_BYTES);
		let Some(content) = read_bounded(&path, cap) else {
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

fn parse_dpkg_status(
	content: &str,
	apt_sources: &BTreeMap<(String, String), String>,
	out: &mut BTreeMap<(PackageManager, String), PackageRecord>,
) {
	let mut pkg: Option<String> = None;
	let mut ver: Option<String> = None;
	let mut installed = false;
	for line in content.lines().chain(std::iter::once("")) {
		if line.is_empty() {
			if installed && let (Some(name), Some(version)) = (pkg.take(), ver.take()) {
				let source = apt_sources.get(&(name.clone(), version.clone())).cloned();
				out.insert(
					(PackageManager::Dpkg, name.clone()),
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
			installed = false;
			if out.len() >= MAX_PACKAGES {
				break;
			}
			continue;
		}
		if let Some(rest) = line.strip_prefix("Package:") {
			pkg = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("Version:") {
			ver = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("Status:") {
			installed =
				rest.split_whitespace().collect::<Vec<_>>() == ["install", "ok", "installed"];
		}
	}
}

fn load_apk_default_source(rootfs: &Path) -> Option<String> {
	let content = read_bounded(&rootfs.join("etc/apk/repositories"), 64 * 1024)?;
	content
		.lines()
		.map(str::trim)
		.find(|line| !line.is_empty() && !line.starts_with('#'))
		.and_then(sanitize_source)
}

fn parse_apk_installed(
	content: &str,
	default_source: Option<&str>,
	out: &mut BTreeMap<(PackageManager, String), PackageRecord>,
) {
	let mut pkg: Option<String> = None;
	let mut ver: Option<String> = None;
	for line in content.lines().chain(std::iter::once("")) {
		if line.is_empty() {
			if let (Some(name), Some(version)) = (pkg.take(), ver.take()) {
				out.insert(
					(PackageManager::Apk, name.clone()),
					PackageRecord {
						manager: PackageManager::Apk,
						name,
						version,
						source: default_source.map(str::to_owned),
					},
				);
			} else {
				pkg = None;
				ver = None;
			}
			if out.len() >= MAX_PACKAGES {
				break;
			}
			continue;
		}
		if let Some(rest) = line.strip_prefix("P:") {
			pkg = sanitize_token(rest, 128);
		} else if let Some(rest) = line.strip_prefix("V:") {
			ver = sanitize_token(rest, 128);
		}
	}
}

/// Read installed dpkg and apk packages directly from `rootfs` without executing
/// untrusted code in the guest.
pub fn inventory(rootfs: &Path) -> Vec<PackageRecord> {
	let mut map = BTreeMap::new();
	if let Some(dpkg) = read_bounded(&rootfs.join("var/lib/dpkg/status"), MAX_DB_BYTES) {
		let apt_sources = load_apt_sources(rootfs);
		parse_dpkg_status(&dpkg, &apt_sources, &mut map);
	}
	if let Some(apk) = read_bounded(&rootfs.join("lib/apk/db/installed"), MAX_DB_BYTES) {
		let default_source = load_apk_default_source(rootfs);
		parse_apk_installed(&apk, default_source.as_deref(), &mut map);
	}
	map.into_values().collect()
}

/// Parse bounded output of `rpm -qa --qf '%{NAME}\t%{EVR}\t%{VENDOR}\n'`,
/// treating all lines as untrusted guest output.
pub fn parse_rpm_qa(raw: &str) -> Vec<PackageRecord> {
	let slice = if raw.len() > MAX_RPM_OUTPUT_BYTES {
		&raw[..raw.floor_char_boundary(MAX_RPM_OUTPUT_BYTES)]
	} else {
		raw
	};
	let mut map = BTreeMap::new();
	for line in slice.lines() {
		if map.len() >= MAX_PACKAGES {
			break;
		}
		let mut cols = line.splitn(3, '\t');
		let Some(name) = cols.next().and_then(|s| sanitize_token(s, 128)) else {
			continue;
		};
		let Some(version) = cols.next().and_then(|s| sanitize_token(s, 128)) else {
			continue;
		};
		let source = cols
			.next()
			.filter(|s| {
				let t = s.trim();
				!t.is_empty() && t != "(none)"
			})
			.and_then(sanitize_source);
		map.insert(
			(PackageManager::Rpm, name.clone()),
			PackageRecord {
				manager: PackageManager::Rpm,
				name,
				version,
				source,
			},
		);
	}
	map.into_values().collect()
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
