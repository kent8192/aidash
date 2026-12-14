//! A fresh issuer for each server or migration process in a certificate fixture.
use std::path::{Path, PathBuf};

pub fn certificate_directory(url: &str) -> Option<PathBuf> {
	let url = reqwest::Url::parse(url).ok()?;
	let (_, path) = url.query_pairs().find(|(key, _)| key == "sslcert")?;
	Path::new(path.as_ref()).parent().map(Path::to_owned)
}

pub fn environment(database_url: &str, directory: &Path) -> Vec<(&'static str, String)> {
	// Negative startup fixtures can intentionally omit certificate material.
	let Some(identity) = certificate_directory(database_url) else {
		return Vec::new();
	};
	std::fs::create_dir_all(directory).unwrap();
	let material = tempfile::Builder::new()
		.prefix("workload-")
		.tempdir_in(directory)
		.unwrap()
		.keep();
	let issuer = material.join("issuer.json");
	std::fs::write(
		&issuer,
		serde_json::to_vec(&serde_json::json!({
			"listen": "127.0.0.1:0", "root_certificate": identity.join("ca.pem"),
			"root_key": {"file": identity.parent().unwrap().join("root.key")},
			"material": material, "authentication": {"kind": "compose", "keys": []}
		}))
		.unwrap(),
	)
	.unwrap();
	vec![
		(
			"AIDASH_WORKLOAD_ISSUER_FILE",
			issuer.to_string_lossy().into_owned(),
		),
		(
			"AIDASH_WORKLOAD_DIR",
			material.to_string_lossy().into_owned(),
		),
	]
}
