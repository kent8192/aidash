//! Lockfile inventory extraction for Agent Plugins (`PO6`).
//!
//! Parses pinned lockfiles (`package-lock.json` v2/v3, `npm-shrinkwrap.json` v2/v3,
//! `uv.lock`, and `--hash`-pinned `requirements.txt`). Always includes the Plugin
//! itself as the first component so a Skills-only Plugin without third-party
//! dependencies produces a complete inventory.

use super::{Component, Inventory, UNKNOWN_LICENSE, normalize_package_name, normalize_source};
use crate::agent_plugin::{LoadedPlugin, PluginFile, PluginSource};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn source_origin_of_plugin(source: &PluginSource) -> Option<String> {
	match source {
		PluginSource::Github { url } => url::Url::parse(url)
			.ok()
			.and_then(|u| {
				let host = u.host_str()?.to_ascii_lowercase();
				match u.port() {
					Some(p) if p != 443 => Some(format!("https://{host}:{p}")),
					_ => Some(format!("https://{host}")),
				}
			})
			.or_else(|| Some("https://github.com".into())),
		PluginSource::Marketplace { .. } => Some("https://marketplace.aidash.internal".into()),
		PluginSource::Artifact { .. } | PluginSource::Authored { .. } => None,
	}
}

fn origin_from_url(raw: &str) -> Option<String> {
	let url = url::Url::parse(raw).ok()?;
	let host = url.host_str()?.to_ascii_lowercase();
	let candidate = match url.port() {
		Some(p) if p != 443 => format!("https://{host}:{p}"),
		_ => format!("https://{host}"),
	};
	normalize_source(&candidate).ok()
}

