//! System declarations cover the builtins of every Exposure policy.
use super::*;
use crate::ports::{
	Credentials,
	registry::{CoreToolCatalog, DefinitionLookup, DefinitionWriter},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::decision::{Hook, Mode};
use aidash_domain::{
	capabilities::CoreCapabilities,
	provider::ToolSpec,
	registry::EntityRef,
	tool::providers::{ToolDescriptor, core_provider},
};
use std::{collections::BTreeMap, sync::Arc};

mod latest_policies;

const NODE: &str = "aidash://local";

/// SHA-256 of the serialized Entries built by ea1b2a69ef, using the same
/// Node and following each explicit tool binding of both historical Agents.
#[test]
fn historical_conductor_declarations_keep_their_bytes() {
	use sha2::{Digest, Sha256};

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let pinned: BTreeMap<_, _> = pinned_declarations(&validation, NODE)
		.unwrap()
		.map(|entry| (format!("{}@{}", entry.id, entry.version), entry))
		.collect();
	let mut actual = BTreeMap::new();
	let mut record = |reference: String| {
		let entry = pinned
			.get(&reference)
			.unwrap_or_else(|| panic!("missing declaration {reference}"));
		let bytes = serde_json::to_vec(entry).unwrap();
		actual.insert(reference, format!("{:x}", Sha256::digest(bytes)));
	};
	for version in ["0.1.3", "0.1.4"] {
		record(format!("{}@{version}", conductor::GUIDE));
		let agent = format!("{}@{version}", conductor::ID);
		record(agent.clone());
		for binding in pinned[&agent].config["bindings"].as_array().unwrap() {
			if binding["kind"] == "tool" {
				let target = &binding["target"];
				record(format!(
					"{}@{}",
					target["id"].as_str().unwrap(),
					target["version"].as_str().unwrap(),
				));
			}
		}
	}
	let expected: BTreeMap<String, String> = serde_json::from_str(include_str!(
		"legacy/conductor_0_1_3_and_0_1_4_digests.json"
	))
	.unwrap();
	for (reference, digest) in &expected {
		assert_eq!(actual.get(reference), Some(digest), "{reference}");
	}
	assert_eq!(actual.len(), expected.len());
	// The base shipped the Work Queue guide before Playbooks. Its agent
	// retains all 0.1.4 bindings except for the exact guide reference.
	let mut queue = pinned["aidash.conductor@0.1.4"].clone();
	queue.version = "0.1.5".into();
	queue.config["bindings"][0]["target"]["version"] = json!("0.1.5");
	assert_eq!(pinned["aidash.conductor@0.1.5"], queue);
	let text = pinned["aidash.conducting-guide@0.1.5"].config["instructions"]
		.as_str()
		.unwrap();
	assert_eq!(
		format!("{:x}", Sha256::digest(text.as_bytes())),
		"fd14bbb822149adeb3548bea4a72f83a7eac4c02d6c1dc13b73eb3ba600eca25"
	);
	let current = format!("{}@{}", conductor::ID, conductor::VERSION);
	let draft = &pinned["aidash.playbook_draft@1.0.0"];
	for (reference, digest) in [
		// The base introduced written Threads at 0.1.6 before Playbooks.
		// ADR 0272 retired deferred exposure budget fields from all deferred Conductors.
		(
			"aidash.conductor@0.1.6",
			"0d402fa6ebe90904f808cf956c48794a545b8e23db45fd4c245c213cdb85e005",
		),
		(
			"aidash.conducting-guide@0.1.6",
			"77bfab4901549444afdcb1181355b4c506c137c983a9b11225fdc0c3f1490763",
		),
		(
			"aidash.conductor@0.1.7",
			"718d44b3e8f1c96d0c1c5753c578f889fada454392d6fa7f3bd4538cade94a20",
		),
		(
			"aidash.conducting-guide@0.1.7",
			"9cc97b880f3890bccf9880e8b158727c35fa1b46f44b1265d7589b0395de5bae",
		),
		(
			"aidash.playbook_draft@1.0.0",
			"1940952432166b3e809b42e1f668cceac3a7250a3dee2536f454907102eddb88",
		),
	] {
		let bytes = serde_json::to_vec(&pinned[reference]).unwrap();
		assert_eq!(
			format!("{:x}", Sha256::digest(bytes)),
			digest,
			"{reference}"
		);
	}
	assert!(
		pinned[&current].config["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.any(|binding| {
				binding["target"]["id"] == draft.id && binding["target"]["version"] == draft.version
			})
	);
	assert!(!actual.contains_key("aidash.playbook_draft@1.0.0"));
	for version in aidash_domain::tool::conductor::SUPPORTED_VERSIONS {
		assert_eq!(
			aidash_domain::tool::conductor::permits(conductor::ID, version, "playbook_draft"),
			aidash_domain::tool::conductor::uses_playbooks(version),
		);
	}
}

/// Conductor Requests (ADR 0240, 7f1d1f8538) changed no declaration served
/// before them: Agents pinned to Conductor 0.1.3 to 0.1.16 and their tool
/// versions never see the new fields. Another feature may change a declaration
/// on purpose, because the running build owns them (ADR 0202); it then updates
/// the digest here.
#[test]
fn declarations_before_conductor_requests_keep_their_bytes() {
	use sha2::{Digest, Sha256};

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let actual: BTreeMap<String, String> = pinned_declarations(&validation, NODE)
		.unwrap()
		.map(|entry| {
			let bytes = serde_json::to_vec(&entry).unwrap();
			(
				format!("{}@{}", entry.id, entry.version),
				format!("{:x}", Sha256::digest(bytes)),
			)
		})
		.collect();
	let expected: BTreeMap<String, String> = serde_json::from_str(include_str!(
		"legacy/declarations_before_conductor_requests_digests.json"
	))
	.unwrap();
	// Those added until documents gained Duties (#1659).
	let later: BTreeMap<String, String> = serde_json::from_str(include_str!(
		"legacy/declarations_before_duties_digests.json"
	))
	.unwrap();
	let changed: Vec<_> = expected
		.iter()
		.chain(&later)
		.filter(|(reference, digest)| actual.get(*reference) != Some(*digest))
		.map(|(reference, _)| (reference, actual.get(reference)))
		.collect();
	assert!(changed.is_empty(), "{changed:#?}");
	for entry in pinned_declarations(&validation, NODE).unwrap() {
		let reference = format!("{}@{}", entry.id, entry.version);
		if expected.contains_key(&reference) {
			for field in ["resolves", "dispositions", "uncertain_call"] {
				assert!(
					entry.schema["properties"].get(field).is_none(),
					"{reference}: {field}"
				);
			}
		}
	}
	// The new versions exist beside them.
	for reference in [
		"aidash.conductor@0.1.17",
		"aidash.conducting-guide@0.1.17",
		"aidash.topology_apply@1.5.0",
		"aidash.task_plan_apply@1.4.0",
		"aidash.task_plan_reject@1.1.0",
		"aidash.request_reply@1.0.0",
		"aidash.human_request@1.2.0",
	] {
		assert!(actual.contains_key(reference), "{reference}");
		assert!(!expected.contains_key(reference), "{reference}");
	}
}

/// Tools of the develop seed that the build no longer declares.
const RETIRED_TOOLS: [&str; 8] = [
	"aidash.artifact_publish",
	"aidash.capability_unload",
	"aidash.memory_mutate",
	"aidash.memory_recall",
	"aidash.memory_reflect",
	"aidash.skill_list",
	"aidash.skill_load",
	"aidash.skill_read",
];

/// Remote Grants reconcile an upgraded receiver against these exact entries, so
/// each declared version of an exposure tool needs its canonical one (#2506).
#[test]
fn every_exposure_tool_version_has_its_exact_canonical_entry() {
	use aidash_domain::registry::bindings::{
		EXPOSURE_TOOLS, SKILL_ASSET_READ, canonical_exposure_entry,
	};

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut compared = 0;
	for entry in entries(&validation, NODE)
		.unwrap()
		.into_iter()
		.chain(legacy_exposure_entries(&validation, NODE).unwrap())
	{
		let operation = entry.id.trim_start_matches("aidash.");
		if EXPOSURE_TOOLS.contains(&operation) || operation == SKILL_ASSET_READ {
			assert_eq!(
				canonical_exposure_entry(NODE, operation, &entry.version).as_ref(),
				Some(&entry),
				"{}@{}",
				entry.id,
				entry.version
			);
			compared += 1;
		}
	}
	assert_eq!(compared, 10);
}

