use super::*;
use crate::marketplace::{installations, publication};
use crate::tool::providers::core_descriptor;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

fn entry() -> Entry {
	serde_json::from_value(json!({
		"id":"source", "version":"1.0.0", "kind":"skill",
		"name":{"en":"Source"}, "description":{"en":"Fixture"},
		"config":{"instructions":"Read the report."}
	}))
	.unwrap()
}

fn version() -> Version {
	let package = Package {
		entity: entry(),
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	};
	let manifest_source = serde_json::to_string(&package).unwrap();
	Version {
		key: "key".into(),
		workspace_id: WorkspaceId::new(Uuid::from_u128(1)),
		package_id: "source".into(),
		version: "1.0.0".into(),
		kind: "skill".into(),
		publisher: "fixture".into(),
		source: reference(&package.entity),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: Default::default(),
	}
}

#[test]
fn frozen_manifest_rejects_content_tampering_and_kind_mismatch() {
	let valid = version();
	assert_eq!(manifest(&valid).unwrap().entity, entry());
	let mut tampered = valid.clone();
	tampered.manifest_source.push(' ');
	assert!(matches!(manifest(&tampered), Err(Error::Conflict(_))));
	let mut wrong_kind = valid;
	wrong_kind.kind = "agent".into();
	assert!(matches!(manifest(&wrong_kind), Err(Error::Conflict(_))));
}

#[test]
fn installations_keep_their_own_workspace_and_the_original_content_identity() {
	let source = version();
	let receiver = WorkspaceId::new(Uuid::from_u128(2));
	let local = prospective_installation(receiver, &source.key);
	assert_ne!(local.id, installation_id(source.workspace_id, &source.key));
	assert!(
		!publication::initial_audience(&source)
			.workspaces
			.contains(&receiver)
	);
	let staged = installations::stage_revision(
		local,
		&source,
		json!({}),
		(entry(), vec![], vec![]),
		Uuid::from_u128(3),
	);
	let mut copy = staged.revision.entry;
	assert_eq!(copy.installation.as_ref().unwrap().workspace_id, receiver);
	assert_eq!(staged.revision.source.workspace_id, source.workspace_id);
	assert_eq!(content(&entry()), content(&copy));
	copy.config["instructions"] = json!("Read a different report.");
	assert_ne!(content(&entry()), content(&copy));
	assert_eq!(staged.installation.active_revision, None);
	let active = installations::activation(staged.installation, 1, true);
	assert_eq!(active.active_revision, Some(1));
	assert_eq!(
		installations::activation(active, 1, false).active_revision,
		None
	);
}

fn substitute(id: &str) -> DependencyBinding {
	DependencyBinding {
		source: EntityRef {
			id: id.into(),
			version: "1.0.0".into(),
		},
		target: EntityRef {
			id: format!("installed-{id}"),
			version: "4.0.0".into(),
		},
	}
}

#[test]
fn agent_rewrite_resolves_the_model_and_normalizes_local_bindings() {
	let mut agent = entry();
	agent.kind = "agent".into();
	agent.config = json!({
		"exposure":{"version":"deferred@1"},
		"instructions":"Read the report.",
		"model":{"id":"reader", "version":"1.0.0"},
		"bindings":[{"kind":"skill", "target":{"id":"source","version":"1.0.0"}}]
	});
	agent.normalize_agent().unwrap();
	rewrite(&mut agent, &[substitute("reader"), substitute("source")]).unwrap();
	assert_eq!(agent.config["instructions"], "Read the report.");
	assert_eq!(
		agent.config["model"],
		json!({"id":"installed-reader","version":"4.0.0"})
	);
	assert!(agent.normalized_bindings().unwrap().iter().any(|b| {
		b.binding.target.id == "installed-source" && b.binding.target.version == "4.0.0"
	}));
}

#[test]
fn bundle_substitutions_only_rewrite_exactly_matched_members() {
	let mut bundle = entry();
	bundle.kind = "bundle".into();
	bundle.config = json!({"members":[
		{"id":"shell","version":"1.0.0"},
		{"id":"unbound","version":"2.0.0"}
	]});
	rewrite(&mut bundle, &[substitute("shell"), substitute("unbound")]).unwrap();
	assert_eq!(
		bundle.config["members"],
		json!([
			{"id":"installed-shell","version":"4.0.0"},
			{"id":"unbound","version":"2.0.0"}
		])
	);
}

#[rstest]
#[case("outbound_get")]
#[case("shell")]
fn installed_descriptors_use_the_rebound_lifecycle(#[case] operation: &str) {
	let descriptor = core_descriptor(operation).unwrap();
	let bindings: Vec<_> = descriptor
		.lifecycle
		.as_ref()
		.map_or_else(Vec::new, |lifecycle| {
			[&lifecycle.poll, &lifecycle.cancel]
				.into_iter()
				.map(|reference| DependencyBinding {
					source: reference.local(),
					target: EntityRef {
						id: format!("mkt-{}", reference.id),
						version: reference.version.clone(),
					},
				})
				.collect()
		});
	let mut installed = entry();
	installed.id = format!("mkt-{operation}");
	installed.kind = "tool".into();
	installed.config = serde_json::to_value(descriptor).unwrap();
	rewrite(&mut installed, &bindings).unwrap();
	let identity = QualifiedRef::from(reference(&installed));
	let rewritten: ToolDescriptor = serde_json::from_value(installed.config).unwrap();
	rewritten.declared_contract(identity).unwrap();
	if let Some(lifecycle) = rewritten.lifecycle {
		for (reference, binding) in [&lifecycle.poll, &lifecycle.cancel]
			.into_iter()
			.zip(bindings)
		{
			assert_eq!(reference.local(), binding.target);
		}
	}
}
