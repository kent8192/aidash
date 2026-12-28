use super::*;
use rstest::{fixture, rstest};
use serde_json::json;

#[fixture]
pub(super) fn inspection() -> Inspection {
	serde_json::from_value(json!({"node_id":"aidash://receiver","authority_digest":"sha256:pinned",
        "agent":{"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":""}},
        "definitions":[],"binding_snapshot":{"schema_version":1,"agent":{"registry_deployment":"aidash://receiver","id":"agent","version":"1.0.0"},"remote":true,"bindings":[],"definitions":[]}})).unwrap()
}
#[rstest]
#[case(0, 0, true)]
#[case(0, 1, true)]
#[case(1, 1, true)]
#[case(1, 0, false)]
#[case(1, 2, false)]
fn only_an_unrequested_semantic_version_is_a_matching_wildcard(
	inspection: Inspection,
	#[case] pinned_version: u32,
	#[case] fresh_version: u32,
	#[case] matches: bool,
) {
	let mut pinned = inspection.clone();
	pinned.semantic_memory = pinned_version;
	let mut fresh = inspection;
	fresh.semantic_memory = fresh_version;
	assert_eq!(fresh.satisfies(&pinned), matches);
}
#[rstest]
#[case("node_id",json!("aidash://other"))]
#[case("authority_digest",json!("sha256:changed"))]
#[case("generation",json!({"revision":2}))]
fn every_pinned_authority_or_provider_change_breaks_matching(
	inspection: Inspection,
	#[case] field: &str,
	#[case] changed: serde_json::Value,
) {
	let mut wire = serde_json::to_value(&inspection).unwrap();
	wire[field] = changed;
	let fresh: Inspection = serde_json::from_value(wire).unwrap();
	assert!(!fresh.satisfies(&inspection));
}
#[rstest]
fn pinned_agent_metadata_and_definitions_are_exact(inspection: Inspection) {
	let mut changed = inspection.clone();
	changed
		.agent
		.description
		.insert("en".into(), "Changed".into());
	assert!(!changed.satisfies(&inspection));
	let mut changed = inspection.clone();
	changed.definitions.push(Definition {
		entry: EntityRef {
			id: "extra".into(),
			version: "1.0.0".into(),
		},
		kind: "agent".into(),
		digest: "digest".into(),
		metadata: inspection.agent.clone(),
	});
	assert!(!changed.satisfies(&inspection));
}
#[rstest]
fn optional_protocol_extensions_keep_their_legacy_omission(inspection: Inspection) {
	let wire = serde_json::to_value(&inspection).unwrap();
	for field in ["generation", "lineage", "semantic_memory"] {
		assert!(wire.get(field).is_none());
	}
	let mut changed = wire;
	changed["caller_authority"] = json!(true);
	assert!(serde_json::from_value::<Inspection>(changed).is_err());
}

#[rstest]
#[case::origin("registry_deployment", json!("aidash://other"))]
#[case::version("version", json!("2.0.0"))]
fn substituted_binding_snapshot_is_rejected_even_when_legacy_inspection_fields_match(
	inspection: Inspection,
	#[case] field: &str,
	#[case] value: serde_json::Value,
) {
	let mut changed = inspection.clone();
	let mut snapshot = serde_json::to_value(&changed.binding_snapshot).unwrap();
	snapshot["agent"][field] = value;
	changed.binding_snapshot = serde_json::from_value(snapshot).unwrap();
	assert!(!changed.satisfies(&inspection));
}

#[fixture]
fn described(inspection: Inspection) -> serde_json::Value {
	json!({
		"grant_id": Uuid::nil(),
		"source_node": "aidash://home",
		"target_node": "aidash://receiver",
		"source_tenant": "acme",
		"source_subject": "alice",
		"task": {"id":Uuid::nil(),"thread_id":Uuid::nil(),"title":"Task","description":"Describe","status":"OPEN","requirements":{},"owner":null,"created_by":"human","dependencies":[],"parent_id":null,"revision":1,"created_at":"2026-10-02T00:00:00Z"},
		"inspection": inspection,
		"expires_at": "2026-10-02T00:00:00Z",
	})
}
#[rstest]
fn a_reply_without_a_corpus_digest_is_a_valid_older_protocol_reply(described: serde_json::Value) {
	let reply = Described::from_value(described.clone()).unwrap();
	assert_eq!(reply.corpus_digest, None);
	// The Description parses unchanged and re-serializes without the field.
	assert_eq!(serde_json::to_value(&reply).unwrap(), described);
}
#[rstest]
fn the_corpus_digest_is_split_from_the_description_it_would_otherwise_change(
	described: serde_json::Value,
) {
	let mut wire = described.clone();
	wire["corpus_digest"] = json!("sha256:corpus");
	let reply = Described::from_value(wire.clone()).unwrap();
	assert_eq!(reply.corpus_digest.as_deref(), Some("sha256:corpus"));
	// Admission and refresh compare the Description with the pinned copy; the
	// digest must not take part, or every corpus change would revoke the Run.
	assert_eq!(serde_json::to_value(&reply.description).unwrap(), described);
	assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
}
#[rstest]
fn a_malformed_digest_or_an_unknown_description_field_is_rejected(described: serde_json::Value) {
	let mut wrong_type = described.clone();
	wrong_type["corpus_digest"] = json!(7);
	assert!(Described::from_value(wrong_type).is_err());
	let mut unknown = described;
	unknown["caller_authority"] = json!(true);
	assert!(Described::from_value(unknown).is_err());
}

