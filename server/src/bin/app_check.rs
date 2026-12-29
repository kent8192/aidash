//! Standalone CLI verifying a Tenant App package directory before upload or
//! Marketplace publication (#1658 d23, d35).
//!
//! Validates `app.json`, package file paths (rejecting traversal, duplicates,
//! symlinks, and GraphQL files), CDN SRI pinning against the allowlist, bundled
//! Script tool declarations, Duty template references, and `settings_schema`.
use aidash_domain::apps::{
	AppDutyTemplate, AppManifest, DEFAULT_CDN_ALLOWLIST, is_safe_relative_path,
	validate_app_manifest, validate_package_files,
};
use clap::Parser;
use serde_json::json;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
	name = "app-check",
	about = "Validate a built-in or Marketplace Tenant App package directory"
)]
struct Cli {
	/// Path to the unpacked Tenant App package directory containing `app.json`.
	path: PathBuf,
	/// Override allowed CDN hostnames (repeatable or comma-separated).
	#[arg(long = "cdn-allowlist", value_delimiter = ',')]
	cdn_allowlist: Vec<String>,
	/// Emit machine-readable JSON output.
	#[arg(long)]
	json: bool,
}

fn walk_files(root: &Path, current: &Path, files: &mut Vec<String>, errors: &mut Vec<String>) {
	let entries = match fs::read_dir(current) {
		Ok(entries) => entries,
		Err(err) => {
			errors.push(format!(
				"failed to read directory '{}': {err}",
				current.display()
			));
			return;
		}
	};
	for entry in entries {
		let entry = match entry {
			Ok(entry) => entry,
			Err(err) => {
				errors.push(format!(
					"failed to read directory entry in '{}': {err}",
					current.display()
				));
				continue;
			}
		};
		let file_type = match entry.file_type() {
			Ok(file_type) => file_type,
			Err(err) => {
				errors.push(format!(
					"failed to inspect '{}': {err}",
					entry.path().display()
				));
				continue;
			}
		};
		let path = entry.path();
		if file_type.is_symlink() {
			errors.push(format!(
				"symlinks are not permitted in app packages: '{}'",
				path.display()
			));
			continue;
		}
		if file_type.is_dir() {
			walk_files(root, &path, files, errors);
		} else if file_type.is_file() {
			let rel = match path.strip_prefix(root) {
				Ok(rel) => rel,
				Err(_) => {
					errors.push(format!("file '{}' escapes package root", path.display()));
					continue;
				}
			};
			let mut segments = Vec::new();
			let mut bad = false;
			for component in rel.components() {
				match component {
					Component::Normal(part) => match part.to_str() {
						Some(text) => segments.push(text),
						None => {
							errors.push(format!("non-UTF-8 path in '{}'", rel.display()));
							bad = true;
							break;
						}
					},
					_ => {
						errors.push(format!("invalid path component in '{}'", rel.display()));
						bad = true;
						break;
					}
				}
			}
			if !bad {
				let posix = segments.join("/");
				if !is_safe_relative_path(&posix) {
					errors.push(format!("unsafe package file path '{posix}'"));
				}
				files.push(posix);
			}
		}
	}
}

fn emit_errors(json_output: bool, errors: &[String]) -> ExitCode {
	if json_output {
		println!(
			"{}",
			serde_json::to_string_pretty(&json!({ "ok": false, "errors": errors }))
				.expect("error JSON serializes")
		);
	} else {
		eprintln!("app-check failed with {} error(s):", errors.len());
		for error in errors {
			eprintln!("  - {error}");
		}
	}
	ExitCode::FAILURE
}

fn main() -> ExitCode {
	let cli = Cli::parse();
	let allowlist: Vec<String> = if cli.cdn_allowlist.is_empty() {
		DEFAULT_CDN_ALLOWLIST
			.iter()
			.map(|host| (*host).to_owned())
			.collect()
	} else {
		cli.cdn_allowlist
	};

	if !cli.path.is_dir() {
		return emit_errors(
			cli.json,
			&[format!(
				"package path '{}' is not a directory",
				cli.path.display()
			)],
		);
	}

	let mut files = Vec::new();
	let mut errors = Vec::new();
	walk_files(&cli.path, &cli.path, &mut files, &mut errors);
	files.sort();

	if let Err(err) = validate_package_files(&files) {
		for item in err.to_string().split("; ") {
			if !item.trim().is_empty() && !errors.contains(&item.to_owned()) {
				errors.push(item.to_owned());
			}
		}
	}

	let manifest_path = cli.path.join("app.json");
	let manifest: Option<AppManifest> = match fs::read_to_string(&manifest_path) {
		Ok(raw) => match serde_json::from_str(&raw) {
			Ok(parsed) => Some(parsed),
			Err(err) => {
				errors.push(format!("invalid app.json: {err}"));
				None
			}
		},
		Err(err) => {
			errors.push(format!(
				"failed to read '{}': {err}",
				manifest_path.display()
			));
			None
		}
	};

	if let Some(manifest) = &manifest {
		if let Err(err) = validate_app_manifest(manifest, &files, &allowlist) {
			for item in err.to_string().split("; ") {
				if !item.trim().is_empty() && !errors.contains(&item.to_owned()) {
					errors.push(item.to_owned());
				}
			}
		}
		if let Err(err) = manifest.effective_declared_effects() {
			errors.push(err.to_string());
		}
		if let Err(err) = AppDutyTemplate::read_all(manifest, |rel| {
			if !is_safe_relative_path(rel) {
				return Err(aidash_domain::Error::Invalid(format!(
					"unsafe Duty template path '{rel}'"
				)));
			}
			fs::read_to_string(cli.path.join(rel)).map_err(|read_err| {
				aidash_domain::Error::Invalid(format!(
					"failed to read Duty template '{rel}': {read_err}"
				))
			})
		}) {
			errors.push(err.to_string());
		}
	}

	if !errors.is_empty() {
		return emit_errors(cli.json, &errors);
	}

	let manifest = manifest.expect("manifest parsed when errors is empty");
	let effects: Vec<String> = manifest
		.effective_declared_effects()
		.expect("validated above")
		.iter()
		.map(ToString::to_string)
		.collect();

	if cli.json {
		println!(
			"{}",
			serde_json::to_string_pretty(&json!({
				"ok": true,
				"id": manifest.id,
				"version": manifest.version,
				"source": manifest.source,
				"files": files.len(),
				"bundled_tools": manifest.bundled_tools.len(),
				"effective_declared_effects": effects,
			}))
			.expect("report JSON serializes")
		);
	} else {
		println!(
			"ok: {}@{} ({} files, {} bundled tools, {} declared effects)",
			manifest.id,
			manifest.version,
			files.len(),
			manifest.bundled_tools.len(),
			effects.len(),
		);
	}
	ExitCode::SUCCESS
}