#[test]
fn compare_develop_builtin_declarations() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let current = entries(&validation, NODE).unwrap();
	let legacy = legacy_journal_entries(&validation, NODE)
		.unwrap()
		.into_iter()
		.chain(legacy_workspace_entries(&validation, NODE).unwrap())
		.chain(legacy_exposure_entries(&validation, NODE).unwrap())
		.chain(legacy_goal_entries(&validation, NODE).unwrap())
		.chain(legacy_file_entries(&validation, NODE).unwrap())
		.chain(pre_scratch_entries(&validation, NODE).unwrap())
		.chain(legacy_task_model_entries(&validation, NODE).unwrap())
		.chain(legacy_exposure_entries(&validation, NODE).unwrap())
		.chain(legacy_conducted_tool_entries(&validation, NODE).unwrap())
		.chain(pinned_human_entries(&validation, NODE).unwrap())
		.collect::<Vec<_>>();
	let mut seen = std::collections::BTreeSet::new();
	let mut changed = vec![];
	for old in crate::test_support::migrated_develop_seed()
		.iter()
		.filter(|entry| entry.kind == "tool")
	{
		if !seen.insert(old.id.clone()) {
			continue;
		}
		if RETIRED_TOOLS.contains(&old.id.as_str()) {
			assert!(!current.iter().any(|entry| entry.id == old.id));
			continue;
		}
		let now = current
			.iter()
			.find(|entry| entry.id == old.id)
			.expect("develop operation missing");
		if now.description != old.description
			|| now.schema != old.schema
			|| now.config != old.config
		{
			println!(
				"{}@{}: description={} schema={} config={}",
				old.id,
				old.version,
				now.description != old.description,
				now.schema != old.schema,
				now.config != old.config
			);
			assert_ne!(
				now.version, old.version,
				"{} changed without a version bump",
				old.id
			);
			assert_eq!(
				legacy
					.iter()
					.find(|entry| entry.id == old.id && entry.version == old.version),
				Some(old)
			);
			changed.push(old.id.clone());
		} else if now.version != old.version {
			// Bumped for #745 where the test catalog cannot show the change; the
			// old declaration must stay seeded byte for byte.
			assert!(legacy.contains(old), "{}@{} not kept", old.id, old.version);
		} else {
			assert_eq!(now, old);
		}
	}
	assert_eq!(
		changed,
		[
			"aidash.workspace_read",
			"aidash.human_request",
			"aidash.workspace_observe",
			"aidash.workspace_search",
			"aidash.workspace_wait",
			"aidash.task_create",
			"aidash.task_delegate",
			"aidash.agent_discover",
			"aidash.workspace_message",
			"aidash.attachment_copy",
			"aidash.capability_search",
			"aidash.capability_describe",
			"aidash.capability_load",
			"aidash.skill_asset_read",
			"aidash.task_assign",
			"aidash.subnode_task"
		]
	);
}

#[test]
fn seed_orders_bundle_dependencies_before_the_bundle() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let group = packages::declarations(&validation, NODE)
		.unwrap()
		.into_iter()
		.next()
		.unwrap();
	let bundle = group.bundle.clone();
	let mut entries = vec![group.bundle];
	entries.extend(group.operations);
	let ordered = dependencies_first(entries, NODE);
	let bundle_index = ordered
		.iter()
		.position(|entry| entry.id == bundle.id)
		.unwrap();
	let refs = crate::authorization::catalog::approvals::dependencies(&bundle, NODE).unwrap();
	assert!(!refs.is_empty());
	for dependency in refs {
		if let Some(index) = ordered
			.iter()
			.position(|entry| entry.id == dependency.id && entry.version == dependency.version)
		{
			assert!(index < bundle_index);
		}
	}
}

#[test]
fn workspace_attachment_tools_keep_original_declarations_immutable() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let current = entries(&validation, NODE).unwrap();
	let old = legacy_workspace_entries(&validation, NODE).unwrap();
	assert_eq!(old.len(), 6);
	for legacy in old {
		assert!(matches!(legacy.version.as_str(), "1.0.0" | "1.0.1"));
		let new = current.iter().find(|entry| entry.id == legacy.id).unwrap();
		assert_eq!(
			new.version,
			match legacy.id.as_str() {
				"aidash.workspace_read" => "1.3.0",
				"aidash.workspace_observe" => "1.1.0",
				_ => "1.2.0",
			}
		);
		assert_ne!(new.description, legacy.description);
		assert_eq!(new.config, legacy.config);
		assert!(builtin_reference(&EntityRef {
			id: legacy.id.clone(),
			version: legacy.version.clone()
		}));
	}
}

/// Native core tools live outside the application builtin table.
struct Contracts;
impl Credentials for Contracts {
	fn resolve(&self, _: &str) -> Result<String> {
		panic!("seeding cannot disclose credentials")
	}
}
impl CoreToolCatalog for Contracts {
	fn specifications(&self, _: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		["file_search", "file_read", "drive_search", "drive_copy"]
			.into_iter()
			.chain(
				packages::SANDBOXED_GROUPS
					.iter()
					.flat_map(|(_, operations)| operations.iter().copied()),
			)
			.map(|name| {
				(
					name.to_owned(),
					ToolSpec {
						name: name.into(),
						description: format!("Native {name}"),
						parameters: json!({"type":"object"}),
					},
				)
			})
			.collect()
	}
}

#[test]
fn seeding_declares_exposure_builtins_beside_the_unchanged_legacy_set() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let entries = entries(&validation, NODE).unwrap();
	assert_eq!(
		entries.len(),
		REQUIRED_TOOLS.len()
			+ DEFAULT_TOOLS.len()
			+ EXPOSURE_TOOLS.len()
			+ SUBNODE_TOOLS.len()
			+ JOURNAL_TOOLS.len()
			+ NODE_TOOLS.len()
			+ NOTIFY_TOOLS.len()
			+ EVENT_TOOLS.len()
			+ COLLECTION_TOOLS.len()
			+ aidash_domain::tool::conductor::TOOLS.len()
			// The legacy-only declarations the pinned 0.1.3/0.1.4 bind.
			+ aidash_domain::tool::conductor::LEGACY_TOOLS
				.iter()
				.filter(|name| !aidash_domain::tool::conductor::TOOLS.contains(name))
				.count()
			+ aidash_domain::tool::conductor::TASK_PLAN_TOOLS.len()
			+ aidash_domain::tool::conductor::REQUEST_TOOLS.len()
			+ aidash_domain::tool::configurator::TOOLS.len()
			// The Workspace tools the Thread tools replace stay declared (#1008).
			+ aidash_domain::tool::thread_tools::WORKSPACE_TOOLS.len()
			// The Conductor's Breaker Hold resume (#1849).
			+ 1
			+ aidash_domain::tool::conductor::DECISION_TOOLS.len()
			+ 3
	);
	let specifications = validation.node_specifications();
	for entry in &entries {
		let operation = entry.id.strip_prefix("aidash.").unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert_eq!(Some(descriptor.provider.as_str()), core_provider(operation));
		assert!(is_builtin(entry));
		assert!(builtin_reference(&EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		}));
		let specification = &specifications[operation];
		if !(operation == "workspace_read" && entry.version == "1.0.0") {
			assert_eq!(entry.description["en"], specification.description);
			assert_eq!(entry.schema, specification.parameters);
		}
		if EXPOSURE_TOOLS.contains(&operation)
			|| operation == aidash_domain::registry::bindings::SKILL_ASSET_READ
		{
			assert_eq!(
				entry.description["en"],
				crate::tools::builtins()[operation].description
			);
		}
	}
	// Legacy declarations keep their position and bytes ahead of the new ones.
	assert_eq!(
		entries[..REQUIRED_TOOLS.len() + DEFAULT_TOOLS.len()]
			.iter()
			.map(|entry| entry.id.as_str())
			.collect::<Vec<_>>(),
		REQUIRED_TOOLS
			.iter()
			.chain(DEFAULT_TOOLS)
			.map(|operation| format!("aidash.{operation}"))
			.collect::<Vec<_>>()
	);
	for operation in EXPOSURE_TOOLS {
		let entry = entries
			.iter()
			.find(|entry| entry.id == format!("aidash.{operation}"))
			.unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert_eq!(descriptor.provider, "core.exposure@1");
	}
	for operation in SUBNODE_TOOLS {
		let entry = entries
			.iter()
			.find(|entry| entry.id == format!("aidash.{operation}"))
			.unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert_eq!(descriptor.provider, "core.subnodes@1");
	}
	for operation in JOURNAL_TOOLS {
		let entry = entries
			.iter()
			.find(|entry| entry.id == format!("aidash.{operation}"))
			.unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert_eq!(descriptor.provider, "core.journal@1");
		assert_eq!(
			descriptor.tier,
			aidash_domain::tool::providers::ToolTier::Builtin
		);
	}
	assert!(!builtin_reference(&EntityRef {
		id: "aidash.capability_load".into(),
		version: "2.0.0".into(),
	}));
}