fn dir_of(path: &str) -> &str {
	path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn file_name(path: &str) -> &str {
	path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Extract a deterministic software inventory from a loaded Agent Plugin and its pinned files.
pub fn plugin_inventory(
	loaded: &LoadedPlugin,
	files: &[PluginFile],
	source: &PluginSource,
) -> Inventory {
	let mut components = Vec::new();
	let mut complete = true;

	// Always include the Plugin itself first so Skills-only plugins never fail with an empty list.
	let plugin_license = loaded
		.manifest
		.license
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or(UNKNOWN_LICENSE)
		.to_owned();
	components.push(Component {
		ecosystem: "agent-plugin".into(),
		name: loaded.manifest.name.as_str().to_owned(),
		version: loaded
			.manifest
			.version
			.clone()
			.unwrap_or_else(|| loaded.digest.clone()),
		purl: None,
		source: source_origin_of_plugin(source),
		licenses: BTreeSet::from([plugin_license]),
	});

	let by_path: BTreeMap<&str, &[u8]> = files
		.iter()
		.map(|f| (f.path.as_str(), f.bytes.as_slice()))
		.collect();

	// Track directories that declare npm/python dependencies to verify matching lockfiles exist.
	let mut npm_manifest_dirs = BTreeSet::new();
	let mut npm_lock_dirs = BTreeSet::new();
	let mut py_manifest_dirs = BTreeSet::new();
	let mut py_lock_dirs = BTreeSet::new();

	for (path, bytes) in &by_path {
		let dir = dir_of(path);
		match file_name(path) {
			"package.json" => {
				if package_json_has_dependencies(bytes) {
					npm_manifest_dirs.insert(dir.to_owned());
				}
			}
			"package-lock.json" | "npm-shrinkwrap.json" => {
				npm_lock_dirs.insert(dir.to_owned());
				if !parse_npm_lock(bytes, &mut components) {
					complete = false;
				}
			}
			"pyproject.toml" => {
				if pyproject_has_dependencies(bytes) {
					py_manifest_dirs.insert(dir.to_owned());
				}
			}
			"uv.lock" => {
				py_lock_dirs.insert(dir.to_owned());
				if !parse_uv_lock(bytes, &mut components) {
					complete = false;
				}
			}
			"requirements.txt" => {
				py_lock_dirs.insert(dir.to_owned());
				if !parse_requirements_txt(bytes, &mut components) {
					complete = false;
				}
			}
			_ => {}
		}
	}

	if npm_manifest_dirs
		.iter()
		.any(|dir| !npm_lock_dirs.contains(dir))
	{
		complete = false;
	}
	if py_manifest_dirs
		.iter()
		.any(|dir| !py_lock_dirs.contains(dir))
	{
		complete = false;
	}

	Inventory {
		components,
		complete,
	}
}

fn package_json_has_dependencies(bytes: &[u8]) -> bool {
	let Ok(json) = serde_json::from_slice::<Value>(bytes) else {
		return true;
	};
	for key in ["dependencies", "optionalDependencies", "peerDependencies"] {
		if json
			.get(key)
			.and_then(Value::as_object)
			.is_some_and(|map| !map.is_empty())
		{
			return true;
		}
	}
	false
}

fn pyproject_has_dependencies(bytes: &[u8]) -> bool {
	let Ok(text) = std::str::from_utf8(bytes) else {
		return true;
	};
	let Ok(doc) = toml::from_str::<toml::Value>(text) else {
		return true;
	};
	let has_proj_deps = doc
		.get("project")
		.and_then(|p| p.get("dependencies"))
		.and_then(toml::Value::as_array)
		.is_some_and(|arr| !arr.is_empty());
	let has_optional = doc
		.get("project")
		.and_then(|p| p.get("optional-dependencies"))
		.and_then(toml::Value::as_table)
		.is_some_and(|tbl| {
			tbl.values()
				.any(|v| v.as_array().is_some_and(|a| !a.is_empty()))
		});
	has_proj_deps || has_optional
}

fn parse_npm_lock(bytes: &[u8], out: &mut Vec<Component>) -> bool {
	let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
		return false;
	};
	let lock_version = doc
		.get("lockfileVersion")
		.and_then(Value::as_u64)
		.unwrap_or(0);
	if !matches!(lock_version, 2 | 3) {
		return false;
	}
	let Some(packages) = doc.get("packages").and_then(Value::as_object) else {
		return false;
	};
	for (path, entry) in packages {
		// Root entry "" describes the workspace package itself.
		if path.is_empty() {
			continue;
		}
		if entry.get("link").and_then(Value::as_bool).unwrap_or(false) {
			continue;
		}
		let name = entry
			.get("name")
			.and_then(Value::as_str)
			.map(str::to_owned)
			.or_else(|| npm_name_from_path(path));
		let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
			return false;
		};
		let Some(version) = entry
			.get("version")
			.and_then(Value::as_str)
			.filter(|v| !v.trim().is_empty())
		else {
			return false;
		};
		let resolved = entry.get("resolved").and_then(Value::as_str);
		let source = resolved
			.and_then(origin_from_url)
			.or_else(|| Some("https://registry.npmjs.org".into()));
		let mut licenses = BTreeSet::new();
		if let Some(lic) = entry.get("license").and_then(Value::as_str) {
			let lic = lic.trim();
			if !lic.is_empty() {
				licenses.insert(lic.to_owned());
			}
		}
		if licenses.is_empty() {
			licenses.insert(UNKNOWN_LICENSE.into());
		}
		let normalized = normalize_package_name("npm", &name);
		out.push(Component {
			ecosystem: "npm".into(),
			name: normalized.clone(),
			version: version.to_owned(),
			purl: Some(format!("pkg:npm/{normalized}@{version}")),
			source,
			licenses,
		});
	}
	true
}

fn npm_name_from_path(path: &str) -> Option<String> {
	let idx = path.rfind("node_modules/")?;
	let rest = &path[idx + "node_modules/".len()..];
	(!rest.is_empty()).then(|| rest.to_owned())
}

