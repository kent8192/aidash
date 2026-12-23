//! Registration-time dependency locks and bundles for Script tools (#1657 d5, d31).
//!
//! Dependencies are fetched once, at registration, and stored as one immutable
//! bundle per ecosystem. Native code absent from the base image is refused
//! before the version can register.

use crate::{Error, Result};
use aidash_application::ports::registry::{ScriptPackage, ScriptPackages};
use aidash_application::script_tools::protocol::ScriptArtifact;
use aidash_domain::tool::script::{ScriptDependency, ScriptLanguage};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// PEP 503-normalized Python packages compiled into `runner/requirements.in`
/// and available in the base Execution Pod image.
pub const BASE_IMAGE_PYTHON_PACKAGES: &[&str] = &[
	"defusedxml",
	"ipykernel",
	"jupyter-client",
	"lxml",
	"markitdown",
	"matplotlib",
	"numpy",
	"openpyxl",
	"pandas",
	"pypdf",
	"python-docx",
	"python-pptx",
	"pyyaml",
	"reportlab",
];

/// Deno / npm packages known to ship inside the base image runtime (none with
/// native addons beyond what the runtime embeds).
pub const BASE_IMAGE_DENO_PACKAGES: &[&str] = &[];

const PYTHON_ECOSYSTEMS: &[&str] = &["pypi"];
const DENO_ECOSYSTEMS: &[&str] = &["jsr", "npm"];

/// The dependency files one version may bring. Every command carries them to
/// the Runner, so they stay small.
const MAX_DEPENDENCY_BYTES: usize = 16 * 1024 * 1024;

const NATIVE_EXTENSIONS: &[&str] = &[".so", ".pyd", ".dylib", ".dll", ".node", ".exe", ".a"];

/// Canonical validated lock summary for one package ecosystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDependencyLock {
	pub ecosystem: String,
	pub lock_digest: String,
	pub packages: Vec<ScriptDependency>,
}

/// The dependency files of one ecosystem, as they are stored and later sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bundle {
	pub ecosystem: String,
	pub lock_digest: String,
	/// Lowercase hexadecimal SHA-256 of `bytes`.
	pub digest: String,
	/// JSON of the bundle's [`ScriptArtifact`]s, ordered by package.
	pub bytes: Vec<u8>,
	pub artifacts: Vec<ScriptArtifact>,
}

/// Normalizes a Python package identifier according to PEP 503.
pub fn normalize_package_name(ecosystem: &str, name: &str) -> String {
	let lower = name.trim().to_ascii_lowercase();
	if PYTHON_ECOSYSTEMS.contains(&ecosystem) {
		let mut normalized = String::with_capacity(lower.len());
		let mut prev_dash = false;
		for ch in lower.chars() {
			if matches!(ch, '-' | '_' | '.') {
				if !prev_dash {
					normalized.push('-');
					prev_dash = true;
				}
			} else {
				normalized.push(ch);
				prev_dash = false;
			}
		}
		normalized
	} else {
		lower
	}
}

/// Returns whether `package` is compiled into the base image for `ecosystem`.
pub fn is_in_base_image(ecosystem: &str, name: &str) -> bool {
	let normalized = normalize_package_name(ecosystem, name);
	if PYTHON_ECOSYSTEMS.contains(&ecosystem) {
		BASE_IMAGE_PYTHON_PACKAGES.contains(&normalized.as_str())
	} else if DENO_ECOSYSTEMS.contains(&ecosystem) {
		BASE_IMAGE_DENO_PACKAGES.contains(&normalized.as_str())
	} else {
		false
	}
}

fn validate_ecosystem_for_language(language: ScriptLanguage, ecosystem: &str) -> Result<()> {
	match language {
		ScriptLanguage::Python if PYTHON_ECOSYSTEMS.contains(&ecosystem) => Ok(()),
		ScriptLanguage::TypeScript if DENO_ECOSYSTEMS.contains(&ecosystem) => Ok(()),
		ScriptLanguage::Shell => Err(Error::Invalid(
			"shell Script tools cannot declare package dependencies; use base image binaries only"
				.into(),
		)),
		_ => Err(Error::Invalid(format!(
			"dependency ecosystem '{ecosystem}' is not valid for {} Script tools",
			language.as_str()
		))),
	}
}

