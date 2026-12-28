//! Built-in Tenant App package registry loader (#1658 d25, d26, d33).
//!
//! Discovers built-in packages shipped under `apps/builtin/<dir>/` (starting
//! with `collection-view`, and automatically picking up `reports` in Stage 4
//! without code changes).
use crate::{Error, Result};
use aidash_application::apps::{ValidatedPackage, validate_package_bundle};
use aidash_domain::apps::{
	AppDutyTemplate, AppManifest, AppSource, DEFAULT_CDN_ALLOWLIST, is_safe_relative_path,
};
use aidash_domain::registry::Entry;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use uuid::Uuid;

/// Directory holding built-in Tenant App packages, from the repository root.
pub const DEFAULT_BUILTIN_APPS_DIR: &str = "apps/builtin";

/// Default relative directory holding the modular Tenant App starter template.
pub const DEFAULT_APP_TEMPLATE_DIR: &str = "apps/template";

/// Loaded and validated built-in app package, including its `static/` assets.
#[derive(Debug, Clone)]
pub struct BuiltinAppPackage {
	pub version_id: Uuid,
	pub manifest: AppManifest,
	pub files: Vec<String>,
	pub effective_effects: aidash_domain::app_api::DeclaredEffects,
	pub manifest_digest: String,
	pub root_dir: PathBuf,
	pub static_files: BTreeMap<String, Vec<u8>>,
}

impl BuiltinAppPackage {
	/// Resolves a relative request path under the package's `static/` directory.
	///
	/// Accepts either `/static/<rel>` or `<rel>`, rejects path traversal and
	/// reserved `_aidash` prefixes, and returns `(media_type, bytes)`.
	pub fn static_asset(&self, request_path: &str) -> Option<(String, Vec<u8>)> {
		let trimmed = request_path.split(['?', '#']).next().unwrap_or("");
		let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
		let prefix = format!("{}/", self.manifest.static_dir);
		let rel = trimmed.strip_prefix(&prefix).unwrap_or(trimmed);
		if !is_safe_relative_path(rel)
			|| rel == "_aidash"
			|| rel.starts_with("_aidash/")
			|| rel == "__aidash"
			|| rel.starts_with("__aidash/")
		{
			return None;
		}
		let bytes = self.static_files.get(rel)?.clone();
		let media_type = mime_guess::from_path(rel)
			.first_or_octet_stream()
			.essence_str()
			.to_owned();
		Some((media_type, bytes))
	}

	/// Reads a text file of this package from disk inside `self.root_dir`.
	pub fn read_text(&self, path: &str) -> Result<String> {
		if !is_safe_relative_path(path) {
			return Err(Error::Invalid(format!("unsafe package file path '{path}'")));
		}
		let joined = safe_join(&self.root_dir, path)?;
		fs::read_to_string(&joined).map_err(|error| {
			Error::Invalid(format!(
				"failed to read '{path}' of '{}': {error}",
				self.manifest.id
			))
		})
	}

	/// Reads every non-cache file in this package as UTF-8 text (or `base64:<bytes>`
	/// for binary assets), suitable for scaffolding or customizing an existing app.
	pub fn read_all_files(&self) -> Result<BTreeMap<String, String>> {
		let mut out = BTreeMap::new();
		for file in &self.files {
			if file.starts_with("__pycache__/") || file.contains("/__pycache__/") {
				continue;
			}
			let joined = safe_join(&self.root_dir, file)?;
			let bytes = fs::read(&joined).map_err(|error| {
				Error::Invalid(format!(
					"failed to read package file '{file}' in '{}': {error}",
					self.root_dir.display()
				))
			})?;
			let encoded = match String::from_utf8(bytes) {
				Ok(text) => text,
				Err(err) => format!("base64:{}", STANDARD.encode(err.into_bytes())),
			};
			out.insert(file.clone(), encoded);
		}
		Ok(out)
	}
}

/// Returns the default CDN allowlist as owned strings.
pub fn default_cdn_allowlist() -> Vec<String> {
	DEFAULT_CDN_ALLOWLIST
		.iter()
		.map(|host| (*host).to_owned())
		.collect()
}

/// Computes a deterministic UUID for one `(app_id, version)` built-in package
/// so its identity stays stable across restarts without extra tables.
pub fn builtin_version_id(app_id: &str, version: &str) -> Uuid {
	stable_id(&format!("aidash:builtin:{app_id}@{version}"))
}