fn parse_uv_lock(bytes: &[u8], out: &mut Vec<Component>) -> bool {
	let Ok(text) = std::str::from_utf8(bytes) else {
		return false;
	};
	let Ok(doc) = toml::from_str::<toml::Value>(text) else {
		return false;
	};
	let Some(packages) = doc.get("package").and_then(toml::Value::as_array) else {
		return false;
	};
	for pkg in packages {
		let Some(name) = pkg.get("name").and_then(toml::Value::as_str) else {
			return false;
		};
		let Some(version) = pkg.get("version").and_then(toml::Value::as_str) else {
			return false;
		};
		let source_url = pkg
			.get("source")
			.and_then(|s| {
				s.get("registry")
					.or_else(|| s.get("git"))
					.or_else(|| s.get("url"))
			})
			.and_then(toml::Value::as_str);
		let is_virtual_local = pkg
			.get("source")
			.and_then(|s| s.get("virtual").or_else(|| s.get("editable")))
			.is_some();
		if is_virtual_local {
			continue;
		}
		let source = source_url
			.and_then(origin_from_url)
			.or_else(|| Some("https://pypi.org".into()));
		let normalized = normalize_package_name("pypi", name);
		out.push(Component {
			ecosystem: "pypi".into(),
			name: normalized.clone(),
			version: version.to_owned(),
			purl: Some(format!("pkg:pypi/{normalized}@{version}")),
			source,
			licenses: BTreeSet::from([UNKNOWN_LICENSE.into()]),
		});
	}
	true
}

fn parse_requirements_txt(bytes: &[u8], out: &mut Vec<Component>) -> bool {
	let Ok(text) = std::str::from_utf8(bytes) else {
		return false;
	};
	// Join backslash-continued lines first.
	let mut logical_lines = Vec::new();
	let mut current = String::new();
	for raw in text.lines() {
		let without_comment = raw.split('#').next().unwrap_or("").trim();
		if without_comment.is_empty() {
			if !current.is_empty() {
				logical_lines.push(std::mem::take(&mut current));
			}
			continue;
		}
		if let Some(prefix) = without_comment.strip_suffix('\\') {
			current.push_str(prefix.trim());
			current.push(' ');
		} else {
			current.push_str(without_comment);
			logical_lines.push(std::mem::take(&mut current));
		}
	}
	if !current.is_empty() {
		logical_lines.push(current);
	}

	let mut source = "https://pypi.org".to_owned();
	for line in logical_lines {
		if let Some(rest) = line
			.strip_prefix("--index-url")
			.or_else(|| line.strip_prefix("-i"))
		{
			let url = rest.trim().trim_start_matches('=').trim();
			if let Some(origin) = origin_from_url(url) {
				source = origin;
			}
			continue;
		}
		if line.starts_with("--extra-index-url") || line.starts_with("-r") || line.starts_with("-e")
		{
			// Unverifiable indirect include or editable requirement.
			return false;
		}
		if line.starts_with('-') {
			continue;
		}
		// Require at least one `--hash=sha256:...` pin per requirement.
		let has_hash = line.split_whitespace().any(|tok| {
			tok.strip_prefix("--hash=")
				.is_some_and(|h| h.contains(':') && h.len() > 16)
		});
		if !has_hash {
			return false;
		}
		let spec = line
			.split_whitespace()
			.next()
			.unwrap_or("")
			.split(';')
			.next()
			.unwrap_or("")
			.trim();
		let Some((raw_name, raw_ver)) = spec.split_once("==") else {
			return false;
		};
		let name_no_extras = raw_name.split('[').next().unwrap_or("").trim();
		let version = raw_ver.trim();
		if name_no_extras.is_empty() || version.is_empty() || version.contains('*') {
			return false;
		}
		let normalized = normalize_package_name("pypi", name_no_extras);
		out.push(Component {
			ecosystem: "pypi".into(),
			name: normalized.clone(),
			version: version.to_owned(),
			purl: Some(format!("pkg:pypi/{normalized}@{version}")),
			source: Some(source.clone()),
			licenses: BTreeSet::from([UNKNOWN_LICENSE.into()]),
		});
	}
	true
}
