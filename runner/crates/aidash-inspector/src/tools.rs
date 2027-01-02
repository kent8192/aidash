//! External tool execution (`syft`, `grype`), OCI layout assembly, and output parsing.
use crate::config::InspectorConfig;
use aidash_runner_protocol::inspection::{
	FeedInfo, InspectPlatform, InspectedAdvisory, InspectedComponent, UNKNOWN_LICENSE,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Normalize a SHA-256 digest (`sha256:<64 hex>` or bare `<64 hex>`) to bare 64 lowercase hex.
pub fn normalize_sha256(raw: &str) -> Result<String> {
	let hex_part = raw.strip_prefix("sha256:").unwrap_or(raw);
	ensure!(
		hex_part.len() == 64
			&& hex_part
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
		"invalid sha256 digest: {raw}"
	);
	Ok(hex_part.to_owned())
}

/// Assemble a single-platform OCI image layout directory (`oci-dir`) from stored blobs.
pub fn build_platform_oci_dir(
	blobs_dir: &Path,
	platform: &InspectPlatform,
	dest_dir: &Path,
) -> Result<()> {
	let manifest_hex = normalize_sha256(&platform.manifest_digest)?;
	let manifest_src = blobs_dir.join(&manifest_hex);
	ensure!(
		manifest_src.is_file(),
		"missing manifest blob {manifest_hex}"
	);
	let manifest_bytes = fs::read(&manifest_src).context("read manifest blob")?;
	let manifest_json: Value =
		serde_json::from_slice(&manifest_bytes).context("parse manifest json")?;

	let oci_blobs = dest_dir.join("blobs").join("sha256");
	fs::create_dir_all(&oci_blobs).context("create oci-dir blobs directory")?;

	link_or_copy(&manifest_src, &oci_blobs.join(&manifest_hex))?;

	if let Some(config_digest) = manifest_json
		.get("config")
		.and_then(|c| c.get("digest"))
		.and_then(Value::as_str)
	{
		let config_hex = normalize_sha256(config_digest)?;
		let config_src = blobs_dir.join(&config_hex);
		if config_src.is_file() {
			link_or_copy(&config_src, &oci_blobs.join(&config_hex))?;
		}
	}

	for layer in &platform.layer_digests {
		let layer_hex = normalize_sha256(layer)?;
		let layer_src = blobs_dir.join(&layer_hex);
		ensure!(layer_src.is_file(), "missing layer blob {layer_hex}");
		link_or_copy(&layer_src, &oci_blobs.join(&layer_hex))?;
	}

	let media_type = manifest_json
		.get("mediaType")
		.and_then(Value::as_str)
		.unwrap_or("application/vnd.oci.image.manifest.v1+json");

	fs::write(
		dest_dir.join("oci-layout"),
		br#"{"imageLayoutVersion":"1.0.0"}"#,
	)?;

	let index = json!({
		"schemaVersion": 2,
		"mediaType": "application/vnd.oci.image.index.v1+json",
		"manifests": [{
			"mediaType": media_type,
			"digest": format!("sha256:{manifest_hex}"),
			"size": manifest_bytes.len(),
			"platform": {
				"os": platform.os,
				"architecture": platform.arch,
			}
		}]
	});
	fs::write(dest_dir.join("index.json"), serde_json::to_vec(&index)?)?;
	Ok(())
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<()> {
	if dst.exists() {
		return Ok(());
	}
	if fs::hard_link(src, dst).is_err() {
		fs::copy(src, dst)
			.with_context(|| format!("copy blob {} to {}", src.display(), dst.display()))?;
	}
	Ok(())
}

/// Run `syft scan oci-dir:<dir> -o syft-json` with timeout enforcement.
pub async fn run_syft_oci_dir(cfg: &InspectorConfig, oci_dir: &Path) -> Result<Vec<u8>> {
	let target = format!("oci-dir:{}", oci_dir.display());
	run_syft(cfg, &target).await
}

/// Run `syft scan file:<path> -o syft-json` with timeout enforcement.
pub async fn run_syft_file(cfg: &InspectorConfig, file_path: &Path) -> Result<Vec<u8>> {
	let target = format!("file:{}", file_path.display());
	run_syft(cfg, &target).await
}

async fn run_syft(cfg: &InspectorConfig, target: &str) -> Result<Vec<u8>> {
	let mut cmd = Command::new(&cfg.syft_bin);
	cmd.args(["scan", target, "-o", "syft-json"])
		.env("SYFT_CHECK_FOR_APP_UPDATE", "false")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	let output = run_with_timeout(cmd, cfg.tool_timeout, "syft").await?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("syft failed ({}): {}", output.status, stderr.trim());
	}
	Ok(output.stdout)
}

/// Run `grype sbom:<path> -o json` with `GRYPE_DB_AUTO_UPDATE=false` strictly enforced.
pub async fn run_grype_sbom(cfg: &InspectorConfig, sbom_path: &Path) -> Result<Vec<u8>> {
	let target = format!("sbom:{}", sbom_path.display());
	let mut cmd = Command::new(&cfg.grype_bin);
	cmd.args([target.as_str(), "-o", "json"])
		.env("GRYPE_DB_AUTO_UPDATE", "false")
		.env("GRYPE_CHECK_FOR_APP_UPDATE", "false")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	if let Some(dir) = &cfg.grype_db_dir {
		cmd.env("GRYPE_DB_CACHE_DIR", dir);
	}
	let output = run_with_timeout(cmd, cfg.tool_timeout, "grype").await?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("grype failed ({}): {}", output.status, stderr.trim());
	}
	Ok(output.stdout)
}