fn has_native_extension(path: &str) -> bool {
	let lower = path.to_ascii_lowercase();
	// Reject versioned shared objects like `libfoo.so.1.2`.
	if lower.contains(".so.") {
		return true;
	}
	NATIVE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn is_non_pure_python_wheel(filename: &str) -> bool {
	let lower = filename.to_ascii_lowercase();
	if let Some(stem) = lower.strip_suffix(".whl") {
		let parts: Vec<&str> = stem.split('-').collect();
		if parts.len() >= 5 {
			let abi = parts[parts.len() - 2];
			let platform = parts[parts.len() - 1];
			return abi != "none" || platform != "any";
		}
	}
	// A source distribution runs its own build, which nothing here does.
	true
}

/// Refuses native code in a package the base image does not have.
fn validate_artifact(artifact: &ScriptDependency, package: &ScriptPackage) -> Result<()> {
	let ecosystem = artifact.ecosystem.as_str();
	if package.filename.trim().is_empty() || package.filename.contains(['\0', '/', '\\']) {
		return Err(Error::Invalid(format!(
			"script dependency '{}' has an empty or invalid artifact filename",
			artifact.name
		)));
	}
	if package.entries.is_empty() {
		return Err(Error::Unprocessable(format!(
			"script dependency '{}@{}' holds no files",
			artifact.name, artifact.version
		)));
	}
	if package.native {
		return Err(Error::Unprocessable(format!(
			"script dependency '{}@{}' ({}) contains native binary code absent from the base image",
			artifact.name, artifact.version, package.filename
		)));
	}
	if PYTHON_ECOSYSTEMS.contains(&ecosystem) && is_non_pure_python_wheel(&package.filename) {
		return Err(Error::Unprocessable(format!(
			"Python dependency '{}@{}' wheel '{}' contains platform-specific native code absent from the base image",
			artifact.name, artifact.version, package.filename
		)));
	}
	if has_native_extension(&package.filename) {
		return Err(Error::Unprocessable(format!(
			"script dependency '{}@{}' artifact '{}' is a native library absent from the base image",
			artifact.name, artifact.version, package.filename
		)));
	}
	for entry in &package.entries {
		if has_native_extension(entry) {
			return Err(Error::Unprocessable(format!(
				"script dependency '{}@{}' contains native file '{entry}' absent from the base image",
				artifact.name, artifact.version
			)));
		}
		if DENO_ECOSYSTEMS.contains(&ecosystem) {
			let lower = entry.to_ascii_lowercase();
			if lower.ends_with("binding.gyp") || lower.ends_with(".gypi") {
				return Err(Error::Unprocessable(format!(
					"npm/Deno dependency '{}@{}' requires native addon compilation ('{entry}') absent from the base image",
					artifact.name, artifact.version
				)));
			}
		}
		if PYTHON_ECOSYSTEMS.contains(&ecosystem) {
			let lower = entry.to_ascii_lowercase();
			if lower.ends_with(".c")
				|| lower.ends_with(".cc")
				|| lower.ends_with(".cpp")
				|| lower.ends_with(".pyx")
				|| lower.ends_with(".rs")
			{
				return Err(Error::Unprocessable(format!(
					"Python dependency '{}@{}' contains native source '{entry}' requiring compilation absent from the base image",
					artifact.name, artifact.version
				)));
			}
		}
	}
	Ok(())
}

/// Computes a deterministic `sha256:<hex>` digest over canonically sorted
/// dependency entries for one ecosystem.
pub fn compute_lock_digest(ecosystem: &str, packages: &[ScriptDependency]) -> String {
	let mut canonical: Vec<(&str, String, &str, &str, &str)> = packages
		.iter()
		.map(|dep| {
			(
				ecosystem,
				normalize_package_name(ecosystem, &dep.name),
				dep.version.as_str(),
				dep.sha256.as_deref().unwrap_or(""),
				dep.integrity.as_deref().unwrap_or(""),
			)
		})
		.collect();
	canonical.sort();
	let mut hasher = Sha256::new();
	hasher.update(b"aidash-script-deps-v1\n");
	for (eco, name, version, sha256, integrity) in canonical {
		hasher.update(eco.as_bytes());
		hasher.update(b"\0");
		hasher.update(name.as_bytes());
		hasher.update(b"\0");
		hasher.update(version.as_bytes());
		hasher.update(b"\0");
		hasher.update(sha256.as_bytes());
		hasher.update(b"\0");
		hasher.update(integrity.as_bytes());
		hasher.update(b"\n");
	}
	let digest = hasher.finalize();
	let mut hex = String::with_capacity(7 + digest.len() * 2);
	hex.push_str("sha256:");
	for byte in digest {
		use std::fmt::Write as _;
		let _ = write!(hex, "{byte:02x}");
	}
	hex
}

/// Checks a Script tool's declared dependencies and returns one lock per
/// ecosystem, with its packages in a fixed order.
pub fn validate_dependencies(
	language: ScriptLanguage,
	dependencies: &[ScriptDependency],
) -> Result<Vec<ValidatedDependencyLock>> {
	let mut seen = BTreeSet::new();
	let mut by_ecosystem: BTreeMap<String, Vec<ScriptDependency>> = BTreeMap::new();
	for dep in dependencies {
		dep.validate()?;
		let ecosystem = dep.ecosystem.as_str();
		validate_ecosystem_for_language(language, ecosystem)?;
		if !seen.insert((
			ecosystem.to_owned(),
			normalize_package_name(ecosystem, &dep.name),
		)) {
			return Err(Error::Invalid(format!(
				"duplicate script dependency '{}' in ecosystem '{ecosystem}'",
				dep.name
			)));
		}
		if !is_in_base_image(ecosystem, &dep.name) {
			if PYTHON_ECOSYSTEMS.contains(&ecosystem) && dep.sha256.is_none() {
				return Err(Error::Invalid(format!(
					"Python dependency '{}@{}' must pin a sha256 digest",
					dep.name, dep.version
				)));
			}
			if dep.integrity.is_none() && dep.sha256.is_none() {
				return Err(Error::Invalid(format!(
					"Deno/npm dependency '{}@{}' must pin an integrity or sha256 digest",
					dep.name, dep.version
				)));
			}
		}
		by_ecosystem
			.entry(ecosystem.to_owned())
			.or_default()
			.push(dep.clone());
	}
	Ok(by_ecosystem
		.into_iter()
		.map(|(ecosystem, mut packages)| {
			packages.sort_by_cached_key(|dep| normalize_package_name(&ecosystem, &dep.name));
			ValidatedDependencyLock {
				lock_digest: compute_lock_digest(&ecosystem, &packages),
				ecosystem,
				packages,
			}
		})
		.collect())
}

/// Fetches every package the base image does not have and builds one bundle
/// per lock. A package that cannot be fetched and verified refuses the version.
pub(crate) async fn fetch_bundles(
	outside: &mut aidash_application::OutsideTx,
	source: &dyn ScriptPackages,
	locks: Vec<ValidatedDependencyLock>,
) -> Result<Vec<Bundle>> {
	let mut left = MAX_DEPENDENCY_BYTES;
	let mut bundles = Vec::with_capacity(locks.len());
	for lock in locks {
		let mut artifacts = Vec::with_capacity(lock.packages.len());
		for dep in &lock.packages {
			if is_in_base_image(&lock.ecosystem, &dep.name) {
				continue;
			}
			let package = crate::database::provider_io::dispatch(outside, async || {
				source.fetch(dep, left).await
			})
			.await?;
			left = left.checked_sub(package.bytes.len()).ok_or_else(|| {
				Error::Unprocessable(format!(
					"script dependencies exceed {MAX_DEPENDENCY_BYTES} bytes"
				))
			})?;
			validate_artifact(dep, &package)?;
			artifacts.push(ScriptArtifact {
				ecosystem: lock.ecosystem.clone(),
				name: dep.name.clone(),
				version: dep.version.clone(),
				filename: package.filename,
				size: package.bytes.len() as u64,
				digest: aidash_domain::digest::raw_hex_sha256(&package.bytes),
				data: base64::engine::general_purpose::STANDARD.encode(&package.bytes),
			});
		}
		let bytes = serde_json::to_vec(&artifacts)?;
		bundles.push(Bundle {
			ecosystem: lock.ecosystem,
			lock_digest: lock.lock_digest,
			digest: aidash_domain::digest::raw_hex_sha256(&bytes),
			bytes,
			artifacts,
		});
	}
	Ok(bundles)
}

/// Reads a stored bundle back and checks that it still holds exactly the
/// packages the version declares.
pub(crate) fn open_bundle(
	lock: &ValidatedDependencyLock,
	digest: &str,
	bytes: &[u8],
) -> Result<Vec<ScriptArtifact>> {
	let damaged =
		|| Error::Conflict("script tool dependency bundle does not match its lock".into());
	if aidash_domain::digest::raw_hex_sha256(bytes) != digest {
		return Err(damaged());
	}
	let artifacts: Vec<ScriptArtifact> = serde_json::from_slice(bytes)?;
	let expected = lock
		.packages
		.iter()
		.filter(|dep| !is_in_base_image(&lock.ecosystem, &dep.name))
		.map(|dep| (dep.name.as_str(), dep.version.as_str()));
	if artifacts
		.iter()
		.map(|artifact| (artifact.name.as_str(), artifact.version.as_str()))
		.eq(expected)
	{
		Ok(artifacts)
	} else {
		Err(damaged())
	}
}

#[cfg(test)]
mod tests;
