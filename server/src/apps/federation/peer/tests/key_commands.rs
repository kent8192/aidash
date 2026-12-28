use super::{generate, show};
use crate::Error;
use crate::apps::operations::serializers::deployment::DeploymentKeySettings;
use crate::bootstrap::configure_deployment_key;
use std::path::Path;

fn file(name: &str) -> DeploymentKeySettings {
	serde_json::from_value(serde_json::json!({ "file": name })).unwrap()
}

fn key_id(report: &str) -> &str {
	report
		.lines()
		.find_map(|line| line.strip_prefix("Key ID: "))
		.unwrap()
}

#[tokio::test]
async fn generate_then_show_report_the_same_key_and_startup_loads_it() {
	let dir = tempfile::tempdir().unwrap();
	let settings = file("keys/deployment-key.pem");
	let generated = generate(Some(&settings), dir.path(), false).unwrap();
	let shown = show(Some(&settings), dir.path()).await.unwrap();
	assert_eq!(key_id(&generated), key_id(&shown));
	assert_eq!(key_id(&shown).len(), 43);
	assert!(shown.contains("-----BEGIN PUBLIC KEY-----"));
	assert!(!generated.contains("PRIVATE KEY"));
	let loaded = configure_deployment_key(Some(&settings), dir.path())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(loaded.key_id().as_str(), key_id(&shown));
}

#[test]
fn generate_keeps_an_existing_key_unless_forced() {
	let dir = tempfile::tempdir().unwrap();
	let settings = file("deployment-key.pem");
	let first = generate(Some(&settings), dir.path(), false).unwrap();
	let error = generate(Some(&settings), dir.path(), false).unwrap_err();
	assert!(matches!(error, Error::Conflict(_)), "{error}");
	assert!(error.to_string().contains("--force"));
	let second = generate(Some(&settings), dir.path(), true).unwrap();
	assert_ne!(key_id(&first), key_id(&second));
}

#[cfg(not(unix))]
fn restrict(_: &Path) {}
