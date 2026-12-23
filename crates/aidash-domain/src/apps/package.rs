//! Pure validation of Tenant App packages and manifests (#1658 d1, d4, d5, d35, d36).
use super::{
	cdn::validate_cdn_dependency,
	manifest::{AppManifest, AppSource, BundledToolRuntime, MANIFEST_SCHEMA_VERSION},
	settings::validate_settings_schema,
};
use crate::{Error, Result, app_api::DeclaredEffect};
use std::collections::BTreeSet;

/// The identifier prefix of the apps that ship with Aidash.
pub const BUILTIN_APP_PREFIX: &str = "aidash.";

/// Whether `path` is a safe relative POSIX path inside an app package archive.
pub fn is_safe_relative_path(path: &str) -> bool {
	!path.is_empty()
		&& !path.starts_with('/')
		&& !path.ends_with('/')
		&& !path.contains(['\\', '\0', ':'])
		&& !path.chars().any(char::is_control)
		&& path
			.split('/')
			.all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn is_valid_app_id(id: &str) -> bool {
	let bytes = id.as_bytes();
	!bytes.is_empty()
		&& bytes.len() <= 128
		&& (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
		&& bytes.iter().all(|b| {
			b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
		})
}

fn is_valid_tool_name(name: &str) -> bool {
	let bytes = name.as_bytes();
	!bytes.is_empty()
		&& bytes.len() <= 64
		&& bytes[0].is_ascii_lowercase()
		&& bytes
			.iter()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn is_graphql_file(path: &str) -> bool {
	let lower = path.to_ascii_lowercase();
	lower.ends_with(".graphql") || lower.ends_with(".gql") || lower.ends_with(".graphqls")
}

/// Validate package archive file paths, rejecting traversal paths, duplicates,
/// and any GraphQL schema or query file (#1658 d36).
pub fn validate_package_files(files: &[String]) -> Result<()> {
	let mut errors = Vec::new();
	let mut seen = BTreeSet::new();
	for file in files {
		if !is_safe_relative_path(file) {
			errors.push(format!("invalid package file path '{file}'"));
			continue;
		}
		if !seen.insert(file.as_str()) {
			errors.push(format!("duplicate package file path '{file}'"));
		}
		if is_graphql_file(file) {
			errors.push(format!(
				"GraphQL file '{file}' is not permitted in an app package"
			));
		}
	}
	if errors.is_empty() {
		Ok(())
	} else {
		Err(Error::Invalid(errors.join("; ")))
	}
}

/// Validate an app version manifest together with its package file list and the
/// Deployment's CDN allowlist.
pub fn validate_app_manifest(
	manifest: &AppManifest,
	files: &[String],
	cdn_allowlist: &[String],
) -> Result<()> {
	let mut errors = Vec::new();

	if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
		errors.push(format!(
			"unsupported manifest schema_version {}; expected {MANIFEST_SCHEMA_VERSION}",
			manifest.schema_version
		));
	}
	if !is_valid_app_id(&manifest.id) {
		errors.push(format!("invalid app id '{}'", manifest.id));
	}
	// Definitions under this prefix need no approval, so only built-in apps use it.
	if manifest.id.starts_with(BUILTIN_APP_PREFIX) != (manifest.source == AppSource::Builtin) {
		errors.push(format!(
			"app id '{}' does not fit its source: '{BUILTIN_APP_PREFIX}' is for built-in apps only",
			manifest.id
		));
	}
	if semver::Version::parse(&manifest.version).is_err() {
		errors.push(format!(
			"app version '{}' must be a valid semantic version",
			manifest.version
		));
	}
	if manifest.name.trim().is_empty() || manifest.name.chars().any(char::is_control) {
		errors.push("app name must be non-empty and contain no control characters".into());
	}
	if manifest.description.contains('\0') {
		errors.push("app description must not contain NUL characters".into());
	}

	if let Err(error) = validate_package_files(files) {
		errors.push(error.to_string());
	}
	let file_set: BTreeSet<&str> = files.iter().map(String::as_str).collect();

	if !is_safe_relative_path(&manifest.entry) || !manifest.entry.ends_with(".ts") {
		errors.push(format!(
			"app entry '{}' must be a safe relative .ts path",
			manifest.entry
		));
	} else if !file_set.contains(manifest.entry.as_str()) {
		errors.push(format!(
			"app entry '{}' is missing from package files",
			manifest.entry
		));
	}

	if !is_safe_relative_path(&manifest.static_dir) {
		errors.push(format!(
			"static_dir '{}' must be a safe relative path",
			manifest.static_dir
		));
	} else if manifest.static_dir == "_aidash"
		|| manifest.static_dir.starts_with("_aidash/")
		|| manifest.static_dir == "__aidash"
		|| manifest.static_dir.starts_with("__aidash/")
	{
		errors.push(format!(
			"static_dir '{}' uses a reserved gateway prefix",
			manifest.static_dir
		));
	} else {
		let prefix = format!("{}/", manifest.static_dir);
		for file in &file_set {
			if let Some(rel) = file.strip_prefix(&prefix)
				&& (rel == "_aidash"
					|| rel.starts_with("_aidash/")
					|| rel == "__aidash"
					|| rel.starts_with("__aidash/"))
			{
				errors.push(format!(
					"static asset '{file}' shadows a reserved gateway path"
				));
			}
		}
	}

	for raw in &manifest.declared_effects {
		if let Err(error) = DeclaredEffect::parse(raw) {
			errors.push(format!("invalid app declared effect: {error}"));
		}
	}

	let mut tool_names = BTreeSet::new();
	for tool in &manifest.bundled_tools {
		if tool.name.eq_ignore_ascii_case("shell") {
			errors.push("bundled tool 'shell' is not permitted in an app package".into());
		} else if !is_valid_tool_name(&tool.name) {
			errors.push(format!("invalid bundled tool name '{}'", tool.name));
		}
		if !tool_names.insert(tool.name.as_str()) {
			errors.push(format!("duplicate bundled tool name '{}'", tool.name));
		}
		let expected_ext = match tool.runtime {
			BundledToolRuntime::Python => ".py",
			BundledToolRuntime::Deno => ".ts",
		};
		if !is_safe_relative_path(&tool.entry) || !tool.entry.ends_with(expected_ext) {
			errors.push(format!(
				"bundled tool '{}' entry '{}' must be a safe relative {expected_ext} path",
				tool.name, tool.entry
			));
		} else if !file_set.contains(tool.entry.as_str()) {
			errors.push(format!(
				"bundled tool '{}' entry '{}' is missing from package files",
				tool.name, tool.entry
			));
		}
		for raw in &tool.declared_effects {
			match DeclaredEffect::parse(raw) {
				Ok(DeclaredEffect::ExternalService(_)) => {
					errors.push(format!(
						"bundled tool '{}' may not declare external effect '{raw}'",
						tool.name
					));
				}
				Ok(DeclaredEffect::Agent(_)) => {
					errors.push(format!(
						"bundled tool '{}' may not declare agent effect '{raw}'",
						tool.name
					));
				}
				Ok(_) => {}
				Err(error) => {
					errors.push(format!(
						"bundled tool '{}' has invalid declared effect: {error}",
						tool.name
					));
				}
			}
		}
		if let Err(error) = validate_settings_schema(&tool.input_schema) {
			errors.push(format!(
				"bundled tool '{}' has invalid input_schema: {error}",
				tool.name
			));
		}
		if manifest.source == AppSource::Builtin && !tool.dependencies.is_empty() {
			errors.push(format!(
				"bundled tool '{}' of a built-in app must carry its dependencies in its entry",
				tool.name
			));
		}
		// The entry's text is checked where the package's bytes are read.
		if let Err(error) = tool.script_config(&manifest.reference(), "-".into()) {
			errors.push(format!("bundled tool '{}': {error}", tool.name));
		}
	}

	for dep in &manifest.cdn_dependencies {
		if let Err(error) = validate_cdn_dependency(dep, cdn_allowlist) {
			errors.push(error.to_string());
		}
	}

	for template in &manifest.duty_templates {
		if !is_valid_app_id(&template.id) {
			errors.push(format!("invalid duty template id '{}'", template.id));
		}
		if semver::Version::parse(&template.version).is_err() {
			errors.push(format!(
				"duty template '{}' version '{}' must be a valid semantic version",
				template.id, template.version
			));
		}
		if !is_safe_relative_path(&template.path) {
			errors.push(format!(
				"duty template '{}' path '{}' must be a safe relative path",
				template.id, template.path
			));
		} else if !file_set.contains(template.path.as_str()) {
			errors.push(format!(
				"duty template '{}' path '{}' is missing from package files",
				template.id, template.path
			));
		}
		if let Some(router_script) = &template.router_script {
			if !is_safe_relative_path(router_script) {
				errors.push(format!(
					"duty template '{}' router_script '{router_script}' must be a safe relative path",
					template.id
				));
			} else if !file_set.contains(router_script.as_str()) {
				errors.push(format!(
					"duty template '{}' router_script '{router_script}' is missing from package files",
					template.id
				));
			}
		}
	}

	if let Err(error) = validate_settings_schema(&manifest.settings_schema) {
		errors.push(error.to_string());
	}

	if errors.is_empty() {
		Ok(())
	} else {
		Err(Error::Invalid(errors.join("; ")))
	}
}