/// The release whose exposure tools an inspection binds.
#[derive(Clone, Copy, PartialEq)]
enum Release {
	/// Everything at 1.0.0, with the retired unload tool and a saved normalization.
	Before0138,
	/// ADR 0272: describe and load at 1.1.0, search still at 1.0.0.
	After0138,
	Current,
}

fn deferred_remote_inspection(release: Release, with_budgets: bool) -> Inspection {
	use crate::registry::{
		bindings::{
			AgentBindings, AgentNormalization, BINDING_SCHEMA, Binding, BindingOrigin,
			BindingSnapshot, NormalizedBinding, QualifiedRef, ResolvedBinding, ResolvedDefinition,
			canonical_exposure_entry, canonical_retired_capability_unload,
			retired_capability_unload_contract_digest, tests::context_fixture,
		},
		rules::digest,
	};
	use crate::tool::providers::{core_descriptor, remote_exclusion};
	use std::collections::BTreeMap;

	let node = "aidash://receiver";
	let pre_0138 = release == Release::Before0138;
	let exposure = if pre_0138 && with_budgets {
		json!({
			"version": "deferred@1",
			"metadata_bytes": 4096,
			"schema_bytes": 16384,
			"skill_bytes": 32768
		})
	} else {
		json!({"version": "deferred@1"})
	};
	let file_read_ver = QualifiedRef::builtin(node, "file_read").version;
	let config = json!({
		"model": {"id": "m", "version": "1.0.0"},
		"instructions": "Work remotely.",
		"exposure": exposure,
		"bindings": [{
			"kind": "tool",
			"target": {"registry_deployment": node, "id": "aidash.file_read", "version": file_read_ver},
			"alias": "file_read",
			"narrow": {}
		}]
	});
	let mut normalized = AgentBindings::from_stored(config.clone())
		.unwrap()
		.normalize(node)
		.unwrap();
	if release != Release::Current {
		for item in &mut normalized {
			let target = &mut item.binding.target;
			match target.id.as_str() {
				"aidash.capability_search" | "aidash.skill_asset_read" => {
					target.version = "1.0.0".into();
				}
				"aidash.capability_describe" | "aidash.capability_load" => {
					target.version = if pre_0138 { "1.0.0" } else { "1.1.0" }.into();
				}
				_ => {}
			}
		}
	}
	if pre_0138 {
		let load_idx = normalized
			.iter()
			.position(|item| item.binding.target.id == "aidash.capability_load")
			.unwrap();
		normalized.insert(
			load_idx + 1,
			NormalizedBinding {
				binding: Binding::tool(QualifiedRef {
					registry_deployment: node.into(),
					id: "aidash.capability_unload".into(),
					version: "1.0.0".into(),
				}),
				origin: BindingOrigin::Required,
			},
		);
	}
	let mut agent_entry: Entry = serde_json::from_value(json!({
		"id": "agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Agent"},
		"description": {"en": "Remote deferred Agent"},
		"schema": {},
		"config": config,
	}))
	.unwrap();
	if pre_0138 {
		agent_entry.binding_normalization = Some(AgentNormalization {
			schema_version: BINDING_SCHEMA,
			registry_deployment: node.into(),
			bindings: normalized.clone(),
		});
	}

	let mut snap_defs: BTreeMap<QualifiedRef, ResolvedDefinition> = BTreeMap::new();
	let mut snap_binds: BTreeMap<QualifiedRef, ResolvedBinding> = BTreeMap::new();
	let mut top_defs: BTreeMap<(String, String), Definition> = BTreeMap::new();
	let mut insert_def = |id: QualifiedRef, entry: Entry| {
		let d = digest(&serde_json::to_value(&entry).unwrap());
		top_defs.insert(
			(entry.id.clone(), entry.version.clone()),
			Definition {
				entry: id.local(),
				kind: entry.kind.clone(),
				digest: d.clone(),
				metadata: entry.clone(),
			},
		);
		snap_defs.insert(
			id.clone(),
			ResolvedDefinition {
				identity: id,
				digest: d,
				definition: entry,
			},
		);
	};

	let agent_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "agent".into(),
		version: "1.0.0".into(),
	};
	insert_def(agent_ref.clone(), agent_entry.clone());

	let model_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "m".into(),
		version: "1.0.0".into(),
	};
	let model_entry: Entry = serde_json::from_value(json!({
		"id": "m",
		"version": "1.0.0",
		"kind": "model",
		"name": {"en": "Model"},
		"description": {"en": "Model"},
		"schema": {},
		"config": {}
	}))
	.unwrap();
	insert_def(model_ref, model_entry);

	for item in &normalized {
		let target = &item.binding.target;
		if let Some((binding, context)) = context_fixture(item) {
			snap_binds.insert(target.clone(), binding);
			for def in context {
				insert_def(def.identity, def.definition);
			}
			continue;
		}
		assert_eq!(
			item.binding.kind,
			crate::registry::bindings::BindingKind::Tool
		);
		let operation = target.id.trim_start_matches("aidash.");
		let (entry, contract_digest, excluded_reason) = if operation == "capability_unload" {
			(
				canonical_retired_capability_unload(node),
				retired_capability_unload_contract_digest(node),
				None,
			)
		} else {
			let descriptor = core_descriptor(node, operation).unwrap();
			let contract = descriptor.declared_contract(target.clone()).unwrap();
			let excluded = remote_exclusion(item.origin, &contract).unwrap();
			let entry =
				canonical_exposure_entry(node, operation, &target.version).unwrap_or_else(|| {
					serde_json::from_value(json!({
						"id": target.id,
						"version": target.version,
						"kind": "tool",
						"name": {"en": operation},
						"description": {"en": operation},
						"schema": {},
						"config": serde_json::to_value(&descriptor).unwrap(),
					}))
					.unwrap()
				});
			(entry, contract.digest().unwrap(), excluded)
		};
		let d = digest(&serde_json::to_value(&entry).unwrap());
		insert_def(target.clone(), entry.clone());
		snap_binds.insert(
			target.clone(),
			ResolvedBinding {
				identity: target.clone(),
				origin: item.origin,
				digest: d,
				alias: Some(
					item.binding
						.alias
						.clone()
						.unwrap_or_else(|| operation.into()),
				),
				narrow: item.binding.narrow.clone(),
				provider_contract_digest: Some(contract_digest),
				provider_implementation: excluded_reason
					.is_none()
					.then(|| "core:aidash-0.1.0".into()),
				excluded_reason,
				installation: None,
				definition: entry,
			},
		);
	}

	let snapshot = BindingSnapshot {
		schema_version: BINDING_SCHEMA,
		agent: agent_ref,
		task_model: None,
		remote: true,
		bindings: snap_binds.into_values().collect(),
		definitions: snap_defs.into_values().collect(),
		agent_plugins: vec![],
	};
	snapshot.validate().unwrap();
	Inspection {
		task_model: None,
		binding_snapshot: snapshot,
		generation: None,
		lineage: vec![],
		node_id: node.into(),
		authority_digest: "sha256:pinned".into(),
		agent: agent_entry,
		definitions: top_defs.into_values().collect(),
		semantic_memory: 1,
	}
}