#[test]
fn every_tenant_gets_the_builtin_embedding_and_context_defaults() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let builtins = entries(&validation, NODE).unwrap();
	let preinstalled = preinstalled::entries(NODE).unwrap();
	let roles = configurator::definitions(NODE).unwrap();
	let agents = agents::definitions(NODE).unwrap();
	let conductor = conductor::definitions(NODE).unwrap();
	let modular_conductor =
		conductor::definitions_for_version(NODE, conductor::MODULAR_GUIDE_VERSION).unwrap();
	let requests_conductor =
		conductor::definitions_for_version(NODE, conductor::REQUESTS_VERSION).unwrap();
	let decisions_conductor =
		conductor::definitions_for_version(NODE, conductor::DECISIONS_VERSION).unwrap();
	let breaker_hold_conductor =
		conductor::definitions_for_version(NODE, conductor::BREAKER_HOLD_VERSION).unwrap();
	let media_evidence_conductor =
		conductor::definitions_for_version(NODE, conductor::MEDIA_EVIDENCE_VERSION).unwrap();
	let settlement_conductor =
		conductor::definitions_for_version(NODE, conductor::SETTLEMENT_VERSION).unwrap();
	let migration_conductor =
		conductor::definitions_for_version(NODE, conductor::MIGRATION_VERSION).unwrap();
	let ask_verification_conductor =
		conductor::definitions_for_version(NODE, conductor::ASK_VERIFICATION_VERSION).unwrap();
	let work_queue_items_conductor =
		conductor::definitions_for_version(NODE, conductor::WORK_QUEUE_ITEMS_VERSION).unwrap();
	let discovery_conductor =
		conductor::definitions_for_version(NODE, conductor::DISCOVERY_VERSION).unwrap();
	let registry_conductor =
		conductor::definitions_for_version(NODE, conductor::REGISTRY_VERSION).unwrap();
	let playbook_conductor =
		conductor::definitions_for_version(NODE, conductor::PLAYBOOK_VERSION).unwrap();
	let threads_conductor =
		conductor::definitions_for_version(NODE, conductor::THREADS_VERSION).unwrap();
	let sizing_conductor =
		conductor::definitions_for_version(NODE, conductor::QUEUE_SIZING_VERSION).unwrap();
	let intake_conductor =
		conductor::definitions_for_version(NODE, conductor::INTAKE_VERSION).unwrap();
	let skills = skills::definitions().unwrap();
	let memory = aidash_domain::registry::bindings::memory_defaults::definitions().unwrap();

	let declared = declarations(&validation, NODE).unwrap();

	// Every release-owned group keeps its own order, and the defaults that
	// each Tenant needs come after them.
	let mut offset = 0;
	for group in [
		builtins.as_slice(),
		preinstalled.as_slice(),
		roles.as_slice(),
		agents.as_slice(),
		conductor.as_slice(),
		modular_conductor.as_slice(),
		requests_conductor.as_slice(),
		decisions_conductor.as_slice(),
		breaker_hold_conductor.as_slice(),
		media_evidence_conductor.as_slice(),
		settlement_conductor.as_slice(),
		migration_conductor.as_slice(),
		ask_verification_conductor.as_slice(),
		work_queue_items_conductor.as_slice(),
		discovery_conductor.as_slice(),
		registry_conductor.as_slice(),
		playbook_conductor.as_slice(),
		threads_conductor.as_slice(),
		sizing_conductor.as_slice(),
		intake_conductor.as_slice(),
		skills.as_slice(),
	] {
		assert_eq!(&declared[offset..offset + group.len()], group);
		offset += group.len();
	}
	assert_eq!(declared[offset], tenant_default_embedding().unwrap());
	offset += 1;
	assert_eq!(
		declared[offset],
		aidash_domain::registry::bindings::source_defaults::workspace_observation().unwrap()
	);
	offset += 1;
	assert_eq!(&declared[offset..], memory.as_slice());
	assert_eq!(declared.len(), offset + memory.len());
	assert!(
		declared.iter().all(|entry| entry.id != APPROVAL_DECIDER_ID),
		"the built-in approval judge is not a Registry declaration"
	);
}

#[test]
fn the_builtin_approval_judge_is_refused_as_a_registry_definition() {
	let entry = approval_decider().unwrap();
	assert_eq!(
		(entry.id.as_str(), entry.version.as_str()),
		("aidash.approval-decider", "1.0.0")
	);
	assert!(
		DefinitionValidation::new(Arc::new(Contracts))
			.validate_in(&entry, false)
			.is_err()
	);
	assert!(is_deployment_definition(&entry));
	assert_eq!(attributes(&entry)["immutable"], true);
	// No Tenant publishes or replaces an `aidash.` definition.
	assert!(matches!(
		reject_owner_definition(&entry),
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::ActorNotAllowed
		))
	));
	assert!(!is_builtin(&entry));

	let config: DeciderConfig = serde_json::from_value(entry.config).unwrap();
	assert_eq!(config.hook, Hook::Approval);
	assert_eq!(config.mode, Mode::Enforce);
	assert_eq!(config.max_calls_per_run, 200);
	assert!(!config.state_retention.enabled);
	assert_eq!(config.provider_credential, "openrouter");
	assert_eq!(config.models(), ["typesafe/jev-1.14", "cloudflare/clef"]);
	assert_eq!(
		config.routes[1].hosts,
		["cloudflare", "deepinfra", "primeintellect"]
	);
	assert!(
		config.routes[1]
			.state_budget
			.long_context_request_bytes
			.is_none()
	);
	assert_eq!(config.routes[1].state_budget.default_request_bytes, 16_000);
}

#[derive(Default)]
struct Writer {
	entries: BTreeMap<(String, String), Entry>,
}

#[test]
fn registry_selection_keeps_each_published_tool_pin_unique_and_builtin() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let declarations: Vec<_> = pinned_declarations(&validation, NODE).unwrap().collect();
	// A Run that another Run starts admits a declaration only by its reference (#2703).
	let unknown: Vec<_> = declarations
		.iter()
		.filter(|entry| is_builtin(entry))
		.map(|entry| EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		})
		.filter(|reference| !builtin_reference(reference))
		.collect();
	assert!(unknown.is_empty(), "{unknown:?}");
	for (id, versions) in [
		(
			"aidash.agent_discover",
			&["1.0.0", "1.1.0", "1.2.0", "1.3.0"][..],
		),
		(
			"aidash.goal_propose",
			&["1.0.0", "1.1.0", "1.2.0", "1.3.0"][..],
		),
		("aidash.playbook_read", &["1.0.0", "1.1.0"][..]),
		("aidash.human_request", &["1.0.0", "1.1.0", "1.2.0"][..]),
		(
			"aidash.topology_check",
			&[
				"1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0",
			][..],
		),
		(
			"aidash.topology_apply",
			&["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"][..],
		),
		(
			"aidash.task_plan_apply",
			&[
				"1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0",
			][..],
		),
	] {
		for version in versions {
			assert!(builtin_reference(&EntityRef {
				id: id.into(),
				version: (*version).into(),
			}));
			assert_eq!(
				declarations
					.iter()
					.filter(|entry| entry.id == id && entry.version == *version)
					.count(),
				1,
				"{id}@{version}"
			);
		}
	}
}

/// The Responses API makes a definition without `strict` strict where it can, and
/// a strict call carries every property. The model would then invent a value for an
/// argument that a call may leave out but not send as null (#2702).
#[test]
fn the_plan_route_lets_a_call_leave_out_the_optional_arguments_of_every_published_tool() {
	use crate::registry::bindings::execution::bound_specification;
	use aidash_domain::{
		provider::{ModelRequest, responses::input_body},
		registry::bindings::{BindingOrigin, QualifiedRef, ResolvedBinding},
	};
	use serde_json::Value;

	/// Optional properties at any depth that a validator refuses as null.
	fn omit_only(root: &Value, schema: &Value) -> Vec<String> {
		let mut found = Vec::new();
		if let Some(properties) = schema["properties"].as_object() {
			for (name, property) in properties {
				let required = schema["required"]
					.as_array()
					.is_some_and(|names| names.contains(&json!(name)));
				let mut property = property.clone();
				if let (Some(property), Some(definitions)) =
					(property.as_object_mut(), root.get("$defs"))
				{
					property.insert("$defs".into(), definitions.clone());
				}
				let validator = jsonschema::validator_for(&property).unwrap();
				if !required && !validator.is_valid(&Value::Null) {
					found.push(name.clone());
				}
			}
		}
		match schema {
			Value::Object(fields) => {
				found.extend(fields.values().flat_map(|field| omit_only(root, field)));
			}
			Value::Array(items) => {
				found.extend(items.iter().flat_map(|item| omit_only(root, item)));
			}
			_ => {}
		}
		found
	}

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut checked = Vec::new();
	for definition in pinned_declarations(&validation, NODE)
		.unwrap()
		.filter(|entry| entry.kind == "tool")
	{
		let name = format!("{}@{}", definition.id, definition.version);
		let operation = definition.config["operation"]
			.as_str()
			.unwrap_or(&definition.id)
			.to_owned();
		let binding = ResolvedBinding {
			identity: QualifiedRef {
				registry_deployment: NODE.into(),
				id: definition.id.clone(),
				version: definition.version.clone(),
			},
			definition,
			digest: String::new(),
			origin: BindingOrigin::Explicit,
			alias: Some(operation.clone()),
			narrow: Default::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		};
		let provider = ToolSpec {
			name: operation,
			description: String::new(),
			parameters: json!({"type":"object"}),
		};
		let offered = bound_specification(&binding, provider);
		let arguments = omit_only(&offered.parameters, &offered.parameters);
		if arguments.is_empty() {
			continue;
		}
		let request = ModelRequest {
			tools: vec![offered.clone()],
			..Default::default()
		};
		let body = input_body(&request, std::iter::empty()).unwrap();
		let tool = &body["tools"][0]["tools"][0];
		assert_eq!(tool["strict"], false, "{name}: {arguments:?}");
		assert_eq!(tool["parameters"], offered.parameters, "{name}");
		checked.push(name);
	}
	for name in [
		"aidash.capability_load@1.2.0",
		"aidash.skill_asset_read@1.1.0",
		"aidash.task_wait@1.0.0",
	] {
		assert!(checked.contains(&name.to_owned()), "{name}");
	}
}

