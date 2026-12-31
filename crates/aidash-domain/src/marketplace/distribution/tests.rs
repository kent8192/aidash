//! What the Marketplace accepts from a publisher.
use super::*;
use serde_json::json;

fn plugin() -> Plugin {
	serde_json::from_value(json!({
		"id": Uuid::nil(), "publisher_id": Uuid::nil(), "publisher_name": "Acme",
		"slug": "report-tools-2", "name": "Report tools", "description": "Makes reports",
		"price_cents": 0, "currency": "USD", "declared_permissions": ["files"],
		"license": "MIT", "origin": "https://plugins.example/report", "latest_version": null
	}))
	.unwrap()
}

#[test]
fn a_listing_needs_a_plain_slug_complete_metadata_and_a_safe_origin() {
	plugin().validate().unwrap();
	for (field, value, reason) in [
		("slug", json!(""), "slug"),
		("slug", json!("Report"), "slug"),
		("slug", json!("a".repeat(121)), "slug"),
		("name", json!(""), "metadata"),
		("name", json!("a".repeat(201)), "metadata"),
		("description", json!("a".repeat(16_385)), "metadata"),
		("price_cents", json!(-1), "metadata"),
		("currency", json!("JPY"), "metadata"),
		("license", json!(""), "metadata"),
		("license", json!("a".repeat(513)), "metadata"),
		("origin", json!("a".repeat(2049)), "metadata"),
		("declared_permissions", json!([""]), "metadata"),
		("declared_permissions", json!(vec!["a"; 101]), "metadata"),
		("origin", json!("not a url"), "invalid artifact origin"),
		("origin", json!("http://plugins.example"), "HTTPS"),
		("origin", json!("https://user@plugins.example"), "HTTPS"),
		("origin", json!("https://user:pw@plugins.example"), "HTTPS"),
	] {
		let mut raw = serde_json::to_value(plugin()).unwrap();
		raw[field] = value;
		let listed: Plugin = serde_json::from_value(raw).unwrap();
		let refused = listed.validate().unwrap_err();
		assert!(refused.contains(reason), "{field}: {refused}");
	}
}

fn artifact() -> Artifact {
	let manifest = json!({
		"$schema": crate::agent_plugin::PLUGIN_SCHEMA, "name": "report-tools", "version": "1.2.0"
	})
	.to_string();
	let files = [crate::agent_plugin::PluginFile {
		path: "plugin.json".into(),
		bytes: manifest.clone().into_bytes(),
	}];
	Artifact {
		plugin_id: Uuid::nil(),
		version: "1.2.0".into(),
		digest: crate::agent_plugin::load(&files).unwrap().digest,
		entitlement_expires_at: None,
		files: [("plugin.json".to_owned(), STANDARD.encode(manifest))].into(),
	}
}

#[test]
fn an_artifact_is_bound_to_its_version_and_its_exact_files() {
	let valid = artifact();
	let size = STANDARD.decode(&valid.files["plugin.json"]).unwrap().len();
	assert_eq!(valid.validate(), Ok(size));
	let with = |path: &str, content: String| {
		let mut changed = artifact();
		changed.files.insert(path.into(), content);
		changed
	};
	let empty = || STANDARD.encode("");
	let version = |version: &str| Artifact {
		version: version.into(),
		..artifact()
	};
	let long = format!("1.2.0-{}", "a".repeat(128));
	for (changed, reason) in [
		(version("1.2"), "invalid semantic version"),
		(version(&long), "invalid semantic version"),
		(version("1.3.0"), "manifest version differs"),
		(
			Artifact {
				files: BTreeMap::new(),
				..artifact()
			},
			"file count",
		),
		(with("/etc/passwd", empty()), "artifact path"),
		(with("a/../b", empty()), "artifact path"),
		(with("a\\b", empty()), "artifact path"),
		(with("日本", empty()), "artifact path"),
		(with("a.md", "*".into()), "artifact base64"),
		(
			with("a.md", "x".repeat(MAX_ARTIFACT_BYTES * 4 / 3 + 5)),
			"too large",
		),
		(with("a.md", STANDARD.encode("added")), "digest mismatch"),
		(
			with("plugin.json", STANDARD.encode("{}")),
			"invalid Agent Plugin",
		),
	] {
		let refused = changed.validate().unwrap_err();
		assert!(refused.contains(reason), "{reason}: {refused}");
	}
}

#[test]
fn an_entitlement_ends_at_its_expiry() {
	let now = DateTime::<Utc>::UNIX_EPOCH;
	let entitlement = |expires_at| Entitlement {
		plugin_id: Uuid::nil(),
		owner: LibraryOwner::Account(Uuid::nil()),
		expires_at,
		billing_event_id: None,
	};
	assert!(entitlement(None).active_at(now));
	assert!(entitlement(Some(now + chrono::Duration::seconds(1))).active_at(now));
	assert!(!entitlement(Some(now)).active_at(now));
}
