use super::*;
use crate::{ports::registry::CoreToolCatalog, registry::DefinitionValidation};
use aidash_domain::{capabilities::CoreCapabilities, provider::ToolSpec, registry::Entry};
use rstest::{fixture, rstest};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

struct CoreContracts;
impl CoreToolCatalog for CoreContracts {
	fn specifications(&self, _: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
}
/// The receiving Node's address; its registry belongs to `aidash://receiver`.
fn receiver() -> String {
	aidash_domain::nodes::NodeAddress::derived("aidash://receiver", "receiver").to_string()
}
#[fixture]
fn validation() -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(CoreContracts))
}
#[fixture]
fn inspection() -> Inspection {
	let agent: Entry = serde_json::from_value(
		json!({"id":"a","version":"1.0.0","kind":"agent","name":{"en":"A"},"description":{"en":""},
        "config":{"bindings":[],"remove_default":[],"model":{"id":"m","version":"1.0.0"},"instructions":"Do work."}}),
	)
	.unwrap();
	let model: Entry = serde_json::from_value(
		json!({"id":"m","version":"1.0.0","kind":"model","name":{"en":"M"},"description":{"en":""},
        "config":{"credential_env":"RECEIVER_ONLY","endpoint":"https://receiver-only.invalid"}}),
	)
	.unwrap();
	let snapshot = crate::test_support::resolve("aidash://receiver", &agent, true, vec![model]);
	let agent = crate::OutsideTx::test_root(async |outside| {
		snapshot
			.definitions
			.iter()
			.find(outside, |d| d.identity == snapshot.agent)
			.await
	})
	.unwrap()
	.definition
	.clone();
	Inspection {
		task_model: None,
		binding_snapshot: snapshot.clone(),
		generation: None,
		lineage: vec![],
		node_id: receiver(),
		authority_digest: format!("sha256:{}", "a".repeat(64)),
		agent: agent.clone(),
		definitions: snapshot
			.definitions
			.into_iter()
			.map(|d| d.definition)
			.map(|entry| aidash_domain::federation::execution::Definition {
				entry: EntityRef {
					id: entry.id.clone(),
					version: entry.version.clone(),
				},
				kind: entry.kind.clone(),
				digest: digest(&serde_json::to_value(&entry).unwrap()),
				metadata: entry,
			})
			.collect(),
		semantic_memory: 0,
	}
}
fn expected() -> EntityRef {
	EntityRef {
		id: "a".into(),
		version: "1.0.0".into(),
	}
}
#[rstest]
fn exact_receiver_dependencies_do_not_resolve_remote_credentials(
	validation: DefinitionValidation,
	inspection: Inspection,
) {
	validate_inspection(
		&validation,
		&inspection,
		&receiver(),
		&expected(),
		&Search::default(),
	)
	.unwrap();
}
#[rstest]
#[case("node")]
#[case("authority_digest")]
#[case("agent")]
#[case("metadata_id")]
#[case("metadata_kind")]
#[case("definition_digest")]
#[case("missing_dependency")]
#[case("duplicate_dependency")]
#[case("conflicting_dependency_kind")]
fn rebound_or_incomplete_receiver_definitions_are_rejected(
	validation: DefinitionValidation,
	mut inspection: Inspection,
	#[case] mutation: &str,
) {
	match mutation {
		"node" => inspection.node_id = "aidash://other/some-node".into(),
		"authority_digest" => inspection.authority_digest = "sha256:short".into(),
		"agent" => inspection.agent.id = "other".into(),
		"metadata_id" => inspection.definitions[1].metadata.id = "other".into(),
		"metadata_kind" => {
			crate::OutsideTx::test_root(async |outside| {
				inspection
					.definitions
					.iter_mut()
					.find(outside, |d| d.kind == "model")
					.await
			})
			.unwrap()
			.metadata
			.kind = "tool".into()
		}
		"definition_digest" => {
			inspection.definitions[1].digest = format!("sha256:{}", "b".repeat(64))
		}
		"missing_dependency" => {
			inspection.definitions.pop();
		}
		"duplicate_dependency" => inspection.definitions[1] = inspection.definitions[0].clone(),
		"conflicting_dependency_kind" => {
			inspection.agent.config["tools"] = json!([{"id":"m","version":"1.0.0"}])
		}
		_ => panic!("unknown mutation"),
	}
	assert!(matches!(
		validate_inspection(
			&validation,
			&inspection,
			&receiver(),
			&expected(),
			&Search::default()
		),
		Err(Error::Upstream(_) | Error::Json(_))
	));
}
#[rstest]
fn receiver_agent_must_match_the_requested_capability(
	validation: DefinitionValidation,
	inspection: Inspection,
) {
	let requirements = Search {
		capability: Some("unadvertised".into()),
		..Default::default()
	};
	assert!(matches!(
		validate_inspection(
			&validation,
			&inspection,
			&receiver(),
			&expected(),
			&requirements
		),
		Err(Error::Upstream(_))
	));
}

#[rstest]
#[case("projection_version", "legacy")]
#[case("harness_contract", "legacy@1")]
fn a_retired_receiver_pin_is_a_typed_conflict(
	validation: DefinitionValidation,
	mut inspection: Inspection,
	#[case] field: &str,
	#[case] pin: &str,
) {
	inspection.agent.config[field] = json!(pin);
	let metadata = digest(&serde_json::to_value(&inspection.agent).unwrap());
	let snapshot = &mut inspection.binding_snapshot;
	let root = crate::OutsideTx::test_root(async |outside| {
		snapshot
			.definitions
			.iter_mut()
			.find(outside, |entry| entry.identity == snapshot.agent)
			.await
	})
	.unwrap();
	root.definition = inspection.agent.clone();
	root.digest = metadata.clone();
	let root = crate::OutsideTx::test_root(async |outside| {
		inspection
			.definitions
			.iter_mut()
			.find(outside, |entry| entry.kind == "agent")
			.await
	})
	.unwrap();
	root.metadata = inspection.agent.clone();
	root.digest = metadata;

	assert!(matches!(
		validate_inspection(&validation, &inspection, &receiver(), &expected(), &Search::default()),
		Err(Error::ProjectionRetired(message)) if message.contains(pin)
	));
}
