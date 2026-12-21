//! Registration-time dependency lock validation and digest computation for
//! Script tools (#1657 d5, d31).
//!
//! Dependencies are fetched and pinned once at registration time. Any native
//! binary or compiled extension absent from the Execution Pod / App Pod base
//! image is refused deterministically before the version can register.

use crate::{Error, Result};
use aidash_domain::tool::script::{ScriptDependency, ScriptLanguage};
use serde::{Deserialize, Serialize};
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

const PYTHON_ECOSYSTEMS: &[&str] = &["pypi", "python"];
const DENO_ECOSYSTEMS: &[&str] = &["jsr", "npm", "deno"];

const NATIVE_EXTENSIONS: &[&str] = &[".so", ".pyd", ".dylib", ".dll", ".node", ".exe", ".a"];

/// Metadata describing one fetched dependency artifact inspected during
/// registration-time lock verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyArtifact {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	/// Archive or wheel filename (for example `foo-1.0.0-py3-none-any.whl`).
	pub filename: String,
	/// File entries contained inside the fetched archive, if inspected.
	#[serde(default)]
	pub archive_entries: Vec<String>,
	/// Explicit native-binary flag set by the fetcher when ELF/Mach-O/PE headers are seen.
	#[serde(default)]
	pub has_native_binary: bool,
}

/// Canonical validated lock summary for one package ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedDependencyLock {
	pub ecosystem: String,
	pub lock_digest: String,
	pub packages: Vec<ScriptDependency>,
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
		return true;
	}
	// Source distributions (.tar.gz/.zip) require inspection of `archive_entries`
	// and may carry C/Rust build scripts; only reject known native extensions here.
	false
}

/// Validates a single fetched artifact, rejecting native binaries or compiled
/// extensions for any package absent from the base image allowlist.
pub fn validate_artifact(language: ScriptLanguage, artifact: &DependencyArtifact) -> Result<()> {
	let ecosystem = artifact.ecosystem.to_ascii_lowercase();
	validate_ecosystem_for_language(language, &ecosystem)?;
	if artifact.filename.trim().is_empty() || artifact.filename.contains('\0') {
		return Err(Error::Invalid(format!(
			"script dependency '{}' has an empty or invalid artifact filename",
			artifact.name
		)));
	}
	if is_in_base_image(&ecosystem, &artifact.name) {
		return Ok(());
	}
	if artifact.has_native_binary {
		return Err(Error::Unprocessable(format!(
			"script dependency '{}@{}' ({}) contains native binary code absent from the base image",
			artifact.name, artifact.version, artifact.filename
		)));
	}
	if PYTHON_ECOSYSTEMS.contains(&ecosystem.as_str())
		&& is_non_pure_python_wheel(&artifact.filename)
	{
		return Err(Error::Unprocessable(format!(
			"Python dependency '{}@{}' wheel '{}' contains platform-specific native code absent from the base image",
			artifact.name, artifact.version, artifact.filename
		)));
	}
	if has_native_extension(&artifact.filename) {
		return Err(Error::Unprocessable(format!(
			"script dependency '{}@{}' artifact '{}' is a native library absent from the base image",
			artifact.name, artifact.version, artifact.filename
		)));
	}
	for entry in &artifact.archive_entries {
		if has_native_extension(entry) {
			return Err(Error::Unprocessable(format!(
				"script dependency '{}@{}' contains native file '{entry}' absent from the base image",
				artifact.name, artifact.version
			)));
		}
		if DENO_ECOSYSTEMS.contains(&ecosystem.as_str()) {
			let lower = entry.to_ascii_lowercase();
			if lower.ends_with("binding.gyp") || lower.ends_with(".gypi") {
				return Err(Error::Unprocessable(format!(
					"npm/Deno dependency '{}@{}' requires native addon compilation ('{entry}') absent from the base image",
					artifact.name, artifact.version
				)));
			}
		}
		if PYTHON_ECOSYSTEMS.contains(&ecosystem.as_str()) {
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

/// Validates a Script tool's declared dependencies and optional fetched
/// artifacts, returning one deterministic lock entry per ecosystem.
pub fn validate_dependencies(
	language: ScriptLanguage,
	dependencies: &[ScriptDependency],
	artifacts: &[DependencyArtifact],
) -> Result<Vec<ValidatedDependencyLock>> {
	if language == ScriptLanguage::Shell && !dependencies.is_empty() {
		return Err(Error::Invalid(
			"shell Script tools cannot declare package dependencies".into(),
		));
	}
	if language == ScriptLanguage::Shell && !artifacts.is_empty() {
		return Err(Error::Invalid(
			"shell Script tools cannot attach dependency artifacts".into(),
		));
	}
	let mut seen = BTreeSet::new();
	let mut by_ecosystem: BTreeMap<String, Vec<ScriptDependency>> = BTreeMap::new();
	for dep in dependencies {
		dep.validate()?;
		let ecosystem = dep.ecosystem.to_ascii_lowercase();
		validate_ecosystem_for_language(language, &ecosystem)?;
		let normalized = normalize_package_name(&ecosystem, &dep.name);
		if !seen.insert((ecosystem.clone(), normalized)) {
			return Err(Error::Invalid(format!(
				"duplicate script dependency '{}' in ecosystem '{ecosystem}'",
				dep.name
			)));
		}
		if PYTHON_ECOSYSTEMS.contains(&ecosystem.as_str())
			&& dep.sha256.is_none()
			&& !is_in_base_image(&ecosystem, &dep.name)
		{
			return Err(Error::Invalid(format!(
				"Python dependency '{}@{}' must pin a sha256 digest",
				dep.name, dep.version
			)));
		}
		if DENO_ECOSYSTEMS.contains(&ecosystem.as_str())
			&& dep.integrity.is_none()
			&& dep.sha256.is_none()
			&& !is_in_base_image(&ecosystem, &dep.name)
		{
			return Err(Error::Invalid(format!(
				"Deno/npm dependency '{}@{}' must pin an integrity or sha256 digest",
				dep.name, dep.version
			)));
		}
		by_ecosystem.entry(ecosystem).or_default().push(dep.clone());
	}

	let declared_keys: BTreeSet<(String, String, String)> = dependencies
		.iter()
		.map(|dep| {
			let eco = dep.ecosystem.to_ascii_lowercase();
			(
				eco.clone(),
				normalize_package_name(&eco, &dep.name),
				dep.version.clone(),
			)
		})
		.collect();

	for artifact in artifacts {
		let eco = artifact.ecosystem.to_ascii_lowercase();
		let key = (
			eco.clone(),
			normalize_package_name(&eco, &artifact.name),
			artifact.version.clone(),
		);
		if !declared_keys.contains(&key) {
			return Err(Error::Invalid(format!(
				"fetched artifact '{}@{}' ({eco}) is not declared in dependencies",
				artifact.name, artifact.version
			)));
		}
		validate_artifact(language, artifact)?;
	}

	let mut locks = Vec::with_capacity(by_ecosystem.len());
	for (ecosystem, mut packages) in by_ecosystem {
		packages.sort_by(|left, right| {
			normalize_package_name(&ecosystem, &left.name)
				.cmp(&normalize_package_name(&ecosystem, &right.name))
				.then_with(|| left.version.cmp(&right.version))
		});
		let lock_digest = compute_lock_digest(&ecosystem, &packages);
		locks.push(ValidatedDependencyLock {
			ecosystem,
			lock_digest,
			packages,
		});
	}
	Ok(locks)
}
