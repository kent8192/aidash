//! Domain rules for package downloads, shared Tenant cache eviction, and OS package diffs
//! (ADR 0295 Slice S5).
use crate::text::text_enum;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;
use url::Url;
use uuid::Uuid;

/// Suffix identifying gateway-terminated plain-HTTP package requests:
/// `http://<origin>.packages.aidash.internal/<path>` -> `https://<origin>/<path>`.
pub const PACKAGES_SUFFIX: &str = ".packages.aidash.internal";

/// Extract the upstream origin host from a `<origin>.packages.aidash.internal` host name.
/// Rejects empty prefixes, IP literals, `aidash.internal`, `*.aidash.internal`, `localhost`,
/// `*.localhost`, and invalid DNS host labels so the package route cannot reach internal names.
pub fn origin_host(host: &str) -> Option<&str> {
	if host.len() <= PACKAGES_SUFFIX.len() || host.len() > 253 || !host.is_ascii() {
		return None;
	}
	let split = host.len() - PACKAGES_SUFFIX.len();
	if !host[split..].eq_ignore_ascii_case(PACKAGES_SUFFIX) {
		return None;
	}
	let origin = &host[..split];
	if !is_valid_origin(origin) {
		return None;
	}
	Some(origin)
}

fn is_valid_origin(origin: &str) -> bool {
	if origin.is_empty()
		|| origin.len() > 253
		|| !origin.is_ascii()
		|| origin.starts_with('.')
		|| origin.ends_with('.')
		|| origin.starts_with('[')
		|| origin.ends_with(']')
	{
		return false;
	}
	// Reject any IPv4/IPv6 literal, including bracketed or numeric shorthand forms.
	if origin.parse::<IpAddr>().is_ok() {
		return false;
	}
	let lower = origin.to_ascii_lowercase();
	if lower == "aidash.internal"
		|| lower.ends_with(".aidash.internal")
		|| lower == "localhost"
		|| lower.ends_with(".localhost")
	{
		return false;
	}
	let mut label_count = 0usize;
	let mut all_numeric_or_hex = true;
	for label in lower.split('.') {
		label_count += 1;
		if !matches!(label.len(), 1..=63)
			|| label.starts_with('-')
			|| label.ends_with('-')
			|| !label
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'-')
		{
			return false;
		}
		if !is_numeric_ip_label(label) {
			all_numeric_or_hex = false;
		}
	}
	// Reject dotted/single numeric forms (e.g. `2130706433`, `0x7f.0.0.1`, `127.1`) that
	// resolvers may interpret as IPv4 literals.
	if all_numeric_or_hex {
		return false;
	}
	// Require a DNS name with at least two labels (e.g. `registry.npmjs.org`).
	label_count >= 2
}

fn is_numeric_ip_label(label: &str) -> bool {
	if let Some(hex) = label.strip_prefix("0x") {
		!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
	} else {
		label.bytes().all(|b| b.is_ascii_digit())
	}
}

text_enum! {
	/// Package ecosystem classified from the origin host and request path.
	pub enum Ecosystem {
		Npm => "npm",
		Pypi => "pypi",
		Deb => "deb",
		File => "file",
	}
}