/// Query local Grype DB metadata without triggering any network update.
pub async fn query_grype_db_status(cfg: &InspectorConfig) -> Option<FeedInfo> {
	let mut cmd = Command::new(&cfg.grype_bin);
	cmd.args(["db", "status", "-o", "json"])
		.env("GRYPE_DB_AUTO_UPDATE", "false")
		.env("GRYPE_CHECK_FOR_APP_UPDATE", "false")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	if let Some(dir) = &cfg.grype_db_dir {
		cmd.env("GRYPE_DB_CACHE_DIR", dir);
	}
	let output = run_with_timeout(cmd, Duration::from_secs(10), "grype db status")
		.await
		.ok()?;
	if !output.status.success() {
		return None;
	}
	parse_grype_db_status(&output.stdout)
}

pub fn parse_grype_db_status(bytes: &[u8]) -> Option<FeedInfo> {
	let value: Value = serde_json::from_slice(bytes).ok()?;
	let built_at = value
		.get("built")
		.or_else(|| value.get("builtAt"))
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	let version = value
		.get("checksum")
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.or_else(|| {
			let schema = value
				.get("schemaVersion")
				.and_then(Value::as_str)
				.unwrap_or("v6");
			built_at.as_ref().map(|b| format!("{schema}:{b}"))
		})
		.or_else(|| {
			value
				.get("version")
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
				.map(str::to_owned)
		})?;
	Some(FeedInfo {
		version,
		built_at,
		checked_at: None,
	})
}

async fn run_with_timeout(
	mut cmd: Command,
	timeout: Duration,
	name: &str,
) -> Result<std::process::Output> {
	let child = cmd.spawn().with_context(|| format!("spawn {name}"))?;
	match tokio::time::timeout(timeout, child.wait_with_output()).await {
		Ok(res) => res.with_context(|| format!("wait for {name}")),
		Err(_) => bail!("{name} timed out after {}s", timeout.as_secs()),
	}
}

/// Parse Syft `-o syft-json` output into `InspectedComponent` records.
/// Any component lacking a license gets `vec!["NOASSERTION".into()]` (`contracts.md` #3).
pub fn parse_syft_json(bytes: &[u8]) -> Result<Vec<InspectedComponent>> {
	let root: Value = serde_json::from_slice(bytes).context("parse syft-json output")?;
	let artifacts = root
		.get("artifacts")
		.and_then(Value::as_array)
		.cloned()
		.unwrap_or_default();

	let mut components = Vec::with_capacity(artifacts.len());
	for artifact in artifacts {
		let name = artifact
			.get("name")
			.and_then(Value::as_str)
			.unwrap_or_default()
			.to_owned();
		if name.is_empty() {
			continue;
		}
		let ecosystem = artifact
			.get("type")
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.unwrap_or("unknown")
			.to_owned();
		let version = artifact
			.get("version")
			.and_then(Value::as_str)
			.unwrap_or_default()
			.to_owned();
		let purl = artifact
			.get("purl")
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.map(str::to_owned);
		let source = extract_source(&artifact);
		let licenses = extract_licenses(&artifact);

		components.push(InspectedComponent {
			ecosystem,
			name,
			version,
			purl,
			source,
			licenses,
		});
	}
	Ok(components)
}

fn extract_source(artifact: &Value) -> Option<String> {
	let meta = artifact.get("metadata")?;
	for key in ["source", "origin", "sourceRpm", "upstream"] {
		if let Some(val) = meta
			.get(key)
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
		{
			return Some(val.to_owned());
		}
	}
	None
}

fn extract_licenses(artifact: &Value) -> Vec<String> {
	let mut seen = HashSet::new();
	let mut out = Vec::new();
	if let Some(list) = artifact.get("licenses").and_then(Value::as_array) {
		for item in list {
			let candidate = if let Some(s) = item.as_str() {
				Some(s)
			} else {
				item.get("spdxExpression")
					.and_then(Value::as_str)
					.filter(|s| !s.trim().is_empty())
					.or_else(|| {
						item.get("value")
							.and_then(Value::as_str)
							.filter(|s| !s.trim().is_empty())
					})
			};
			if let Some(raw) = candidate {
				let lic = raw.trim();
				if !lic.is_empty() && seen.insert(lic.to_owned()) {
					out.push(lic.to_owned());
				}
			}
		}
	}
	if out.is_empty() {
		out.push(UNKNOWN_LICENSE.to_owned());
	}
	out
}