#[test]
fn the_first_playbook_conductor_keeps_its_node_only_topology_schemas() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let declarations: BTreeMap<_, _> = pinned_declarations(&validation, NODE)
		.unwrap()
		.map(|entry| (format!("{}@{}", entry.id, entry.version), entry))
		.collect();
	for name in ["topology_check", "topology_apply", "task_plan_apply"] {
		let id = format!("aidash.{name}");
		let latest = if name == "task_plan_apply" {
			"1.2.0"
		} else {
			"1.3.0"
		};
		for (version, expected, agent) in [
			(conductor::PLAYBOOK_VERSION, "1.1.0", false),
			(conductor::DISCOVERY_VERSION, "1.2.0", true),
			(conductor::WORK_QUEUE_ITEMS_VERSION, "1.2.0", true),
			(conductor::ASK_VERIFICATION_VERSION, "1.2.0", true),
			(conductor::MIGRATION_VERSION, latest, true),
			(conductor::SETTLEMENT_VERSION, latest, true),
			(
				conductor::MEDIA_EVIDENCE_VERSION,
				if name == "task_plan_apply" {
					"1.3.0"
				} else {
					"1.4.0"
				},
				true,
			),
			(
				conductor::BREAKER_HOLD_VERSION,
				if name == "task_plan_apply" {
					"1.3.0"
				} else {
					"1.4.0"
				},
				true,
			),
			(
				conductor::DECISIONS_VERSION,
				if name == "task_plan_apply" {
					"1.3.0"
				} else {
					"1.4.0"
				},
				true,
			),
			// Conductor Requests (ADR 0240) added `resolves` to the change tools.
			(
				conductor::REQUESTS_VERSION,
				match name {
					"topology_apply" => "1.5.0",
					_ => "1.4.0",
				},
				true,
			),
			(conductor::MODULAR_GUIDE_VERSION, "1.5.0", true),
			// A Topology holds Duties (ADR 0266).
			(
				conductor::VERSION,
				match name {
					"topology_apply" => "1.5.0",
					_ => "1.6.0",
				},
				true,
			),
		] {
			let conductor = &declarations[&format!("{}@{version}", conductor::ID)];
			let binding = conductor.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.find(|binding| binding["target"]["id"] == id)
				.unwrap();
			assert_eq!(binding["target"]["version"], expected);
			let entry = &declarations[&format!("{id}@{expected}")];
			assert!(builtin_reference(&EntityRef::from(entry)));
			let description = if name == "topology_apply"
				&& matches!(
					version,
					conductor::VERSION
						| conductor::MODULAR_GUIDE_VERSION
						| conductor::REQUESTS_VERSION
						| conductor::DECISIONS_VERSION
						| conductor::BREAKER_HOLD_VERSION
						| conductor::MEDIA_EVIDENCE_VERSION
						| conductor::SETTLEMENT_VERSION
						| conductor::MIGRATION_VERSION
				) {
				assert!(entry.description["en"].contains("topology_check ($defs.Topology)"));
				// The schema lives on the topology_check this Conductor binds.
				let check = conductor.config["bindings"]
					.as_array()
					.unwrap()
					.iter()
					.find(|binding| binding["target"]["id"] == "aidash.topology_check")
					.unwrap()["target"]["version"]
					.as_str()
					.unwrap();
				&declarations[&format!("aidash.topology_check@{check}")].description["en"]
			} else {
				&entry.description["en"]
			};
			let offset = description.find("{\"$").expect("an embedded JSON Schema");
			let schema: serde_json::Value = serde_json::from_str(&description[offset..]).unwrap();
			for owner in ["PlannedTask", "LoadBalancing"] {
				if let Some(definition) = schema["$defs"].get(owner) {
					assert_eq!(
						definition["properties"].get("fold_verification").is_some(),
						matches!(
							version,
							conductor::VERSION | conductor::MODULAR_GUIDE_VERSION
						),
						"{id}@{expected} {owner}",
					);
				}
			}
			let seats = schema["$defs"]["TopologyParticipant"]["anyOf"]
				.as_array()
				.unwrap();
			let node = seats
				.iter()
				.find(|seat| seat["properties"].get("node").is_some())
				.unwrap();
			assert_eq!(
				node["properties"].get("agent").is_some(),
				agent,
				"{id}@{expected}"
			);
		}
	}
}

#[test]
fn playbook_versions_are_optional_only_in_the_new_registry_tools() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let declarations: BTreeMap<_, _> = pinned_declarations(&validation, NODE)
		.unwrap()
		.map(|entry| (format!("{}@{}", entry.id, entry.version), entry))
		.collect();
	for (version, read, goal, required) in [
		(
			conductor::PLAYBOOK_VERSION,
			"1.0.0",
			"1.2.0",
			json!(["id", "version"]),
		),
		(
			conductor::DISCOVERY_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::WORK_QUEUE_ITEMS_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::ASK_VERIFICATION_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::MIGRATION_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::SETTLEMENT_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::MEDIA_EVIDENCE_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::BREAKER_HOLD_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(
			conductor::DECISIONS_VERSION,
			"1.1.0",
			"1.3.0",
			json!(["id"]),
		),
		(conductor::REQUESTS_VERSION, "1.1.0", "1.3.0", json!(["id"])),
		(conductor::VERSION, "1.1.0", "1.3.0", json!(["id"])),
	] {
		let agent = &declarations[&format!("{}@{version}", conductor::ID)];
		for (operation, tool_version) in [("playbook_read", read), ("goal_propose", goal)] {
			let id = format!("aidash.{operation}");
			let target = agent.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.find(|binding| binding["target"]["id"] == id)
				.unwrap();
			assert_eq!(target["target"]["version"], tool_version);
			let schema = &declarations[&format!("{id}@{tool_version}")].schema;
			let reference = if operation == "playbook_read" {
				schema
			} else {
				&schema["properties"]["playbooks"]["items"]
			};
			assert_eq!(reference["required"], required);
		}
	}
}

#[test]
fn existing_agent_discovery_defaults_keep_their_published_scope() {
	let mut agent = crate::test_support::entry(
		"agent",
		"agent",
		json!({"instructions":"Research","exposure":{"version":"deferred@1"}}),
	);
	agent.normalize_agent(NODE).unwrap();
	let mut stored = agent.binding_normalization.take().unwrap();
	let discovery = stored
		.bindings
		.iter()
		.position(|item| item.binding.target.id == "aidash.agent_discover")
		.unwrap();
	assert_eq!(stored.bindings[discovery].binding.target.version, "1.3.0");
	for version in ["1.0.0", "1.1.0", "1.2.0"] {
		stored.bindings[discovery].binding.target.version = version.into();
		agent.binding_normalization = Some(stored.clone());
		assert_eq!(agent.normalized_bindings(NODE).unwrap(), stored.bindings);
	}
	stored.bindings[discovery].binding.target.version = "9.9.9".into();
	agent.binding_normalization = Some(stored);
	assert!(agent.normalized_bindings(NODE).is_err());
}

#[tokio::test]
async fn discovery_pins_survive_fresh_seed_upgrade_and_restart() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let pins = legacy_agent_discovery_entries(&validation, NODE).unwrap();
	assert_eq!(pins.len(), 2);
	for upgrade in [false, true] {
		let mut writer = Writer::default();
		if upgrade {
			writer.insert_definition(&pins[0]).await.unwrap();
		}
		for _ in 0..2 {
			seed(&mut writer, &validation, NODE, &[]).await.unwrap();
			for (version, node, skill) in [
				("1.1.0", false, false),
				("1.2.0", true, false),
				("1.3.0", true, true),
			] {
				let entry = writer
					.definition("aidash.agent_discover", version)
					.await
					.unwrap();
				let properties = entry.schema["properties"].as_object().unwrap();
				assert_eq!(properties.contains_key("node"), node);
				assert_eq!(properties.contains_key("skill"), skill);
				if !skill {
					assert!(pins.contains(&entry));
				}
			}
		}
	}
}

#[tokio::test]
async fn seeding_a_develop_registry_preserves_every_existing_declaration() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	let original = crate::test_support::migrated_develop_seed();
	for entry in &original {
		writer.insert_definition(entry).await.unwrap();
	}
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let mut fresh = Writer::default();
	seed(&mut fresh, &validation, NODE, &[]).await.unwrap();
	for id in aidash_domain::registry::bindings::builtin_skills::IDS {
		let upgraded = writer.definition(id, "1.0.0").await.unwrap();
		assert_eq!(upgraded, fresh.definition(id, "1.0.0").await.unwrap());
		assert!(is_builtin(&upgraded));
	}
	let authoring = writer
		.definition("aidash.skill-creator", "1.0.0")
		.await
		.unwrap();
	assert_eq!(
		authoring.config["upstream_revision"],
		"b9e19e6f44773509fbdd7001d77ff41a49a486c1"
	);
	let files = aidash_domain::registry::rules::skill_files(&authoring).unwrap();
	assert!(
		files
			.iter()
			.any(|file| file.path == "LICENSE.txt" && file.content.contains("Apache License"))
	);
	assert!(
		files
			.iter()
			.any(|file| file.path == "scripts/quick_validate.py"
				&& file.content.contains("def validate_skill"))
	);
	for entry in original {
		assert_eq!(
			writer.definition(&entry.id, &entry.version).await.unwrap(),
			entry
		);
		if entry.kind == "tool" && !RETIRED_TOOLS.contains(&entry.id.as_str()) {
			let reference = EntityRef {
				id: entry.id.clone(),
				version: entry.version.clone(),
			};
			assert_eq!(
				pinned_declaration(&validation, NODE, &reference).unwrap(),
				Some(entry)
			);
		}
	}
}
#[tokio::test]
async fn the_seeded_conductor_fits_its_eager_schemas_in_a_128k_model() {
	use crate::registry::bindings::{catalog::LookupCatalog, resolve_with_model};
	use aidash_domain::{TaskModel, registry::bindings::QualifiedRef};

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	// The production Binding catalog supplies these canonical definitions
	// outside the Tenant's seeded Registry.
	for entry in aidash_domain::registry::bindings::memory_defaults::definitions().unwrap() {
		writer.insert_definition(&entry).await.unwrap();
	}
	// Registration admits it on a 128k model. The headroom is a byte quota for
	// optional context and may reach zero there (ADR 0245), so a wider window
	// shows how many bytes the prompt takes with its exposure budgets spent.
	const WIDE: usize = 272_000;
	let mut headrooms = vec![];
	for context_window in [128_000, WIDE] {
		let model = crate::test_support::entry(
			&format!("fixture-model-{context_window}"),
			"model",
			json!({
				"provider": "openai_compatible",
				"model_id": "fixture",
				"endpoint": "https://fixture.invalid/v1",
				"context_window": context_window,
				"provider_max_output_tokens": 4096,
				"modalities": ["text"],
				"cost": {}
			}),
		);
		writer.insert_definition(&model).await.unwrap();
		let agent = writer
			.definition(conductor::ID, conductor::VERSION)
			.await
			.unwrap();
		let identity = QualifiedRef {
			registry_deployment: NODE.into(),
			id: agent.id.clone(),
			version: agent.version.clone(),
		};
		let task_model = TaskModel {
			model: EntityRef {
				id: model.id,
				version: model.version,
			},
			reasoning_effort: None,
		};
		let snapshot = resolve_with_model(
			&mut LookupCatalog {
				definitions: &mut writer,
				node: NODE,
			},
			&validation,
			identity,
			&agent,
			false,
			Some(&task_model),
		)
		.await
		.unwrap();
		let headroom = validation
			.bound_prompt_headroom(&snapshot, &json!(null))
			.unwrap();
		headrooms.push(headroom);
	}
	let fixed = WIDE - headrooms[1];
	// Three bytes a token overstates the tokens of English text and JSON.
	assert!(
		fixed / 3 < 128_000 / 2,
		"{fixed} bytes leave a 128k model too little room for Thread input"
	);
}