impl Ecosystem {
	/// Ecosystems eligible for verified Tenant cache sharing.
	pub const fn cacheable(self) -> bool {
		matches!(self, Self::Npm | Self::Pypi | Self::Deb)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
	pub ecosystem: Ecosystem,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fetch {
	Index(Ecosystem),
	Artifact(Artifact),
}

/// Classify a package download request by its upstream origin host and URL path.
pub fn classify(host: &str, path: &str) -> Fetch {
	let host = host.to_ascii_lowercase();
	let path_only = path.split(['?', '#']).next().unwrap_or(path);
	if host == "registry.npmjs.org" {
		if let Some(artifact) = parse_npm_tarball(path_only) {
			return Fetch::Artifact(artifact);
		}
		return Fetch::Index(Ecosystem::Npm);
	}
	if host == "pypi.org" {
		if path_only == "/simple"
			|| path_only.starts_with("/simple/")
			|| path_only.starts_with("/pypi/")
		{
			return Fetch::Index(Ecosystem::Pypi);
		}
		return Fetch::Artifact(Artifact {
			ecosystem: Ecosystem::File,
			name: path_only.to_owned(),
			version: None,
		});
	}
	if host == "files.pythonhosted.org" {
		if let Some(artifact) = parse_pypi_file(path_only) {
			return Fetch::Artifact(artifact);
		}
		return Fetch::Artifact(Artifact {
			ecosystem: Ecosystem::File,
			name: path_only.to_owned(),
			version: None,
		});
	}
	if path_only.contains("/dists/") {
		return Fetch::Index(Ecosystem::Deb);
	}
	if let Some(artifact) = parse_deb_file(path_only) {
		return Fetch::Artifact(artifact);
	}
	Fetch::Artifact(Artifact {
		ecosystem: Ecosystem::File,
		name: path_only.to_owned(),
		version: None,
	})
}

fn parse_npm_tarball(path: &str) -> Option<Artifact> {
	let (left, right) = path.split_once("/-/")?;
	if right.contains('/') {
		return None;
	}
	let stem = right.strip_suffix(".tgz")?;
	let raw_name = left.trim_start_matches('/');
	if raw_name.is_empty() {
		return None;
	}
	// Decode scoped separator `@scope%2Fpkg` or `@scope%2fpkg`.
	let name = raw_name.replace("%2f", "/").replace("%2F", "/");
	let base = name.rsplit_once('/').map_or(name.as_str(), |(_, b)| b);
	let prefix = format!("{base}-");
	let version = stem.strip_prefix(&prefix)?;
	if version.is_empty() {
		return None;
	}
	Some(Artifact {
		ecosystem: Ecosystem::Npm,
		name,
		version: Some(version.to_owned()),
	})
}

fn normalize_pypi_name(raw: &str) -> String {
	let mut out = String::with_capacity(raw.len());
	let mut prev_dash = false;
	for ch in raw.chars() {
		if matches!(ch, '-' | '_' | '.') {
			if !prev_dash {
				out.push('-');
				prev_dash = true;
			}
		} else {
			out.push(ch.to_ascii_lowercase());
			prev_dash = false;
		}
	}
	out
}

fn parse_pypi_file(path: &str) -> Option<Artifact> {
	let filename = path.rsplit('/').next().filter(|s| !s.is_empty())?;
	if let Some(stem) = filename.strip_suffix(".whl") {
		let parts: Vec<&str> = stem.split('-').collect();
		// PEP 427: {distribution}-{version}(-{build})?-{python}-{abi}-{platform}.whl
		if parts.len() < 5 || parts[0].is_empty() || parts[1].is_empty() {
			return None;
		}
		return Some(Artifact {
			ecosystem: Ecosystem::Pypi,
			name: normalize_pypi_name(parts[0]),
			version: Some(parts[1].to_owned()),
		});
	}
	let stem = filename
		.strip_suffix(".tar.gz")
		.or_else(|| filename.strip_suffix(".zip"))
		.or_else(|| filename.strip_suffix(".tar.bz2"))?;
	let (name, version) = stem.rsplit_once('-')?;
	if name.is_empty() || version.is_empty() || !version.bytes().next()?.is_ascii_digit() {
		return None;
	}
	Some(Artifact {
		ecosystem: Ecosystem::Pypi,
		name: normalize_pypi_name(name),
		version: Some(version.to_owned()),
	})
}

fn parse_deb_file(path: &str) -> Option<Artifact> {
	let filename = path.rsplit('/').next().filter(|s| !s.is_empty())?;
	let stem = filename.strip_suffix(".deb")?;
	let mut parts = stem.split('_');
	let name = parts.next().filter(|s| !s.is_empty())?;
	let raw_version = parts.next().filter(|s| !s.is_empty())?;
	let arch = parts.next().filter(|s| !s.is_empty())?;
	if parts.next().is_some() || arch.contains('/') {
		return None;
	}
	// Apt URL-encodes epoch colons (`%3a`) and `+` (`%2b`) in pool filenames.
	let version = raw_version
		.replace("%3a", ":")
		.replace("%3A", ":")
		.replace("%2b", "+")
		.replace("%2B", "+")
		.replace("%7e", "~")
		.replace("%7E", "~");
	Some(Artifact {
		ecosystem: Ecosystem::Deb,
		name: name.to_owned(),
		version: Some(version),
	})
}

/// Strip an optional Debian version epoch (`<digits>:`) so `.deb` filenames can be compared
/// against `/var/lib/dpkg/status` versions.
pub fn deb_version_without_epoch(version: &str) -> &str {
	match version.split_once(':') {
		Some((epoch, rest))
			if !epoch.is_empty()
				&& epoch.bytes().all(|b| b.is_ascii_digit())
				&& !rest.is_empty() =>
		{
			rest
		}
		_ => version,
	}
}

/// Sanitized download URL persisted in `run_package_events` and `package_cache_entries`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedSource {
	pub url: String,
	pub query_dropped: bool,
}

/// Strip userinfo, query string, and fragment from `url` so secrets never enter rows or logs.
pub fn recorded_source(url: &Url) -> RecordedSource {
	let query_dropped = url.query().is_some();
	let mut clean = url.clone();
	let _ = clean.set_username("");
	let _ = clean.set_password(None);
	clean.set_query(None);
	clean.set_fragment(None);
	RecordedSource {
		url: clean.into(),
		query_dropped,
	}
}

/// Upstream integrity verification outcome for a downloaded package artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verification {
	Verified { by: String, integrity: String },
	Unverifiable,
}