/// Parse Grype `-o json` output into `InspectedAdvisory` matches and optional DB `FeedInfo`.
pub fn parse_grype_json(bytes: &[u8]) -> Result<(Vec<InspectedAdvisory>, Option<FeedInfo>)> {
	let root: Value = serde_json::from_slice(bytes).context("parse grype json output")?;
	let matches_arr = root
		.get("matches")
		.and_then(Value::as_array)
		.cloned()
		.unwrap_or_default();

	let mut advisories = Vec::with_capacity(matches_arr.len());
	for entry in matches_arr {
		let vuln = entry.get("vulnerability");
		let id = vuln
			.and_then(|v| v.get("id"))
			.and_then(Value::as_str)
			.unwrap_or_default()
			.to_owned();
		if id.is_empty() {
			continue;
		}
		let severity = vuln
			.and_then(|v| v.get("severity"))
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.unwrap_or("Unknown")
			.to_owned();
		let fixed_in = vuln
			.and_then(|v| v.get("fix"))
			.and_then(|f| f.get("versions"))
			.and_then(Value::as_array)
			.and_then(|versions| {
				versions
					.iter()
					.filter_map(Value::as_str)
					.find(|s| !s.trim().is_empty())
			})
			.map(str::to_owned);
		let artifact = entry.get("artifact");
		let component_purl = artifact
			.and_then(|a| a.get("purl"))
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.map(str::to_owned);
		let component_name = artifact
			.and_then(|a| a.get("name"))
			.and_then(Value::as_str)
			.unwrap_or_default()
			.to_owned();
		let component_version = artifact
			.and_then(|a| a.get("version"))
			.and_then(Value::as_str)
			.unwrap_or_default()
			.to_owned();

		advisories.push(InspectedAdvisory {
			id,
			severity,
			component_purl,
			component_name,
			component_version,
			fixed_in,
		});
	}

	let db_info = root
		.get("descriptor")
		.and_then(|d| d.get("db"))
		.and_then(|db| {
			let status = db.get("status").unwrap_or(db);
			serde_json::to_vec(status)
				.ok()
				.and_then(|raw| parse_grype_db_status(&raw))
		});

	Ok((advisories, db_info))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn syft_parser_normalizes_missing_licenses_to_noassertion() {
		let syft = json!({
			"artifacts": [
				{
					"name": "openssl",
					"version": "3.0.1",
					"type": "deb",
					"purl": "pkg:deb/debian/openssl@3.0.1",
					"metadata": { "source": "openssl" },
					"licenses": [
						{ "value": "Apache-2.0", "spdxExpression": "Apache-2.0" },
						{ "value": "Apache-2.0", "spdxExpression": "Apache-2.0" }
					]
				},
				{
					"name": "unlicensed-tool",
					"version": "0.1.0",
					"type": "binary",
					"licenses": []
				}
			]
		});
		let components = parse_syft_json(&serde_json::to_vec(&syft).unwrap()).unwrap();
		assert_eq!(components.len(), 2);
		assert_eq!(components[0].licenses, vec!["Apache-2.0"]);
		assert_eq!(components[0].source.as_deref(), Some("openssl"));
		assert_eq!(components[1].licenses, vec!["NOASSERTION"]);
	}

	#[test]
	fn grype_parser_reads_matches_and_db_descriptor() {
		let grype = json!({
			"matches": [{
				"vulnerability": {
					"id": "CVE-2027-1234",
					"severity": "Critical",
					"fix": { "versions": ["3.0.2"] }
				},
				"artifact": {
					"name": "openssl",
					"version": "3.0.1",
					"purl": "pkg:deb/debian/openssl@3.0.1"
				}
			}],
			"descriptor": {
				"db": {
					"status": {
						"schemaVersion": "v6.1.3",
						"built": "2027-01-01T00:00:00Z",
						"checksum": "sha256:1234"
					}
				}
			}
		});
		let (matches, db) = parse_grype_json(&serde_json::to_vec(&grype).unwrap()).unwrap();
		assert_eq!(matches.len(), 1);
		assert_eq!(matches[0].id, "CVE-2027-1234");
		assert_eq!(matches[0].severity, "Critical");
		assert_eq!(matches[0].fixed_in.as_deref(), Some("3.0.2"));
		let db = db.unwrap();
		assert_eq!(db.version, "sha256:1234");
		assert_eq!(db.built_at.as_deref(), Some("2027-01-01T00:00:00Z"));
	}
}