#[tokio::test]
async fn a_deferred_agent_can_load_the_release_authoring_skill_and_remove_a_default() {
	use crate::registry::bindings::{catalog::LookupCatalog, resolve};
	use aidash_domain::exposure::{self, ExposureState};
	use aidash_domain::registry::bindings::QualifiedRef;

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let agent: Entry = serde_json::from_value(json!({
		"id":"author", "version":"1.0.0", "kind":"agent",
		"name":{"en":"Author"}, "description":{"en":"Write Skills"},
		"config":{"instructions":"Use Skills when needed.", "exposure":{"version":"deferred@1"},
			"remove_default":["aidash.excel"]}
	}))
	.unwrap();
	let identity = QualifiedRef {
		registry_deployment: NODE.into(),
		id: agent.id.clone(),
		version: agent.version.clone(),
	};
	let snapshot = resolve(
		&mut LookupCatalog {
			definitions: &mut writer,
			node: NODE,
		},
		&validation,
		identity,
		&agent,
		false,
	)
	.await
	.unwrap();
	let catalog = exposure::catalog(&snapshot, &BTreeMap::new(), &[], None).unwrap();
	assert!(!catalog.iter().any(|capability| capability.name == "Excel"));
	let authoring = catalog
		.iter()
		.find(|capability| capability.name == "Skill authoring")
		.unwrap();
	assert!(!authoring.eager);
	let loaded = exposure::load(
		&catalog,
		&ExposureState::default(),
		&authoring.alias,
		None,
		1,
	)
	.unwrap();
	assert!(loaded["exposure_update"].is_object(), "{loaded}");
	assert!(
		authoring.detail["files"]
			.as_array()
			.unwrap()
			.iter()
			.any(|file| file["path"] == "SKILL.md")
	);
}

#[async_trait::async_trait]
impl DefinitionLookup for Writer {
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		self.entries
			.get(&(id.into(), version.into()))
			.cloned()
			.ok_or_else(|| crate::Error::NotFound(id.into()))
	}
}
#[async_trait::async_trait]
impl DefinitionWriter for Writer {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		let key = (entry.id.clone(), entry.version.clone());
		Ok(self.entries.insert(key, entry.clone()).is_none())
	}
	async fn replace_system_definition(&mut self, entry: &Entry) -> Result<()> {
		self.insert_definition(entry).await.map(|_| ())
	}
}

fn saved_task_outcome() -> Entry {
	serde_json::from_str(include_str!("../tests/fixtures/task-outcome-1.0.0.json")).unwrap()
}

#[tokio::test]
async fn seeding_preserves_the_pinned_task_outcome_declaration() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let saved = saved_task_outcome();
	let mut writer = Writer::default();
	writer.insert_definition(&saved).await.unwrap();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(
		writer.definition(&saved.id, &saved.version).await.unwrap(),
		saved
	);
	let reference = EntityRef {
		id: saved.id.clone(),
		version: saved.version.clone(),
	};
	assert_eq!(
		pinned_declaration(&validation, NODE, &reference).unwrap(),
		Some(saved)
	);
}

#[test]
fn bound_task_outcome_reserves_could_not_for_external_blockers() {
	use crate::registry::bindings::execution::bound_specification;
	use crate::test_support::{agent, resolve};

	let snapshot = resolve(NODE, &agent("worker"), false, vec![saved_task_outcome()]);
	let binding = snapshot
		.bindings
		.iter()
		.find(|binding| binding.alias.as_deref() == Some("task_outcome"))
		.unwrap();
	let tool = crate::tools::builtins()["task_outcome"].specification();
	let spec = bound_specification(binding, tool);
	assert!(
		spec.description
			.contains("Call with could_not and a reason only when a blocker outside your control"),
		"{}",
		spec.description
	);
	assert!(
		spec.description
			.contains("the amount of remaining work is not such a blocker")
	);
	assert!(!spec.description.contains("decline"));
}

#[tokio::test]
async fn seeding_overwrites_a_system_declaration_whose_bytes_differ() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let current = entries(&validation, NODE)
		.unwrap()
		.into_iter()
		.find(|entry| entry.id == "aidash.file_read")
		.unwrap();
	let mut stale = current.clone();
	stale
		.description
		.insert("en".into(), "Text from an older build".into());
	let mut writer = Writer::default();
	writer.insert_definition(&stale).await.unwrap();

	seed(&mut writer, &validation, NODE, &[]).await.unwrap();

	assert_eq!(
		writer
			.definition(&current.id, &current.version)
			.await
			.unwrap(),
		current
	);
}

#[tokio::test]
async fn seeding_installs_and_repairs_legacy_agent_discovery() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let reference = EntityRef {
		id: "aidash.agent_discover".into(),
		version: "1.1.0".into(),
	};
	let expected = pinned_declaration(&validation, NODE, &reference)
		.unwrap()
		.unwrap();
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(
		writer
			.definition(&reference.id, &reference.version)
			.await
			.unwrap(),
		expected
	);

	let mut old = expected.clone();
	old.description.insert("en".into(), "Another build".into());
	writer.insert_definition(&old).await.unwrap();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let saved = writer
		.definition(&reference.id, &reference.version)
		.await
		.unwrap();
	assert_eq!(saved, expected);
}

#[tokio::test]
async fn upgraded_conductor_pins_resolve_without_installing_historical_agents_on_fresh_nodes() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	for version in ["0.1.0", "0.1.1", "0.1.2"] {
		assert!(!agent_subjects().any(|pair| pair == (conductor::ID, version)));
		for mut old in conductor::definitions_for_version(NODE, version).unwrap() {
			assert!(matches!(
				writer.definition(&old.id, version).await,
				Err(crate::Error::NotFound(_))
			));
			old.config["instructions"] = json!("Earlier deployment");
			writer.insert_definition(&old).await.unwrap();
		}
	}
	let pins: Vec<_> = pinned_declarations(&validation, NODE).unwrap().collect();
	for _ in 0..2 {
		seed(&mut writer, &validation, NODE, &[]).await.unwrap();
		for version in ["0.1.0", "0.1.1", "0.1.2"] {
			for id in [conductor::ID, conductor::GUIDE] {
				let pinned = pins
					.iter()
					.find(|entry| entry.id == id && entry.version == version)
					.expect("the build can serve this exact historical pin");
				assert_eq!(&writer.definition(id, version).await.unwrap(), pinned);
				assert_ne!(pinned.config["instructions"], "Earlier deployment");
				if id == conductor::ID {
					assert_eq!(pinned.config["bindings"][0]["target"]["version"], version);
					assert_eq!(
						pinned.config["bindings"][0]["target"]["id"],
						conductor::GUIDE
					);
				}
			}
		}
	}
}

#[tokio::test]
async fn seeding_repairs_conflicting_historical_tool_pins_on_upgrade_and_restart() {
	let validation = DefinitionValidation::new(Arc::new(PackageContracts("core.")));
	let pins: Vec<_> = pinned_declarations(&validation, NODE).unwrap().collect();
	let mut writer = Writer::default();
	let mut expected = Vec::new();
	for (id, version) in [
		("aidash.file_read", "1.2.0"),
		("aidash.topology_check", "1.0.0"),
		("aidash.duty_create", "1.0.0"),
		("aidash.duty_update", "1.0.0"),
		("aidash.file_search", "1.0.0"),
		("aidash.skill_asset_read", "1.0.0"),
		("aidash.shell", "1.0.0"),
		("aidash.code_interpreter", "1.0.0"),
		("aidash.process_list", "1.0.0"),
	] {
		let pin = pins
			.iter()
			.find(|entry| entry.id == id && entry.version == version)
			.unwrap_or_else(|| panic!("missing {id}@{version}"));
		let mut stale = pin.clone();
		stale
			.description
			.insert("en".into(), "Earlier deployment".into());
		match id {
			"aidash.file_read" => {
				stale.schema["properties"]["pin_snapshot"] = json!({"type":"string"})
			}
			"aidash.topology_check" => {
				stale.schema["properties"]["migration"] = json!({"type":"object"})
			}
			"aidash.duty_create" | "aidash.duty_update" => {
				stale.schema["properties"]["saved_topology"] = json!({"type":"string"})
			}
			_ => {}
		}
		writer.insert_definition(&stale).await.unwrap();
		expected.push(pin);
	}
	for _ in 0..2 {
		seed(&mut writer, &validation, NODE, &[]).await.unwrap();
		for &pin in &expected {
			assert_eq!(
				&writer.definition(&pin.id, &pin.version).await.unwrap(),
				pin,
				"{}@{}",
				pin.id,
				pin.version
			);
		}
	}
}