impl Verification {
	pub fn verified(by: impl Into<String>, integrity: impl Into<String>) -> Self {
		Self::Verified {
			by: by.into(),
			integrity: integrity.into(),
		}
	}

	pub fn is_verified(&self) -> bool {
		matches!(self, Self::Verified { .. })
	}
}

/// Tenant-shared package cache limits (default 10 GiB, 30 days idle expiry).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachePolicy {
	pub max_bytes: u64,
	pub idle_days: u32,
}

impl CachePolicy {
	pub const DEFAULT_MAX_BYTES: u64 = 10 * (1 << 30);
	pub const DEFAULT_IDLE_DAYS: u32 = 30;
}

impl Default for CachePolicy {
	fn default() -> Self {
		Self {
			max_bytes: Self::DEFAULT_MAX_BYTES,
			idle_days: Self::DEFAULT_IDLE_DAYS,
		}
	}
}

/// Select least-recently-used entries (`last_used_at` ascending, then `id` ascending)
/// to evict before inserting a new entry of `need` bytes under capacity `max`.
pub fn victims(rows: &[(Uuid, u64, DateTime<Utc>)], need: u64, max: u64) -> Vec<Uuid> {
	if need > max {
		return Vec::new();
	}
	let mut total: u64 = rows.iter().fold(0u64, |acc, r| acc.saturating_add(r.1));
	if total.saturating_add(need) <= max {
		return Vec::new();
	}
	let mut ordered: Vec<(Uuid, u64, DateTime<Utc>)> = rows.to_vec();
	ordered.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
	let mut evicted = Vec::new();
	for (id, size, _) in ordered {
		if total.saturating_add(need) <= max {
			break;
		}
		total = total.saturating_sub(size);
		evicted.push(id);
	}
	evicted
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsChange {
	Installed,
	Upgraded,
	Removed,
}

/// Compute OS package transitions between two `name -> version` maps.
/// Both upgrades and downgrades are emitted as [`OsChange::Upgraded`] with both versions.
pub fn os_package_diff(
	before: &BTreeMap<String, String>,
	after: &BTreeMap<String, String>,
) -> Vec<(String, OsChange, Option<String>, Option<String>)> {
	let mut changes = Vec::new();
	for (name, after_version) in after {
		match before.get(name) {
			None => changes.push((
				name.clone(),
				OsChange::Installed,
				None,
				Some(after_version.clone()),
			)),
			Some(before_version) if before_version != after_version => changes.push((
				name.clone(),
				OsChange::Upgraded,
				Some(before_version.clone()),
				Some(after_version.clone()),
			)),
			Some(_) => {}
		}
	}
	for (name, before_version) in before {
		if !after.contains_key(name) {
			changes.push((
				name.clone(),
				OsChange::Removed,
				Some(before_version.clone()),
				None,
			));
		}
	}
	changes
}

#[cfg(test)]
mod tests {
	use super::*;
	use chrono::Duration;

	#[test]
	fn origin_host_accepts_public_names_and_refuses_internal_or_ip_literals() {
		assert_eq!(
			origin_host("registry.npmjs.org.packages.aidash.internal"),
			Some("registry.npmjs.org")
		);
		assert_eq!(
			origin_host("files.pythonhosted.org.PACKAGES.AIDASH.INTERNAL"),
			Some("files.pythonhosted.org")
		);
		assert_eq!(
			origin_host("deb.debian.org.packages.aidash.internal"),
			Some("deb.debian.org")
		);
		for rejected in [
			"",
			".packages.aidash.internal",
			"packages.aidash.internal",
			"registry.npmjs.org",
			"127.0.0.1.packages.aidash.internal",
			"169.254.169.254.packages.aidash.internal",
			"10.0.0.1.packages.aidash.internal",
			"[::1].packages.aidash.internal",
			"::1.packages.aidash.internal",
			"2130706433.packages.aidash.internal",
			"0x7f.0.0.1.packages.aidash.internal",
			"127.1.packages.aidash.internal",
			"aidash.internal.packages.aidash.internal",
			"services.aidash.internal.packages.aidash.internal",
			"api.aidash.internal.packages.aidash.internal",
			"foo.packages.aidash.internal.packages.aidash.internal",
			"localhost.packages.aidash.internal",
			"sub.localhost.packages.aidash.internal",
			"singlelabel.packages.aidash.internal",
			"-bad.example.com.packages.aidash.internal",
			"bad-.example.com.packages.aidash.internal",
			".example.com.packages.aidash.internal",
			"example.com..packages.aidash.internal",
			"user@example.com.packages.aidash.internal",
		] {
			assert_eq!(origin_host(rejected), None, "must reject {rejected:?}");
		}
	}

	#[test]
	fn classify_table_covers_npm_pypi_deb_and_file() {
		assert_eq!(
			classify("registry.npmjs.org", "/lodash/-/lodash-4.17.21.tgz"),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Npm,
				name: "lodash".into(),
				version: Some("4.17.21".into()),
			})
		);
		assert_eq!(
			classify("registry.npmjs.org", "/@scope/pkg/-/pkg-1.2.3-beta.1.tgz"),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Npm,
				name: "@scope/pkg".into(),
				version: Some("1.2.3-beta.1".into()),
			})
		);
		assert_eq!(
			classify("registry.npmjs.org", "/@scope%2Fpkg/-/pkg-2.0.0.tgz"),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Npm,
				name: "@scope/pkg".into(),
				version: Some("2.0.0".into()),
			})
		);
		assert_eq!(
			classify("registry.npmjs.org", "/lodash"),
			Fetch::Index(Ecosystem::Npm)
		);
		assert_eq!(
			classify("pypi.org", "/simple/requests/"),
			Fetch::Index(Ecosystem::Pypi)
		);
		assert_eq!(
			classify("pypi.org", "/pypi/requests/2.32.3/json"),
			Fetch::Index(Ecosystem::Pypi)
		);
		assert_eq!(
			classify(
				"files.pythonhosted.org",
				"/packages/ab/cd/my_pkg-1.2.3-py3-none-any.whl"
			),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Pypi,
				name: "my-pkg".into(),
				version: Some("1.2.3".into()),
			})
		);
		assert_eq!(
			classify(
				"files.pythonhosted.org",
				"/packages/ab/cd/python-dateutil-2.9.0.post0.tar.gz"
			),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Pypi,
				name: "python-dateutil".into(),
				version: Some("2.9.0.post0".into()),
			})
		);
		assert_eq!(
			classify(
				"deb.debian.org",
				"/debian/dists/bookworm/main/binary-amd64/Packages.gz"
			),
			Fetch::Index(Ecosystem::Deb)
		);
		assert_eq!(
			classify(
				"deb.debian.org",
				"/debian/pool/main/c/curl/curl_7.88.1-10+deb12u8_amd64.deb"
			),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Deb,
				name: "curl".into(),
				version: Some("7.88.1-10+deb12u8".into()),
			})
		);
		assert_eq!(
			classify(
				"deb.debian.org",
				"/debian/pool/main/g/git/git_1%3a2.39.5-0+deb12u1_amd64.deb"
			),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::Deb,
				name: "git".into(),
				version: Some("1:2.39.5-0+deb12u1".into()),
			})
		);
		assert_eq!(
			classify("github.com", "/org/repo/releases/download/v1/tool.tar.gz"),
			Fetch::Artifact(Artifact {
				ecosystem: Ecosystem::File,
				name: "/org/repo/releases/download/v1/tool.tar.gz".into(),
				version: None,
			})
		);
	}

	#[test]
	fn recorded_source_drops_userinfo_query_and_fragment() {
		let url = Url::parse("https://user:secret@example.com/pkg/a.tgz?token=xyz#frag").unwrap();
		let recorded = recorded_source(&url);
		assert_eq!(recorded.url, "https://example.com/pkg/a.tgz");
		assert!(recorded.query_dropped);

		let plain = Url::parse("https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz").unwrap();
		let recorded = recorded_source(&plain);
		assert_eq!(
			recorded.url,
			"https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz"
		);
		assert!(!recorded.query_dropped);
	}

	#[test]
	fn victims_evicts_oldest_then_lowest_id_until_need_fits() {
		let t0 = Utc::now();
		let id1 = Uuid::from_u128(1);
		let id2 = Uuid::from_u128(2);
		let id3 = Uuid::from_u128(3);
		let rows = vec![
			(id3, 40, t0 + Duration::seconds(10)),
			(id2, 30, t0),
			(id1, 30, t0),
		];
		// Total is 100, need 50, max 100 -> must free >= 50: id1 (30) then id2 (30).
		assert_eq!(victims(&rows, 50, 100), vec![id1, id2]);
		// Total 100, need 20, max 100 -> only id1 (30) needed.
		assert_eq!(victims(&rows, 20, 100), vec![id1]);
		// Already fits -> empty.
		assert_eq!(victims(&rows, 10, 120), Vec::<Uuid>::new());
		// Single item larger than max -> empty (caller skips caching).
		assert_eq!(victims(&rows, 101, 100), Vec::<Uuid>::new());
	}

	#[test]
	fn os_package_diff_handles_install_upgrade_downgrade_remove_and_epoch() {
		let before = BTreeMap::from([
			("curl".into(), "7.88.1-1".into()),
			("git".into(), "1:2.40.0-1".into()),
			("nano".into(), "7.2-1".into()),
		]);
		let after = BTreeMap::from([
			("curl".into(), "7.88.1-2".into()),
			("git".into(), "1:2.39.5-1".into()), // downgrade -> Upgraded with both versions
			("jq".into(), "1.6-2".into()),
		]);
		let diff = os_package_diff(&before, &after);
		assert_eq!(
			diff,
			vec![
				(
					"curl".into(),
					OsChange::Upgraded,
					Some("7.88.1-1".into()),
					Some("7.88.1-2".into())
				),
				(
					"git".into(),
					OsChange::Upgraded,
					Some("1:2.40.0-1".into()),
					Some("1:2.39.5-1".into())
				),
				("jq".into(), OsChange::Installed, None, Some("1.6-2".into())),
				("nano".into(), OsChange::Removed, Some("7.2-1".into()), None),
			]
		);
		assert_eq!(
			deb_version_without_epoch("1:2.39.5-0+deb12u1"),
			"2.39.5-0+deb12u1"
		);
		assert_eq!(deb_version_without_epoch("7.88.1-10"), "7.88.1-10");
	}
}