/// A UUID that is always the same for `name`.
pub(super) fn stable_id(name: &str) -> Uuid {
	let digest = Sha256::digest(name.as_bytes());
	let mut bytes = [0_u8; 16];
	bytes.copy_from_slice(&digest[..16]);
	// Stamp RFC 4122 version/variant bits on the deterministic hash digest.
	bytes[6] = (bytes[6] & 0x0f) | 0x40;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	Uuid::from_bytes(bytes)
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
	if !is_safe_relative_path(relative) {
		return Err(Error::Invalid(format!("unsafe package path '{relative}'")));
	}
	let mut out = root.to_path_buf();
	for part in Path::new(relative).components() {
		match part {
			Component::Normal(segment) => out.push(segment),
			_ => {
				return Err(Error::Invalid(format!(
					"package path '{relative}' escapes package root"
				)));
			}
		}
	}
	Ok(out)
}

/// Recursively collects sorted relative POSIX file paths inside `dir`, refusing symlinks.
pub fn collect_package_files(dir: &Path) -> Result<Vec<String>> {
	let mut out = Vec::new();
	walk_dir(dir, dir, &mut out)?;
	out.sort();
	Ok(out)
}

fn walk_dir(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<()> {
	let entries = fs::read_dir(current).map_err(|error| {
		Error::Invalid(format!(
			"failed to read package directory '{}': {error}",
			current.display()
		))
	})?;
	for entry in entries {
		let entry = entry.map_err(|error| {
			Error::Invalid(format!(
				"failed to inspect package entry in '{}': {error}",
				current.display()
			))
		})?;
		let file_type = entry.file_type().map_err(|error| {
			Error::Invalid(format!(
				"failed to read file type for '{}': {error}",
				entry.path().display()
			))
		})?;
		if file_type.is_symlink() {
			return Err(Error::Invalid(format!(
				"symlinks are not permitted in app packages: '{}'",
				entry.path().display()
			)));
		}
		let path = entry.path();
		if file_type.is_dir() {
			walk_dir(root, &path, out)?;
		} else if file_type.is_file() {
			let rel = path.strip_prefix(root).map_err(|_| {
				Error::Invalid(format!(
					"package file '{}' escapes root '{}'",
					path.display(),
					root.display()
				))
			})?;
			let mut parts = Vec::new();
			for component in rel.components() {
				let Component::Normal(segment) = component else {
					return Err(Error::Invalid(format!(
						"invalid path component in '{}'",
						rel.display()
					)));
				};
				let text = segment.to_str().ok_or_else(|| {
					Error::Invalid(format!("non-UTF-8 path in '{}'", rel.display()))
				})?;
				parts.push(text);
			}
			let posix = parts.join("/");
			if !is_safe_relative_path(&posix) {
				return Err(Error::Invalid(format!(
					"unsafe relative package path '{posix}'"
				)));
			}
			out.push(posix);
		}
	}
	Ok(())
}

/// Loads and validates one app package directory with the expected `AppSource`.
pub fn load_package_from_dir(
	dir: &Path,
	cdn_allowlist: &[String],
	expected_source: AppSource,
) -> Result<BuiltinAppPackage> {
	let manifest_path = dir.join("app.json");
	let raw = fs::read_to_string(&manifest_path).map_err(|error| {
		Error::Invalid(format!(
			"failed to read manifest '{}': {error}",
			manifest_path.display()
		))
	})?;
	let manifest: AppManifest = serde_json::from_str(&raw).map_err(|error| {
		Error::Invalid(format!(
			"failed to parse manifest '{}': {error}",
			manifest_path.display()
		))
	})?;
	let files = collect_package_files(dir)?;
	let ValidatedPackage {
		manifest,
		files,
		effective_effects,
		manifest_digest,
		..
	} = validate_package_bundle(&manifest, &files, cdn_allowlist, expected_source)?;

	let static_prefix = format!("{}/", manifest.static_dir);
	let mut static_files = BTreeMap::new();
	for file in &files {
		if let Some(rel) = file.strip_prefix(&static_prefix) {
			let full = safe_join(dir, file)?;
			let bytes = fs::read(&full).map_err(|error| {
				Error::Invalid(format!(
					"failed to read static asset '{file}' in '{}': {error}",
					dir.display()
				))
			})?;
			static_files.insert(rel.to_owned(), bytes);
		}
	}

	let version_id = builtin_version_id(&manifest.id, &manifest.version);
	let package = BuiltinAppPackage {
		version_id,
		manifest,
		files,
		effective_effects,
		manifest_digest,
		root_dir: dir.to_path_buf(),
		static_files,
	};
	AppDutyTemplate::read_all(&package.manifest, |path| {
		package
			.read_text(path)
			.map_err(|error| aidash_domain::Error::Invalid(error.to_string()))
	})?;
	Ok(package)
}

/// Loads and validates one built-in app package directory.
pub fn load_from_dir(dir: &Path, cdn_allowlist: &[String]) -> Result<BuiltinAppPackage> {
	load_package_from_dir(dir, cdn_allowlist, AppSource::Builtin)
}

/// Loads the modular starter Tenant App template from `apps/template/`.
pub fn load_template_package() -> Result<BuiltinAppPackage> {
	let candidates: Vec<PathBuf> = std::env::var("AIDASH_APP_TEMPLATE_DIR")
		.ok()
		.filter(|val| !val.trim().is_empty())
		.map(PathBuf::from)
		.into_iter()
		.chain([
			PathBuf::from(DEFAULT_APP_TEMPLATE_DIR),
			PathBuf::from("..").join(DEFAULT_APP_TEMPLATE_DIR),
		])
		.collect();
	for dir in &candidates {
		if dir.join("app.json").is_file() {
			return load_package_from_dir(dir, &default_cdn_allowlist(), AppSource::Marketplace);
		}
	}
	Err(Error::NotFound(format!(
		"Tenant App template directory '{DEFAULT_APP_TEMPLATE_DIR}' was not found"
	)))
}

/// Discovers and validates all built-in app packages under `base_dir`.
///
/// Returns an empty vector if `base_dir` does not exist yet (for example on a
/// branch before the built-in package tree is merged). Any directory that
/// contains `app.json` is validated strictly.
pub fn load_builtins(base_dir: &Path, cdn_allowlist: &[String]) -> Result<Vec<BuiltinAppPackage>> {
	if !base_dir.is_dir() {
		tracing::debug!(
			dir = %base_dir.display(),
			"built-in apps directory absent; loading zero built-in packages"
		);
		return Ok(Vec::new());
	}
	let mut candidates = Vec::new();
	let entries = fs::read_dir(base_dir).map_err(|error| {
		Error::Invalid(format!(
			"failed to read built-in apps directory '{}': {error}",
			base_dir.display()
		))
	})?;
	for entry in entries {
		let entry = entry.map_err(|error| {
			Error::Invalid(format!(
				"failed to inspect built-in apps entry in '{}': {error}",
				base_dir.display()
			))
		})?;
		let path = entry.path();
		if path.is_dir() && path.join("app.json").is_file() {
			candidates.push(path);
		}
	}
	candidates.sort();
	let mut packages = Vec::with_capacity(candidates.len());
	for dir in candidates {
		packages.push(load_from_dir(&dir, cdn_allowlist)?);
	}
	Ok(packages)
}

/// The built-in apps of this release, read once. `AIDASH_BUILTIN_APPS_DIR` names
/// another directory. A release without them is broken, so their absence is an error.
pub fn shipped() -> Result<&'static [BuiltinAppPackage]> {
	static SHIPPED: OnceLock<Vec<BuiltinAppPackage>> = OnceLock::new();
	if let Some(packages) = SHIPPED.get() {
		return Ok(packages);
	}
	let directory = std::env::var("AIDASH_BUILTIN_APPS_DIR")
		.ok()
		.filter(|value| !value.trim().is_empty())
		.map(PathBuf::from)
		.into_iter()
		.chain([
			PathBuf::from(DEFAULT_BUILTIN_APPS_DIR),
			PathBuf::from("..").join(DEFAULT_BUILTIN_APPS_DIR),
		])
		.find(|directory| directory.is_dir())
		.ok_or_else(|| {
			Error::Internal(format!(
				"the built-in apps directory '{DEFAULT_BUILTIN_APPS_DIR}' was not found"
			))
		})?;
	let packages = load_builtins(&directory, &default_cdn_allowlist())?;
	Ok(SHIPPED.get_or_init(|| packages))
}

/// The Registry definitions of every bundled Script tool of `packages` (#1657 d30).
pub fn bundled_tool_entries(
	packages: &[BuiltinAppPackage],
	deployment: &str,
) -> Result<Vec<Entry>> {
	let mut entries = Vec::new();
	for package in packages {
		let mut sources = BTreeMap::new();
		for tool in &package.manifest.bundled_tools {
			sources.insert(tool.entry.as_str(), package.read_text(&tool.entry)?);
		}
		entries.extend(aidash_application::apps::bundled_tool_entries(
			&package.manifest,
			deployment,
			|path| sources.get(path).cloned(),
		)?);
	}
	Ok(entries)
}

/// Finds a built-in package by `app_id`.
pub fn find_builtin<'a>(
	packages: &'a [BuiltinAppPackage],
	app_id: &str,
) -> Option<&'a BuiltinAppPackage> {
	packages.iter().find(|pkg| pkg.manifest.id == app_id)
}