#[tokio::test]
async fn a_writer_that_serves_tenant_registration_refuses_to_replace_bytes() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let entry = entries(&validation, NODE).unwrap().remove(0);
	let mut scope = ImmutableWriter(Writer::default());

	assert!(matches!(
		scope.replace_system_definition(&entry).await,
		Err(crate::Error::Conflict(_))
	));
}

/// Keeps the port's default `replace_system_definition`, as Tenant registration does.
struct ImmutableWriter(Writer);
#[async_trait::async_trait]
impl DefinitionLookup for ImmutableWriter {
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		self.0.definition(id, version).await
	}
}
#[async_trait::async_trait]
impl DefinitionWriter for ImmutableWriter {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		self.0.insert_definition(entry).await
	}
}

#[rstest::rstest]
#[case::topology_release(false)]
#[case::playbook_checkpoint(true)]
#[tokio::test]
async fn seeding_restores_the_pinned_playbook_related_tool_declarations(#[case] checkpoint: bool) {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	let original = entries(&validation, NODE).unwrap();
	let mut search = original
		.iter()
		.find(|entry| entry.id == "aidash.topology_search")
		.unwrap()
		.clone();
	if !checkpoint {
		search.description.insert(
			"en".into(),
			"Find approved saved Topologies by the requests their reasons describe.".into(),
		);
	}
	writer.insert_definition(&search).await.unwrap();
	let mut duty_tools = Vec::new();
	for operation in ["aidash.duty_create", "aidash.duty_update"] {
		let mut saved = original
			.iter()
			.find(|entry| entry.id == operation)
			.unwrap()
			.clone();
		saved.version = "1.2.0".into();
		if !checkpoint {
			let properties = saved.schema["properties"].as_object_mut().unwrap();
			let property = properties.remove("playbook").unwrap();
			properties.insert("saved_topology".into(), property);
		}
		writer.insert_definition(&saved).await.unwrap();
		duty_tools.push(saved);
	}
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();

	assert_eq!(
		writer
			.definition(&search.id, &search.version)
			.await
			.unwrap(),
		*original.iter().find(|e| e.id == search.id).unwrap()
	);
	for entry in duty_tools {
		let pinned = writer.definition(&entry.id, "1.2.0").await.unwrap();
		assert!(pinned.schema["properties"]["saved_topology"].is_object());
		assert!(pinned.schema["properties"].get("playbook").is_none());
		let latest = writer.definition(&entry.id, "1.3.0").await.unwrap();
		assert!(latest.schema["properties"]["playbook"].is_object());
		assert!(latest.schema["properties"].get("saved_topology").is_none());
	}
}

#[tokio::test]
async fn seeding_an_existing_registry_preserves_old_workspace_declarations() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let original = legacy_workspace_entries(&validation, NODE).unwrap();
	let mut writer = Writer::default();
	for entry in &original {
		writer.insert_definition(entry).await.unwrap();
	}
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let current = entries(&validation, NODE).unwrap();
	for entry in original {
		assert_eq!(
			writer.definition(&entry.id, &entry.version).await.unwrap(),
			entry
		);
		let declared = current.iter().find(|item| item.id == entry.id).unwrap();
		assert_eq!(
			writer
				.definition(&entry.id, &declared.version)
				.await
				.unwrap(),
			*declared
		);
	}
}

#[tokio::test]
async fn seeding_adds_the_default_embedding_to_every_registry_and_repeats_safely() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let seeded = writer.entries.len();
	let embedding = tenant_default_embedding().unwrap();
	assert_eq!(
		writer
			.definition(&embedding.id, &embedding.version)
			.await
			.unwrap(),
		embedding
	);
	assert!(matches!(
		writer
			.definition(APPROVAL_DECIDER_ID, APPROVAL_DECIDER_VERSION)
			.await,
		Err(crate::Error::NotFound(_))
	));
	let source =
		aidash_domain::registry::bindings::source_defaults::workspace_observation().unwrap();
	assert_eq!(
		writer
			.definition(&source.id, &source.version)
			.await
			.unwrap(),
		source
	);
	assert!(seeded > entries(&validation, NODE).unwrap().len());
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(writer.entries.len(), seeded);
	// Another document under the same identity is replaced by the build's.
	let mut changed = embedding.clone();
	changed.description.insert("en".into(), "Other".into());
	writer
		.entries
		.insert((changed.id.clone(), changed.version.clone()), changed);
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(
		writer
			.definition(&embedding.id, &embedding.version)
			.await
			.unwrap(),
		embedding
	);
}

#[tokio::test]
async fn preinstalled_office_skills_stay_out_of_the_system_catalog() {
	use aidash_domain::registry::rules::skill_files;

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	crate::registry::office::preinstall(&mut writer)
		.await
		.unwrap();

	for id in [
		"anthropic-office.pptx",
		"anthropic-office.docx",
		"anthropic-office.xlsx",
	] {
		let entry = writer.definition(id, "1.0.0").await.unwrap();
		assert_eq!(entry.kind, "skill");
		assert_eq!(entry.config["license"], "Apache-2.0");
		let files = skill_files(&entry).unwrap();
		assert!(files.iter().any(|file| {
			file.path == "LICENSE.txt"
				&& file.content.contains("Apache License")
				&& file.content.contains("Version 2.0")
		}));
		let reference = EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		};
		assert!(!is_builtin(&entry));
		assert!(!builtin_reference(&reference));
		reject_owner_definition(&entry).unwrap();
		writer.entries.remove(&(id.into(), "1.0.0".into()));
	}
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert!(
		!writer
			.entries
			.keys()
			.any(|(id, _)| id.starts_with("anthropic-office."))
	);
}

#[tokio::test]
async fn seeding_keeps_the_original_workspace_read_and_adds_a_new_version() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	let entries = legacy_workspace_entries(&validation, NODE).unwrap();
	let old = entries
		.iter()
		.find(|entry| entry.id == "aidash.workspace_read" && entry.version == "1.0.0")
		.unwrap();
	assert_eq!(
		old.schema["properties"]["kind"]["enum"],
		json!(["workspace", "task", "artifact", "message", "event"])
	);
	assert!(!old.description["en"].contains("matched File"));
	writer
		.entries
		.insert((old.id.clone(), old.version.clone()), old.clone());
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(
		writer.definition(&old.id, &old.version).await.unwrap(),
		*old
	);
	let previous = writer.definition(&old.id, "1.1.0").await.unwrap();
	assert!(
		previous.schema["properties"]["kind"]["enum"]
			.as_array()
			.unwrap()
			.contains(&json!("file"))
	);
	let current = writer.definition(&old.id, "1.3.0").await.unwrap();
	let kinds = current.schema["properties"]["kind"]["enum"]
		.as_array()
		.unwrap();
	assert!(kinds.contains(&json!("attachment")));
	assert!(!kinds.contains(&json!("file")));
	assert!(current.schema["properties"].get("area_id").is_none());
}