/// A grant saved between 0138 and #1856 has no retired tool, only older exposure tools.
#[test]
fn continuing_remote_grant_reconciles_the_exposure_tools_that_required_a_digest() {
	let saved = deferred_remote_inspection(Release::After0138, false);
	let fresh = deferred_remote_inspection(Release::Current, false);
	assert!(!fresh.satisfies(&saved));
	assert!(fresh.clone().pinned_by(&saved).satisfies(&saved));
	// A receiver older than the grant never stands in for the tools the grant pinned.
	assert!(!saved.pinned_by(&fresh).satisfies(&fresh));
}

#[rstest]
#[case::with_retired_budgets(true, Release::Current)]
#[case::unchanged_config_stale_unload_normalization(false, Release::Current)]
#[case::receiver_upgraded_only_past_0138(true, Release::After0138)]
fn continuing_remote_grant_pinned_by_reconciles_migration_0138_exposure_upgrade(
	#[case] with_budgets: bool,
	#[case] receiver: Release,
) {
	let saved = deferred_remote_inspection(Release::Before0138, with_budgets);
	let fresh = deferred_remote_inspection(receiver, false);

	// Without reconciliation, the upgraded receiver closure differs on its newer exposure
	// tools, omitted capability_unload, and migrated Agent metadata.
	assert!(!fresh.satisfies(&saved));

	// Continuing grant reconciles only the exact differences of those upgrades.
	let reconciled = fresh.clone().pinned_by(&saved);
	assert_eq!(reconciled.agent, saved.agent, "agent mismatch");
	assert_eq!(
		reconciled.binding_snapshot.definitions, saved.binding_snapshot.definitions,
		"snapshot definitions mismatch"
	);
	assert_eq!(
		reconciled.binding_snapshot.bindings, saved.binding_snapshot.bindings,
		"snapshot bindings mismatch"
	);
	assert_eq!(
		reconciled.definitions, saved.definitions,
		"top-level definitions mismatch"
	);
	assert!(reconciled.satisfies(&saved));

	// Recorded independently with the pre-0138 descriptor on aidash://receiver.
	let retired = "sha256:369432b2837463443886bf5fed344bd7883c81badc16c844df10cd3648dce684";
	let contract = |inspection: &Inspection, operation: &str| {
		inspection
			.binding_snapshot
			.bindings
			.iter()
			.find(|binding| binding.identity.id == operation)
			.unwrap()
			.provider_contract_digest
			.clone()
			.unwrap()
	};
	assert_eq!(contract(&saved, "aidash.capability_unload"), retired);
	let replace_contract = |inspection: &mut Inspection, operation: &str, digest: String| {
		inspection
			.binding_snapshot
			.bindings
			.iter_mut()
			.find(|binding| binding.identity.id == operation)
			.unwrap()
			.provider_contract_digest = Some(digest);
	};
	for id in [
		"aidash.capability_search",
		"aidash.capability_describe",
		"aidash.capability_load",
		"aidash.skill_asset_read",
	] {
		if contract(&saved, id) == contract(&fresh, id) {
			// The receiver has not moved this tool since the grant.
			assert!(receiver == Release::After0138, "{id}");
			continue;
		}
		let mut forged = fresh.clone();
		replace_contract(&mut forged, id, contract(&saved, id));
		assert!(!forged.pinned_by(&saved).satisfies(&saved), "{id}");
		let mut forged = saved.clone();
		replace_contract(&mut forged, id, contract(&fresh, id));
		assert!(!fresh.clone().pinned_by(&forged).satisfies(&forged), "{id}");
	}
	let mut other_deployment = saved.clone();
	replace_contract(
		&mut other_deployment,
		"aidash.capability_unload",
		crate::registry::bindings::retired_capability_unload_contract_digest("aidash://elsewhere"),
	);
	assert!(
		!fresh
			.clone()
			.pinned_by(&other_deployment)
			.satisfies(&other_deployment)
	);

	// Revoking or altering any real active tool must still fail satisfies.
	let mut altered_tool = fresh.clone();
	let file_read_def = altered_tool
		.definitions
		.iter_mut()
		.find(|d| d.entry.id == "aidash.file_read")
		.unwrap();
	file_read_def
		.metadata
		.description
		.insert("en".into(), "Tampered".into());
	file_read_def.digest = crate::registry::rules::digest(&json!(file_read_def.metadata));
	assert!(!altered_tool.pinned_by(&saved).satisfies(&saved));

	// Altering the Agent's authored instructions must still fail satisfies.
	let mut altered_agent = fresh.clone();
	altered_agent.agent.config["instructions"] = json!("Tampered instructions.");
	assert!(!altered_agent.pinned_by(&saved).satisfies(&saved));

	// Removing or excluding an active exposure tool on the receiver must block reconciliation.
	let mut excluded_load = fresh.clone();
	excluded_load
		.binding_snapshot
		.bindings
		.iter_mut()
		.find(|b| b.identity.id == "aidash.capability_load")
		.unwrap()
		.excluded_reason = Some("revoked".into());
	assert!(!excluded_load.pinned_by(&saved).satisfies(&saved));

	// Spoofing retired capability_unload metadata in the saved inspection must never reconcile.
	let mut spoofed_saved = saved;
	let unload_top = spoofed_saved
		.definitions
		.iter_mut()
		.find(|d| d.entry.id == "aidash.capability_unload")
		.unwrap();
	unload_top
		.metadata
		.description
		.insert("en".into(), "Spoofed".into());
	unload_top.digest = crate::registry::rules::digest(&json!(unload_top.metadata));
	assert!(!fresh.pinned_by(&spoofed_saved).satisfies(&spoofed_saved));
}