struct PackageContracts(&'static str);
impl CoreToolCatalog for PackageContracts {
	fn specifications(&self, capabilities: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		Contracts.specifications(capabilities)
	}
	fn provider_available(&self, descriptor: &ToolDescriptor) -> Result<()> {
		if descriptor.provider.starts_with(self.0) {
			Ok(())
		} else {
			Err(crate::Error::ForbiddenBecause(
				ForbiddenReason::PolicyDenied,
			))
		}
	}
}

#[tokio::test]
async fn offered_packages_pin_current_and_legacy_versions_without_granting_approval() {
	let runner = DefinitionValidation::new(Arc::new(PackageContracts("core.")));
	let mut writer = Writer::default();
	seed(&mut writer, &runner, NODE, &[]).await.unwrap();
	let pinned = pinned_declarations(&runner, NODE)
		.unwrap()
		.collect::<Vec<_>>();
	for (id, version) in [
		("aidash.shell", "1.1.0"),
		("aidash.shell", "1.0.0"),
		("aidash.shell_poll", "1.0.0"),
		("aidash.bundle.shell", "1.1.0"),
		("aidash.bundle.shell", "1.0.0"),
	] {
		let seeded = writer.definition(id, version).await.unwrap();
		let mut matches = pinned
			.iter()
			.filter(|entry| entry.id == id && entry.version == version);
		assert_eq!(matches.next(), Some(&seeded), "{id}@{version}");
		assert!(matches.next().is_none());
		assert!(!can_admit_without_catalog_approval(&seeded));
	}
	assert!(
		!pinned
			.iter()
			.any(|entry| entry.id == "aidash.bundle.live_preview")
	);
	let preview = runner.with_preview_available(true);
	assert!(
		pinned_declarations(&preview, NODE)
			.unwrap()
			.any(|entry| entry.id == "aidash.bundle.live_preview")
	);
	let without_runner = DefinitionValidation::new(Arc::new(Contracts));
	assert!(
		!pinned_declarations(&without_runner, NODE)
			.unwrap()
			.any(|entry| matches!(entry.id.as_str(), "aidash.shell" | "aidash.bundle.shell"))
	);
}

#[tokio::test]
async fn page_reading_2_0_0_leaves_the_earlier_bundle_bytes_alone() {
	let validation = DefinitionValidation::new(Arc::new(PackageContracts("research.")));
	let groups = packages::declarations(&validation, NODE).unwrap();
	let mut writer = Writer::default();
	let group = groups
		.iter()
		.find(|group| group.name == "research_page")
		.unwrap();
	let mut old = group.bundle.clone();
	old.version = "1.1.0".into();
	writer
		.entries
		.insert((old.id.clone(), old.version.clone()), old.clone());
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	assert_eq!(writer.entries[&(old.id.clone(), "1.1.0".into())], old);
	let current = &writer.entries[&(old.id.clone(), packages::PAGE_READING_VERSION.into())];
	assert_eq!(current.config["members"].as_array().unwrap().len(), 1);
}

#[test]
fn required_workspace_source_is_builtin_only_at_its_exact_canonical_definition() {
	let mut source =
		aidash_domain::registry::bindings::source_defaults::workspace_observation().unwrap();
	assert!(is_builtin(&source));
	assert!(builtin_reference(&EntityRef {
		id: source.id.clone(),
		version: source.version.clone()
	}));
	let mut custom_policy = source.clone();
	custom_policy.config["context_source"] = json!({"pin":"on_demand"});
	assert!(
		!is_builtin(&custom_policy),
		"the reserved identifier cannot make a custom source policy builtin"
	);
	source.config["source"]["adapter"] = json!("workspace_retrieval");
	assert!(
		!is_builtin(&source),
		"a source may not claim mandatory builtin authority with changed provider bytes"
	);
	assert!(!builtin_reference(&EntityRef {
		id: source.id,
		version: "2.0.0".into()
	}));
}

#[test]
fn builtin_memory_definitions_pin_agent_roles_and_no_embedding() {
	use aidash_domain::{
		memory::{ProviderConfig, RoleModel},
		registry::bindings::memory_defaults,
	};
	let definitions = memory_defaults::definitions().unwrap();
	assert_eq!(definitions.len(), 3);
	assert_eq!(
		serde_json::from_value::<aidash_domain::memory::RerankerConfig>(
			definitions[0].config.clone()
		)
		.unwrap(),
		aidash_domain::memory::RerankerConfig::Rrf
	);
	assert_eq!(
		serde_json::from_value::<aidash_domain::memory::TokenizerConfig>(
			definitions[1].config.clone()
		)
		.unwrap(),
		aidash_domain::memory::TokenizerConfig::Utf8UpperBound
	);
	for entry in &definitions {
		assert!(is_builtin(entry));
		assert!(builtin_reference(&EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone()
		}));
		let mut modified = entry.clone();
		modified.config["unexpected"] = json!(true);
		assert!(!is_builtin(&modified));
	}
	let provider: ProviderConfig =
		serde_json::from_value(definitions.last().unwrap().config.clone()).unwrap();
	assert_eq!(provider.policy.extraction, RoleModel::AgentModel);
	assert_eq!(provider.policy.derivation, RoleModel::AgentModel);
	assert_eq!(provider.policy.reflection, RoleModel::AgentModel);
	assert!(provider.policy.embedding.is_none());
	assert_eq!(provider.policy.bounds.max_units, 64);
	assert!(provider.policy.learn_from_runs);
	assert!(provider.policy.maintain_observations);
}

#[test]
fn configurator_instructions_changes_require_both_the_administrator_and_its_agent() {
	use aidash_domain::{
		identity::{tenancy, tenant_administration as admin},
		policy::{Evaluation, Resource},
	};
	let mut bundle = tenancy::initial_policy("tenant", true).unwrap();
	let node = aidash_domain::nodes::NodeAddress::derived("aidash://local", "home");
	let groups = [tenancy::MEMBERS.to_owned()].into();
	admin::add_user_subject(&mut bundle, "member", &groups).unwrap();
	let mut node_settings = bundle.policies[0].clone();
	node_settings.id = "member-node-settings".into();
	node_settings.subjects.groups = groups.clone();
	node_settings.actions = [admin::NODE_UPDATE.to_owned()].into();
	bundle.policies.push(node_settings);
	assert!(admin::configurator_administrator(
		&bundle,
		tenancy::OWNER,
		"aidash://local"
	));
	assert!(!admin::configurator_administrator(
		&bundle,
		"member",
		"aidash://local"
	));
	let ordinary = aidash_domain::qualified_agent(&node, "ordinary", "1.0.0");
	admin::add_agent_subject(&mut bundle, &ordinary, &node.node, &groups).unwrap();
	assert!(super::configurator::install_subject(&mut bundle, &node));
	let configurator = aidash_domain::qualified_agent(
		&node,
		super::configurator::ID,
		super::configurator::VERSION,
	);
	for (person, executor, allowed) in [
		(tenancy::OWNER, &configurator, true),
		("member", &configurator, false),
		(tenancy::OWNER, &ordinary, false),
	] {
		bundle.evaluation_chain = Some((person.to_owned(), executor.clone()));
		let decision = bundle.evaluate(&Evaluation {
			subject: person.into(),
			action: admin::TENANT_INSTRUCTIONS_UPDATE.into(),
			resource: Resource {
				tenant: "tenant".into(),
				id: admin::COLLECTION.into(),
				kind: admin::resource_kind(admin::TENANT_INSTRUCTIONS_UPDATE).into(),
				attributes: serde_json::json!({}),
			},
			environment: serde_json::json!({}),
		});
		assert_eq!(decision.allowed, allowed, "{person} / {executor}");
	}
}

#[test]
fn configurator_guide_can_be_loaded_as_a_run_skill() {
	let [guide, agent] = super::configurator::definitions(NODE).unwrap();
	let attachment = aidash_domain::capabilities::skills::imported(
		guide.id.clone(),
		guide.config["instructions"].as_str().unwrap().into(),
		vec![],
	)
	.unwrap();
	assert_eq!(
		aidash_domain::capabilities::skills::validate(&attachment)
			.unwrap()
			.name,
		"tenant-configuration-guide"
	);
	assert_eq!(agent.config["bindings"][0]["target"]["id"], guide.id);
	let request = agent.config["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|binding| binding["alias"] == "setting_request")
		.unwrap();
	assert_eq!(request["target"]["id"], "aidash.setting_request");
	assert_eq!(request["target"]["version"], "1.0.0");
	assert_eq!(
		aidash_domain::tool::providers::core_provider("setting_request"),
		Some("core.human@1")
	);
	assert!(agent.config.get("model").is_none());
	assert!(is_builtin(&agent));
	assert!(is_builtin(&guide));
}

#[test]
fn configurator_sandbox_metadata_is_limited_to_pinned_local_operations() {
	use super::configurator::{ID, VERSION, sandbox_operation};
	use aidash_domain::registry::bindings::QualifiedRef;
	let [_, declaration] = super::configurator::definitions(NODE).unwrap();
	let agent = QualifiedRef {
		registry_deployment: NODE.into(),
		id: ID.into(),
		version: VERSION.into(),
	};
	for name in [
		"shell",
		"code_interpreter",
		"outbound_get",
		"apply_patch",
		"process_list",
		"process_log",
		"process_stop",
	] {
		let mut target = QualifiedRef::builtin(NODE, name);
		target.version = aidash_domain::tool::configurator::sandbox_version(name).into();
		assert_eq!(sandbox_operation(&agent, &target), Some(name));
		let bindings = declaration.config["bindings"].as_array().unwrap();
		assert!(
			bindings
				.iter()
				.any(|b| b["target"] == serde_json::json!(target))
		);
	}
	for name in ["shell_poll", "shell_cancel", "python_poll", "python_cancel"] {
		assert_eq!(
			sandbox_operation(&agent, &QualifiedRef::builtin(NODE, name)),
			Some(name)
		);
	}
	let shell = QualifiedRef::builtin(NODE, "shell");
	let ordinary = QualifiedRef {
		id: "ordinary".into(),
		..agent.clone()
	};
	assert!(sandbox_operation(&ordinary, &shell).is_none());
	for target in [
		QualifiedRef::builtin("aidash://elsewhere", "shell"),
		QualifiedRef::builtin(NODE, "setting_request"),
		QualifiedRef {
			version: "2.0.0".into(),
			..shell
		},
	] {
		assert!(sandbox_operation(&agent, &target).is_none());
	}
}

#[test]
fn only_the_incremental_conductor_binds_task_plan_calls() {
	use aidash_domain::registry::bindings::QualifiedRef;

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let current = entries(&validation, NODE).unwrap();
	let [_, current_conductor] = conductor::definitions(NODE).unwrap();
	let [_, topology_conductor] =
		conductor::definitions_for_version(NODE, aidash_domain::tool::conductor::TOPOLOGY_VERSION)
			.unwrap();
	for operation in aidash_domain::tool::conductor::TASK_PLAN_TOOLS {
		let id = format!("aidash.{operation}");
		let entry = current.iter().find(|entry| entry.id == id).unwrap();
		assert_eq!(entry.config["provider"], "core.conductor@1");
		assert_eq!(entry.config["operation"], *operation);
		assert!(
			topology_conductor.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.all(|binding| binding["target"]["id"] != id)
		);
		assert_eq!(
			current_conductor.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.find(|binding| binding["alias"] == *operation)
				.unwrap()["target"],
			serde_json::json!(QualifiedRef::builtin(NODE, operation))
		);
	}
}

#[test]
fn only_the_delivery_conductor_binds_queue_wave_read() {
	use aidash_domain::registry::bindings::QualifiedRef;

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let current = entries(&validation, NODE).unwrap();
	let entry = current
		.iter()
		.find(|entry| entry.id == "aidash.queue_wave_read")
		.unwrap();
	assert_eq!(entry.config["provider"], "core.conductor@1");
	assert_eq!(entry.config["operation"], "queue_wave_read");

	let [_, current_conductor] = conductor::definitions(NODE).unwrap();
	assert_eq!(
		current_conductor.config["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|binding| binding["alias"] == "queue_wave_read")
			.unwrap()["target"],
		serde_json::json!(QualifiedRef::builtin(NODE, "queue_wave_read"))
	);

	let [_, ask_conductor] =
		conductor::definitions_for_version(NODE, conductor::ASK_VERIFICATION_VERSION).unwrap();
	assert_eq!(
		ask_conductor.config["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|binding| binding["alias"] == "queue_wave_read")
			.unwrap()["target"],
		serde_json::json!(QualifiedRef::builtin(NODE, "queue_wave_read"))
	);

	let [_, prior_conductor] =
		conductor::definitions_for_version(NODE, conductor::WORK_QUEUE_ITEMS_VERSION).unwrap();
	assert!(
		prior_conductor.config["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.all(|binding| binding["target"]["id"] != "aidash.queue_wave_read")
	);
}

#[test]
fn migration_keeps_the_prior_conductors_input_room_for_graph_edits() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let pinned: BTreeMap<_, _> = pinned_declarations(&validation, NODE)
		.unwrap()
		.map(|entry| (format!("{}@{}", entry.id, entry.version), entry))
		.collect();
	let bytes = |version: &str, tools: &str| {
		let guide = &pinned[&format!("{}@{version}", conductor::GUIDE)];
		let instructions = guide.config["instructions"].as_str().unwrap();
		instructions.len()
			+ ["topology_check", "topology_apply"]
				.into_iter()
				.map(|name| {
					let entry = &pinned[&format!("aidash.{name}@{tools}")];
					let spec = crate::tools::plugin_specification(entry, name);
					aidash_domain::exposure::tool_bytes(&spec).unwrap()
				})
				.sum::<usize>()
	};
	let prior = bytes(conductor::ASK_VERIFICATION_VERSION, "1.2.0");
	let current = bytes(conductor::MIGRATION_VERSION, "1.3.0");
	assert!(
		current <= prior,
		"Guide and tools grew from {prior} to {current} bytes"
	);
}

#[tokio::test]
async fn topology_migration_tools_bump_to_1_3_0_and_preserve_prior_pinned_declarations() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();

	for id in ["aidash.topology_check", "aidash.topology_apply"] {
		let current = writer.definition(id, "1.3.0").await.unwrap();
		assert!(current.schema["properties"]["migration"].is_object());
		assert!(
			!current.schema["required"]
				.as_array()
				.unwrap()
				.contains(&json!("migration"))
		);

		for old_version in ["1.0.0", "1.1.0", "1.2.0"] {
			let old = writer.definition(id, old_version).await.unwrap();
			assert!(old.schema["properties"].get("migration").is_none());
			if old_version == "1.0.0" {
				assert!(old.schema["properties"].get("departure_reasons").is_none());
			}
			let pinned = pinned_declaration(
				&validation,
				NODE,
				&EntityRef {
					id: id.into(),
					version: old_version.into(),
				},
			)
			.unwrap()
			.unwrap();
			assert_eq!(old, pinned);
		}
	}

	let plan_apply = writer
		.definition("aidash.task_plan_apply", "1.2.0")
		.await
		.unwrap();
	assert!(plan_apply.schema["properties"].get("migration").is_none());
	let typed = writer
		.definition("aidash.task_plan_apply", "1.3.0")
		.await
		.unwrap();
	assert!(typed.description["en"].contains("MediaSourceRef"));
	assert!(!plan_apply.description["en"].contains("MediaSourceRef"));

	let prior_conductor = writer
		.definition(conductor::ID, conductor::ASK_VERIFICATION_VERSION)
		.await
		.unwrap();
	let current_conductor = writer
		.definition(conductor::ID, conductor::SETTLEMENT_VERSION)
		.await
		.unwrap();
	for id in ["aidash.topology_check", "aidash.topology_apply"] {
		assert_eq!(
			prior_conductor.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.find(|b| b["target"]["id"] == id)
				.unwrap()["target"]["version"],
			"1.2.0"
		);
		assert_eq!(
			current_conductor.config["bindings"]
				.as_array()
				.unwrap()
				.iter()
				.find(|b| b["target"]["id"] == id)
				.unwrap()["target"]["version"],
			"1.3.0"
		);
	}
}

#[tokio::test]
async fn each_builtin_agent_is_seeded_and_canonical() {
	use aidash_domain::registry::bindings::AgentBindings;

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	for id in agents::IDS {
		let entry = writer.definition(id, agents::VERSION).await.unwrap();
		assert!(is_builtin(&entry), "{id}");
		assert!(builtin_reference(&EntityRef {
			id: id.into(),
			version: agents::VERSION.into(),
		}));
		let config: AgentBindings = serde_json::from_value(entry.config.clone()).unwrap();
		assert!(config.model.is_none(), "{id}");
		assert!(config.exposure_policy().is_ok(), "{id}");
		let mut changed = entry;
		changed.config["instructions"] = json!("Different instructions");
		assert!(!is_builtin(&changed), "{id}");
	}
	let reviewer = writer
		.definition("aidash.code-reviewer", agents::VERSION)
		.await
		.unwrap();
	let aliases = reviewer.normalized_bindings(NODE).unwrap();
	for binding in aliases {
		assert!(
			!matches!(
				binding.binding.target.id.as_str(),
				"aidash.shell"
					| "aidash.apply_patch"
					| "aidash.code_interpreter"
					| "aidash.attachment_copy"
					| "aidash.task_delegate"
			),
			"{:?}",
			binding.binding.target
		);
	}
}

#[tokio::test]
async fn script_runner_is_seeded_model_less_and_binds_only_sandbox_interpreters() {
	use aidash_domain::registry::bindings::{AgentBindings, builtin_skills};

	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &[]).await.unwrap();
	let entry = writer
		.definition(agents::SCRIPT_RUNNER_ID, agents::SCRIPT_RUNNER_VERSION)
		.await
		.unwrap();
	assert!(is_builtin(&entry));
	assert!(builtin_reference(&EntityRef {
		id: agents::SCRIPT_RUNNER_ID.into(),
		version: agents::SCRIPT_RUNNER_VERSION.into(),
	}));
	let config: AgentBindings = serde_json::from_value(entry.config.clone()).unwrap();
	assert!(config.model.is_none());
	assert!(config.exposure_policy().unwrap().is_deferred());
	let aliases: Vec<_> = config
		.bindings
		.iter()
		.filter_map(|binding| binding.alias.as_deref())
		.collect();
	assert_eq!(aliases, ["shell", "code_interpreter"]);
	for skill_id in builtin_skills::IDS {
		assert!(config.remove_default.iter().any(|name| name == skill_id));
	}
	assert!(
		agent_subjects().any(|(id, version)| id == agents::SCRIPT_RUNNER_ID
			&& version == agents::SCRIPT_RUNNER_VERSION)
	);
	let mut changed = entry;
	changed.config["instructions"] = json!("Different instructions");
	assert!(!is_builtin(&changed));
}

/// The bundled tools of a built-in app `aidash.board` at `version`.
fn app_tools(version: &str) -> Vec<Entry> {
	let manifest: aidash_domain::apps::AppManifest = serde_json::from_value(json!({
		"schema_version": 1, "id": "aidash.board", "version": version, "name": "Board",
		"source": "builtin", "entry": "server.ts", "settings_schema": {"type": "object"},
		"bundled_tools": [{
			"name": "count-rows", "runtime": "python", "entry": "tools/count.py",
			"declared_effects": ["records:write"],
			"examples": [{"name": "refuses", "input": {}, "expected_error": "node"}],
		}],
	}))
	.unwrap();
	crate::apps::bundled_tool_entries(&manifest, NODE, |path| {
		(path == "tools/count.py").then(|| "raise SystemExit('node')".into())
	})
	.unwrap()
}

#[tokio::test]
async fn built_in_app_tools_are_seeded_and_need_no_approval() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut writer = Writer::default();
	seed(&mut writer, &validation, NODE, &app_tools("1.0.0"))
		.await
		.unwrap();
	seed(&mut writer, &validation, NODE, &app_tools("1.1.0"))
		.await
		.unwrap();
	// A Duty pins the earlier release's version, so it stays.
	for version in ["1.0.0", "1.1.0"] {
		let stored = writer
			.definition("aidash.board.count-rows", version)
			.await
			.unwrap();
		validation.validate_in(&stored, false).unwrap();
		assert!(approval_exempt(&stored));
		assert!(can_admit_without_catalog_approval(&stored));
		assert!(may_have_implicit_approval(&EntityRef::from(&stored)));
		assert!(reject_owner_definition(&stored).is_err());
	}
}

#[tokio::test]
async fn only_a_built_in_apps_own_tool_is_exempt() {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let tool = app_tools("1.0.0").remove(0);
	let mut other_app = tool.clone();
	other_app.config["transport"]["bundled_app"]["id"] = json!("aidash.other");
	let mut other_version = tool.clone();
	other_version.config["transport"]["bundled_app"]["version"] = json!("2.0.0");
	let mut unbundled = tool.clone();
	unbundled.config["transport"]
		.as_object_mut()
		.unwrap()
		.remove("bundled_app");
	let mut marketplace = tool;
	marketplace.id = "acme.board.count-rows".into();
	marketplace.config["transport"]["bundled_app"]["id"] = json!("acme.board");
	for entry in [other_app, other_version, unbundled, marketplace.clone()] {
		assert!(!is_builtin_app_tool(&entry), "{}", entry.config);
		let refused = seed(&mut Writer::default(), &validation, NODE, &[entry]).await;
		assert!(refused.is_err());
	}
	assert!(reject_owner_definition(&marketplace).is_err());
}
