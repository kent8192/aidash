use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::marketplace::{Installation, Revision};
use aidash_domain::registry::Projection;
use async_trait::async_trait;
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

fn r(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn entry(id: &str, kind: &str, config: Value) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"config":config})).unwrap()
}
fn agent(id: &str) -> Entry {
	entry(
		id,
		"agent",
		json!({"model":r("model"),"exposure":{"version":"deferred@1"},"instructions":"Fixture","bindings":[crate::test_support::binding("tool","aidash://local","tool")],"remove_default":aidash_domain::registry::bindings::DEFAULT_TOOLS}),
	)
}
#[derive(Default)]
struct Fixture {
	entries: BTreeMap<String, Entry>,
	pre_0138: Option<Entry>,
	calls: Vec<String>,
	denied: Option<String>,
	revision: Option<Revision>,
}
impl Fixture {
	fn record(&mut self, name: String) -> Result<()> {
		self.calls.push(name.clone());
		if self.denied.as_ref() == Some(&name) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
}
#[async_trait]
impl DefinitionScope for Fixture {
	fn tenant(&self) -> &str {
		"tenant"
	}
	async fn raw(&mut self, reference: &EntityRef) -> Result<Entry> {
		self.record(format!("raw:{}", reference.id))?;
		self.entries
			.get(&reference.id)
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn native_before_0138(&mut self, reference: &EntityRef) -> Result<Option<Entry>> {
		self.record(format!("pre0138:{}", reference.id))?;
		Ok(self.pre_0138.clone())
	}
	async fn installation(&mut self, id: &str) -> Result<Option<Installation>> {
		self.record(format!("installation:{id}"))?;
		Ok(self.revision.as_ref().map(|_| Installation {
			id: id.into(),
			tenant: "tenant".into(),
			package_key: "source".into(),
			latest_revision: 1,
			active_revision: None,
			activation_revision: 0,
		}))
	}
	async fn revision(&mut self, id: &str, _: i64) -> Result<Revision> {
		self.record(format!("revision:{id}"))?;
		self.revision
			.clone()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn require_installation_read(
		&mut self,
		installation: &Installation,
		_: i64,
	) -> Result<()> {
		self.record(format!("installation.read:{}", installation.id))
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		self.record(format!("{action}:{}", reference.id))?;
		self.entries
			.get(&reference.id)
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn require_export(&mut self, entry: &Entry) -> Result<()> {
		self.record(format!("registry.export:{}", entry.id))
	}
	async fn matching_publication(
		&mut self,
		reference: &EntityRef,
		_: &str,
	) -> Result<Option<Version>> {
		self.record(format!("publication:{}", reference.id))?;
		Ok(None)
	}
	async fn require_reference_read(&mut self, id: Uuid) -> Result<()> {
		self.record(format!("reference.read:{id}"))
	}
}
fn graph() -> Fixture {
	Fixture {
		entries: BTreeMap::from([
			("agent".into(), agent("agent")),
			(
				"tool".into(),
				entry(
					"tool",
					"tool",
					json!({"registry_deployment":"aidash://local","provider":"integration.agent@1","operation":"invoke","default_alias":"delegate","tier":"integration","transport":{"transport":"agent","node_id":"aidash://local","agent":r("agent")}}),
				),
			),
			("model".into(), entry("model", "model", json!({}))),
			(
				"aidash.workspace_read".into(),
				crate::test_support::builtin_entries("aidash://local")
					.into_iter()
					.find(|e| e.id == "aidash.workspace_read")
					.unwrap(),
			),
			(
				"aidash.human_request".into(),
				crate::test_support::builtin_entries("aidash://local")
					.into_iter()
					.find(|e| e.id == "aidash.human_request")
					.unwrap(),
			),
		]),
		..Default::default()
	}
}
#[rstest]
#[tokio::test]
async fn cycle_traversal_rechecks_authority_but_returns_each_definition_once() {
	let mut scope = graph();
	let entries = local_graph(
		&mut scope,
		vec![(r("agent"), "agent".into())],
		"aidash://local",
	)
	.await
	.unwrap();
	assert_eq!(
		entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
		vec!["agent", "tool", "model"]
	);
	assert_eq!(
		scope.calls,
		vec![
			"raw:agent",
			"registry.read:agent",
			"raw:tool",
			"registry.read:tool",
			"raw:agent",
			"registry.read:agent",
			"raw:model",
			"registry.read:model"
		]
	);
}
#[rstest]
#[tokio::test]
async fn hidden_transitive_dependency_prevents_a_partial_graph() {
	let mut scope = graph();
	scope.denied = Some("registry.read:tool".into());
	assert!(matches!(
		local_graph(
			&mut scope,
			vec![(r("agent"), "agent".into())],
			"aidash://local"
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(
		scope.calls,
		vec![
			"raw:agent",
			"registry.read:agent",
			"raw:tool",
			"registry.read:tool"
		]
	);
}
#[rstest]
#[tokio::test]
async fn deployment_definitions_travel_by_name_without_export() {
	let mut scope = graph();
	let root = entry(
		"root",
		"agent",
		json!({"model":r("model"),"exposure":{"version":"deferred@1"},"instructions":"Fixture","bindings":[crate::test_support::binding("tool","aidash://local","aidash.workspace_read")],"remove_default":aidash_domain::registry::bindings::DEFAULT_TOOLS}),
	);
	let dependencies = publication_graph(&mut scope, &root, &[], "aidash://local")
		.await
		.unwrap();
	assert_eq!(
		dependencies
			.iter()
			.map(|d| d.reference.id.as_str())
			.collect::<Vec<_>>(),
		vec!["model"]
	);
	assert!(
		!scope
			.calls
			.contains(&"registry.export:aidash.workspace_read".into())
	);
}
#[rstest]
#[tokio::test]
async fn publication_checks_export_before_disclosing_dependency_content() {
	let mut scope = graph();
	scope.denied = Some("registry.export:tool".into());
	let root = entry("root", "model", json!({}));
	assert!(matches!(
		publication_graph(&mut scope, &root, &[r("agent")], "aidash://local").await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(
		scope.calls,
		vec![
			"registry.read:agent",
			"registry.export:agent",
			"publication:agent",
			"registry.read:tool",
			"registry.export:tool"
		]
	);
}
#[rstest]
#[tokio::test]
async fn foreign_tenant_projection_is_denied_before_installation_lookup() {
	let mut scope = graph();
	let entry = scope.entries.get_mut("agent").unwrap();
	entry.installation = Some(Projection {
		contract: 1,
		tenant: "foreign".into(),
		installation: "private".into(),
		revision: 1,
	});
	assert!(matches!(
		local(&mut scope, &r("agent")).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(scope.calls, vec!["raw:agent"]);
}
#[rstest]
fn remote_agent_tool_is_not_resolved_from_same_named_local_content() {
	let tool = entry(
		"remote-tool",
		"tool",
		json!({"registry_deployment":"aidash://remote","provider":"integration.agent@1","operation":"invoke","default_alias":"delegate","tier":"integration","transport":{"transport":"agent","node_id":"remote","agent":r("agent")}}),
	);
	assert!(matches!(
		refs(&tool, "local"),
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}

#[tokio::test]
async fn cross_node_bundle_installation_uses_verified_receiving_node_dependencies() {
	use aidash_domain::registry::Package;
	use sha2::{Digest, Sha256};
	let receiving = "aidash://receiver";
	let publishing = "aidash://publisher";
	let original = r("published-tool");
	let mut installed = entry(
		"installed-tool",
		"tool",
		json!({"transport":"http","endpoint":"https://example.com/tool","replay":"read_only"}),
	);
	installed.version = "4.0.0".into();
	let target = reference(&installed);
	let bundle = entry(
		"bundle",
		"bundle",
		json!({"members":[{"registry_deployment":publishing,"id":original.id,"version":original.version}]}),
	);
	let manifest_source = serde_json::to_string(&Package {
		entity: bundle,
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![original.clone()],
		secrets: vec![],
	})
	.unwrap();
	let source = Version {
		key: "bundle-package".into(),
		repository: publishing.into(),
		owner_tenant: "publisher".into(),
		package_id: "bundle".into(),
		version: "1.0.0".into(),
		kind: "bundle".into(),
		publisher: "fixture".into(),
		source: r("bundle"),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![Dependency {
			reference: original.clone(),
			kind: "tool".into(),
			digest: content(&installed),
			package: None,
		}],
		lineage: BTreeSet::new(),
	};
	let submitted = vec![DependencyBinding {
		source: original,
		target: target.clone(),
	}];
	let mut scope = Fixture {
		entries: BTreeMap::from([(installed.id.clone(), installed)]),
		..Default::default()
	};
	let validation = crate::marketplace::installations::tests::validation();
	let (resolved, dependencies, bindings) = resolve(
		&mut scope,
		&validation,
		&source,
		&json!({}),
		&submitted,
		&BTreeMap::new(),
		receiving,
	)
	.await
	.unwrap();
	assert_eq!(
		resolved.config["members"],
		json!([{"registry_deployment":receiving,"id":target.id,"version":target.version}])
	);
	assert_eq!(dependencies, vec![target]);
	assert_eq!(
		serde_json::to_value(bindings).unwrap(),
		serde_json::to_value(&submitted).unwrap()
	);
	assert!(
		scope
			.calls
			.iter()
			.any(|call| call == "registry.read:installed-tool")
	);
	assert_eq!(
		manifest(&source).unwrap().entity.config["members"][0]["registry_deployment"],
		publishing
	);

	scope.denied = Some("registry.read:installed-tool".into());
	assert!(matches!(
		resolve(
			&mut scope,
			&validation,
			&source,
			&json!({}),
			&submitted,
			&BTreeMap::new(),
			receiving
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	scope.denied = None;
	let mut changed = source.clone();
	changed.dependencies[0].digest = "changed".into();
	assert!(matches!(
		resolve(
			&mut scope,
			&validation,
			&changed,
			&json!({}),
			&submitted,
			&BTreeMap::new(),
			receiving
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let mut undeclared = source;
	undeclared.dependencies.clear();
	assert!(matches!(
		resolve(
			&mut scope,
			&validation,
			&undeclared,
			&json!({}),
			&submitted,
			&BTreeMap::new(),
			receiving
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[tokio::test]
async fn native_source_publication_freezes_the_complete_typed_provider_closure() {
	let source = entry(
		"participant-source",
		"source",
		json!({"scope":"participant","memory":r("native"),"max_tokens":4096}),
	);
	let mut entries = crate::test_support::native_memory_entries();
	entries.push(crate::test_support::entry(
		"fixture-model",
		"model",
		json!({}),
	));
	// A model-backed reranker adds its own exact model edge.
	entries
		.iter_mut()
		.find(|e| e.kind == "reranker")
		.unwrap()
		.config = json!({"provider":"model","model":r("rerank-model")});
	let mut rerank_model = crate::test_support::entry("fixture-model", "model", json!({}));
	rerank_model.id = "rerank-model".into();
	entries.push(rerank_model);
	let mut scope = Fixture {
		entries: entries.into_iter().map(|e| (e.id.clone(), e)).collect(),
		..Default::default()
	};
	let dependencies = publication_graph(&mut scope, &source, &[], "aidash://local")
		.await
		.unwrap();
	assert_eq!(
		dependencies
			.iter()
			.map(|d| (d.reference.id.as_str(), d.kind.as_str()))
			.collect::<Vec<_>>(),
		vec![
			("fixture-model", "model"),
			("native", "memory"),
			("native-embedding", "embedding"),
			("native-reranker", "reranker"),
			("native-tokenizer", "tokenizer"),
			("rerank-model", "model")
		]
	);
	for dependency in dependencies {
		assert_eq!(
			dependency.digest,
			content(&scope.entries[&dependency.reference.id])
		);
		assert!(
			scope
				.calls
				.contains(&format!("registry.export:{}", dependency.reference.id))
		);
	}
	scope.entries.remove("native-tokenizer");
	assert!(
		publication_graph(&mut scope, &source, &[], "aidash://local")
			.await
			.is_err()
	);
}

/// A published Source package that binds these Reference files.
fn reference_source_package(references: &Value) -> Version {
	use aidash_domain::registry::Package;
	use sha2::{Digest, Sha256};
	let manifest_source = serde_json::to_string(&Package {
		entity: entry(
			"project-docs",
			"source",
			json!({"schema_version":1,"source":{"adapter":"reference_attachments","references":references}}),
		),
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	})
	.unwrap();
	Version {
		key: "docs-package".into(),
		repository: "aidash://publisher".into(),
		owner_tenant: "publisher".into(),
		package_id: "project-docs".into(),
		version: "1.0.0".into(),
		kind: "source".into(),
		publisher: "fixture".into(),
		source: r("project-docs"),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	}
}
/// `entity` published by another Tenant, without dependencies.
fn package(entity: Entry) -> Version {
	use sha2::{Digest, Sha256};
	let source = reference(&entity);
	let kind = entity.kind.clone();
	let manifest_source = serde_json::to_string(&aidash_domain::registry::Package {
		entity,
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	})
	.unwrap();
	Version {
		key: "package".into(),
		repository: "aidash://publisher".into(),
		owner_tenant: "publisher".into(),
		package_id: source.id.clone(),
		version: source.version.clone(),
		kind,
		publisher: "fixture".into(),
		source,
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	}
}
fn attachments(file: Uuid) -> Value {
	json!([{"reference_id":file,"digest":"a".repeat(64),"path":"plan.md"}])
}

async fn install(
	scope: &mut Fixture,
	source: &Version,
	config: Value,
) -> Result<(Entry, Vec<EntityRef>, Vec<DependencyBinding>)> {
	let validation = crate::marketplace::installations::tests::validation();
	resolve(
		scope,
		&validation,
		source,
		&config,
		&[],
		&BTreeMap::new(),
		"aidash://receiver",
	)
	.await
}

#[rstest]
#[tokio::test]
async fn installing_a_source_needs_the_right_to_read_every_file_it_binds() {
	let file = Uuid::new_v4();
	let source = reference_source_package(&attachments(file));
	let mut scope = Fixture::default();

	install(&mut scope, &source, json!({})).await.unwrap();
	assert!(scope.calls.contains(&format!("reference.read:{file}")));

	scope.denied = Some(format!("reference.read:{file}"));
	assert!(matches!(
		install(&mut scope, &source, json!({})).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
}

#[rstest]
#[tokio::test]
async fn an_installer_cannot_swap_the_files_a_source_binds_through_configuration() {
	let source = reference_source_package(&attachments(Uuid::new_v4()));
	let mut scope = Fixture::default();

	let swapped = install(
		&mut scope,
		&source,
		json!({"source":{"adapter":"reference_attachments","references":attachments(Uuid::new_v4())}}),
	)
	.await;

	assert!(matches!(swapped, Err(Error::Invalid(_))), "{swapped:?}");
	assert!(
		scope
			.calls
			.iter()
			.all(|call| !call.starts_with("reference.read")),
		"refused before any file is looked at"
	);
}

#[rstest]
fn native_provider_dependency_substitution_rewrites_every_role() {
	let mut provider = crate::test_support::native_memory_entries()
		.into_iter()
		.find(|e| e.kind == "memory")
		.unwrap();
	let dependencies = refs(&provider, "aidash://publisher").unwrap();
	let bindings = dependencies
		.into_iter()
		.map(|(source, _)| DependencyBinding {
			target: r(&format!("installed-{}", source.id)),
			source,
		})
		.collect::<Vec<_>>();
	rewrite(&mut provider, &bindings, "aidash://receiver").unwrap();
	for (reference, _) in refs(&provider, "aidash://receiver").unwrap() {
		assert!(reference.id.starts_with("installed-"));
	}
	let mut source = entry(
		"source",
		"source",
		json!({"scope":"thread","memory":r("native"),"max_tokens":4096}),
	);
	rewrite(
		&mut source,
		&[DependencyBinding {
			source: r("native"),
			target: r("installed-native"),
		}],
		"aidash://receiver",
	)
	.unwrap();
	assert_eq!(source.config["memory"], json!(r("installed-native")));
	let mut reranker = entry(
		"ranker",
		"reranker",
		json!({"provider":"model","model":r("fixture-model")}),
	);
	rewrite(&mut reranker, &bindings, "aidash://receiver").unwrap();
	assert_eq!(
		reranker.config["model"],
		json!(r("installed-fixture-model"))
	);
}

#[rstest]
#[tokio::test]
async fn model_installation_overrides_validate_compaction_threshold_against_effective_window() {
	use aidash_domain::model::ModelConfig;
	use aidash_domain::registry::Package;
	use sha2::{Digest, Sha256};

	let package_model = entry(
		"fixture-model",
		"model",
		json!({
			"provider": "openai_compatible",
			"model_id": "fixture",
			"endpoint": "https://example.test/v1",
			"context_window": 872_000,
			"provider_max_output_tokens": 128_000,
			"compaction_threshold": 500_000,
			"modalities": ["text"],
			"cost": {},
		}),
	);
	let manifest_source = serde_json::to_string(&Package {
		entity: package_model,
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	})
	.unwrap();
	let source = Version {
		key: "model-package".into(),
		repository: "aidash://publisher".into(),
		owner_tenant: "publisher".into(),
		package_id: "fixture-model".into(),
		version: "1.0.0".into(),
		kind: "model".into(),
		publisher: "fixture".into(),
		source: r("fixture-model"),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	};
	let mut scope = Fixture::default();

	// Lowering context_window below the package's compaction_threshold is refused.
	let lowered = install(&mut scope, &source, json!({"context_window": 272_000})).await;
	assert!(
		matches!(
			lowered,
			Err(Error::Domain(aidash_domain::Error::Invalid(_)))
		),
		"{lowered:?}"
	);

	// Overriding compaction_threshold above the overridden context_window is refused.
	let exceeded = install(
		&mut scope,
		&source,
		json!({"context_window": 272_000, "compaction_threshold": 272_001}),
	)
	.await;
	assert!(
		matches!(
			exceeded,
			Err(Error::Domain(aidash_domain::Error::Invalid(_)))
		),
		"{exceeded:?}"
	);

	// Overriding compaction_threshold with "maximum" or clearing to automatic recomputes from the new window.
	let (maximum_entry, _, _) = install(
		&mut scope,
		&source,
		json!({"context_window": 272_000, "compaction_threshold": "maximum"}),
	)
	.await
	.unwrap();
	let maximum_cfg: ModelConfig = serde_json::from_value(maximum_entry.config).unwrap();
	assert_eq!(maximum_cfg.compaction_threshold(), 272_000);

	let (auto_entry, _, _) = install(
		&mut scope,
		&source,
		json!({"context_window": 272_000, "compaction_threshold": null}),
	)
	.await
	.unwrap();
	let auto_cfg: ModelConfig = serde_json::from_value(auto_entry.config).unwrap();
	assert_eq!(auto_cfg.compaction_threshold(), 272_000);
}

/// An installed copy is a new definition of the Tenant: what the package and the
/// installer leave out, or null, is pinned as at any registration (ADR 0249).
#[rstest]
#[case::model(
	"model",
	json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"anthropic/claude-haiku-5.5","endpoint":"https://openrouter.ai/api/v1","context_window":200_000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{},"wire_api":"chat","cache_mode":"none"}),
	json!({"wire_api":null,"cache_mode":null}),
	&[("/wire_api", "responses"), ("/cache_mode", "explicit")]
)]
#[case::source(
	"source",
	json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}}),
	json!({"context_source":{"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null}}}),
	&[
		("/context_source/query", "accepted-inputs-first@1"),
		("/context_source/refresh", "revision-bound@1"),
	]
)]
#[tokio::test]
async fn installing_pins_the_policies_that_configuration_leaves_out(
	#[case] kind: &str,
	#[case] published: Value,
	#[case] config: Value,
	#[case] pinned: &[(&str, &str)],
) {
	let source = package(entry("published", kind, published));
	let validation =
		crate::marketplace::installations::tests::validation().with_provider_credentials(true);
	let (installed, _, _) = resolve(
		&mut Fixture::default(),
		&validation,
		&source,
		&config,
		&[],
		&BTreeMap::new(),
		"aidash://receiver",
	)
	.await
	.unwrap();
	for (field, value) in pinned {
		assert_eq!(
			installed.config.pointer(field),
			Some(&json!(value)),
			"{field}"
		);
	}
}

#[tokio::test]
async fn a_source_declaration_override_must_be_an_object() {
	let source = package(entry(
		"published",
		"source",
		json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}}),
	));
	let error = install(
		&mut Fixture::default(),
		&source,
		json!({"context_source":["aidash.native-context/1","workspace_retrieval",{"read":[],"write":[],"detail":null}]}),
	)
	.await
	.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("context_source must be an object"),
		"{error}"
	);
}

/// Every field of an Agent, a Model and a Source declaration is refused or accepted as classified,
/// so a new field cannot slip past the dependency protection.
#[rstest]
#[case::agent(aidash_domain::registry::fields::AGENT_INSTALLATION)]
#[case::model(aidash_domain::registry::fields::MODEL_INSTALLATION)]
#[case::source(aidash_domain::registry::fields::SOURCE_INSTALLATION)]
fn configuration_overrides_only_the_fields_classified_as_overridable(
	#[case] table: &[(&str, OnInstall)],
) {
	for (field, class) in table {
		let result = require_overridable(table, &json!({ *field: null }));
		match class {
			OnInstall::Overridable => result.unwrap(),
			OnInstall::Dependency | OnInstall::Protected => {
				assert!(matches!(result, Err(Error::Invalid(_))), "{field}");
			}
		}
	}
}

#[rstest]
#[case::model(json!({"model":r("other")}), "require bindings")]
#[case::bindings(json!({"bindings":[]}), "require bindings")]
#[case::removals(json!({"remove_default":[]}), "cannot override remove_default")]
#[case::embedding(json!({"reference_embedding":null}), "cannot override reference_embedding")]
#[case::former_tools(json!({"tools":[]}), "require bindings")]
#[case::unknown(json!({"future_policy":"v2"}), "invalid Agent bindings")]
#[tokio::test]
async fn an_installer_cannot_configure_the_dependencies_of_an_agent(
	#[case] config: Value,
	#[case] message: &str,
) {
	use aidash_domain::registry::Package;
	use sha2::{Digest, Sha256};
	let manifest_source = serde_json::to_string(&Package {
		entity: entry(
			"agent",
			"agent",
			json!({"model":null,"exposure":{"version":"deferred@1"},"instructions":"Fixture"}),
		),
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	})
	.unwrap();
	let source = Version {
		key: "agent-package".into(),
		repository: "aidash://publisher".into(),
		owner_tenant: "publisher".into(),
		package_id: "agent".into(),
		version: "1.0.0".into(),
		kind: "agent".into(),
		publisher: "fixture".into(),
		source: r("agent"),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	};

	let error = install(&mut Fixture::default(), &source, config)
		.await
		.unwrap_err();

	assert!(error.to_string().contains(message), "{error}");
}

#[rstest]
#[case::retired_budgets_and_unload(true)]
#[case::unchanged_config_stale_unload_normalization(false)]
#[tokio::test]
async fn local_accepts_marketplace_agent_rewritten_by_migration_0138_and_rejects_tampering(
	#[case] with_budgets_and_explicit_unload: bool,
) {
	use aidash_domain::marketplace::Version;
	use aidash_domain::registry::bindings::{
		AgentNormalization, BINDING_SCHEMA, Binding, BindingOrigin, DEFAULT_TOOLS,
		NormalizedBinding, QualifiedRef,
	};

	let projection = Projection {
		contract: 1,
		tenant: "tenant".into(),
		installation: "install-1".into(),
		revision: 1,
	};
	let exposure = if with_budgets_and_explicit_unload {
		json!({
			"version": "deferred@1",
			"metadata_bytes": 4096,
			"schema_bytes": 16384,
			"skill_bytes": 32768
		})
	} else {
		json!({"version": "deferred@1"})
	};
	let bindings = if with_budgets_and_explicit_unload {
		json!([
			{
				"kind": "tool",
				"target": {
					"registry_deployment": "aidash://local",
					"id": "aidash.capability_unload",
					"version": "1.0.0"
				},
				"narrow": {}
			}
		])
	} else {
		json!([])
	};
	let mut retained = entry(
		"mkt-agent",
		"agent",
		json!({
			"model": r("model"),
			"instructions": "Installed agent",
			"exposure": exposure,
			"bindings": bindings,
			"remove_default": DEFAULT_TOOLS,
		}),
	);
	retained.installation = Some(projection.clone());
	retained.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: "aidash://local".into(),
		bindings: vec![NormalizedBinding {
			binding: Binding::tool(QualifiedRef {
				registry_deployment: "aidash://local".into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			}),
			origin: BindingOrigin::Required,
		}],
	});

	let mut migrated = retained.clone();
	migrated.config["exposure"] = json!({"version": "deferred@1"});
	migrated.config["bindings"] = json!([]);
	migrated.binding_normalization = None;

	let source = Version {
		key: "source".into(),
		repository: "aidash://publisher".into(),
		owner_tenant: "publisher".into(),
		package_id: "pkg".into(),
		version: "1.0.0".into(),
		kind: "agent".into(),
		publisher: "fixture".into(),
		source: r("agent"),
		digest: "sha256:fixture".into(),
		manifest_source: "{}".into(),
		dependencies: vec![],
		lineage: BTreeSet::new(),
	};
	let revision = Revision {
		installation: "install-1".into(),
		tenant: "tenant".into(),
		revision: 1,
		digest: "digest".into(),
		entry: retained.clone(),
		config: json!({}),
		dependencies: vec![],
		bindings: vec![],
		source,
	};

	let mut scope = Fixture {
		entries: BTreeMap::from([("mkt-agent".into(), migrated.clone())]),
		revision: Some(revision.clone()),
		..Fixture::default()
	};
	let resolved = local(&mut scope, &r("mkt-agent")).await.unwrap();
	assert_eq!(resolved, migrated);

	// Any non-0138 change to the live Registry entry must still fail closed.
	let mut tampered = migrated;
	tampered.config["instructions"] = json!("Tampered instructions");
	let mut tampered_scope = Fixture {
		entries: BTreeMap::from([("mkt-agent".into(), tampered)]),
		revision: Some(revision),
		..Fixture::default()
	};
	assert!(matches!(
		local(&mut tampered_scope, &r("mkt-agent")).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
}

#[tokio::test]
async fn private_context_and_frozen_package_resolution_handle_pre_0138_deferred_agents() {
	use aidash_domain::marketplace::Version;
	use aidash_domain::registry::Package;
	use sha2::{Digest, Sha256};

	// 1. Reading an immutable pre-0138 Marketplace revision carrying retired budget
	// keys via `private_context` succeeds, while bogus unknown keys still fail.
	let pre_0138_revision_entry = entry(
		"mkt-pre-0138",
		"agent",
		json!({
			"model": r("model"),
			"instructions": "Original frozen instructions",
			"exposure": {
				"version": "deferred@1",
				"metadata_bytes": 4096,
				"schema_bytes": 16384,
				"skill_bytes": 32768
			},
			"remove_default": [],
		}),
	);
	private_context(&mut Fixture::default(), &pre_0138_revision_entry)
		.await
		.unwrap();

	let mut bogus = pre_0138_revision_entry.clone();
	bogus.config["exposure"]["unknown_key"] = json!(1);
	assert!(
		private_context(&mut Fixture::default(), &bogus)
			.await
			.is_err()
	);

	// 2. Installing or configuring an existing digest-verified pre-0138 frozen
	// Marketplace Agent package (carrying retired budget keys and explicit
	// capability_unload@1.0.0) across deployments preserves signed manifest
	// bytes/digest and adapts only the receiving projection.
	let publisher = "aidash://publisher";
	let mut frozen_cross = pre_0138_revision_entry.clone();
	frozen_cross.config["bindings"] = json!([
		{"kind":"tool","target":{"registry_deployment":publisher,"id":"aidash.capability_unload","version":"1.0.0"},"narrow":{}},
		{"kind":"tool","target":{"registry_deployment":publisher,"id":"aidash.capability_describe","version":"1.0.0"},"narrow":{}},
		{"kind":"tool","target":{"registry_deployment":publisher,"id":"aidash.capability_load","version":"1.0.0"},"narrow":{}}
	]);
	let manifest_source = serde_json::to_string(&Package {
		entity: frozen_cross,
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![r("model")],
		secrets: vec![],
	})
	.unwrap();
	let digest = format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes()));
	let model_entry = entry(
		"model",
		"model",
		json!({
			"provider": "openai_compatible",
			"model_id": "fixture-model",
			"endpoint": "https://model.example/v1",
			"context_window": 128000,
			"provider_max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {}
		}),
	);
	let source = Version {
		key: "pre-0138-agent-package".into(),
		repository: publisher.into(),
		owner_tenant: "publisher".into(),
		package_id: "pre-0138-agent".into(),
		version: "1.0.0".into(),
		kind: "agent".into(),
		publisher: "fixture".into(),
		source: r("mkt-pre-0138"),
		digest: digest.clone(),
		manifest_source,
		dependencies: vec![aidash_domain::marketplace::Dependency {
			reference: r("model"),
			kind: "model".into(),
			digest: content(&model_entry),
			package: None,
		}],
		lineage: BTreeSet::new(),
	};
	// A new installation binds the tools at the versions this build registers.
	let exposure_version = aidash_domain::registry::bindings::QualifiedRef::builtin(
		"aidash://receiver",
		"capability_load",
	)
	.version;
	let seed_builtins = |node: &str, model: Entry| {
		let mut entries = BTreeMap::from([("model".into(), model)]);
		for builtin in crate::test_support::builtin_entries(node) {
			if !matches!(
				builtin.id.as_str(),
				"aidash.capability_describe" | "aidash.capability_load"
			) || builtin.version == exposure_version
			{
				entries.entry(builtin.id.clone()).or_insert(builtin);
			}
		}
		for op in ["memory_list", "memory_grep", "memory_read", "memory_amend"] {
			let mut tool = entry(
				&format!("aidash.{op}"),
				"tool",
				json!(aidash_domain::tool::providers::core_descriptor(node, op).unwrap()),
			);
			tool.version =
				aidash_domain::registry::bindings::QualifiedRef::builtin(node, op).version;
			entries.entry(tool.id.clone()).or_insert(tool);
		}
		entries
	};
	let validation = crate::marketplace::installations::tests::validation();
	let mut scope = Fixture {
		entries: seed_builtins("aidash://receiver", model_entry.clone()),
		..Fixture::default()
	};
	let (resolved_entry, deps, _bindings) = resolve_with(
		&mut scope,
		&validation,
		&source,
		&json!({"instructions": "Configured in another tenant"}),
		Resolution::Submitted(&[]),
		&BTreeMap::new(),
		"aidash://receiver",
	)
	.await
	.unwrap();
	// Original manifest digest stays intact and receiving projection is clean post-0138.
	assert_eq!(source.digest, digest);
	assert_eq!(
		resolved_entry.config["instructions"],
		"Configured in another tenant"
	);
	assert_eq!(
		resolved_entry.config["exposure"],
		json!({"version": "deferred@1"})
	);
	let received = resolved_entry.config["bindings"].as_array().unwrap();
	assert_eq!(received.len(), 2);
	for (binding, id) in received
		.iter()
		.zip(["aidash.capability_describe", "aidash.capability_load"])
	{
		assert_eq!(
			binding["target"],
			json!({"registry_deployment":"aidash://receiver","id":id,"version":exposure_version})
		);
	}
	assert!(deps.contains(&r("model")));
	assert_eq!(
		manifest(&source).unwrap().entity.config["bindings"][1]["target"]["registry_deployment"],
		publisher
	);
	scope.denied = Some("registry.read:aidash.capability_load".into());
	assert!(matches!(
		resolve_with(
			&mut scope,
			&validation,
			&source,
			&json!({}),
			Resolution::Submitted(&[]),
			&BTreeMap::new(),
			"aidash://receiver"
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	let mut wrong_origin = source.clone();
	wrong_origin.repository = "aidash://other".into();
	scope.denied = None;
	assert!(matches!(
		resolve_with(
			&mut scope,
			&validation,
			&wrong_origin,
			&json!({}),
			Resolution::Submitted(&[]),
			&BTreeMap::new(),
			"aidash://receiver"
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));

	assert!(
		validation
			.validate_in(&manifest(&source).unwrap().entity, false)
			.is_err()
	);
	let redistributed = crate::marketplace::publication::tests::redistribute_frozen_agent(
		&source,
		model_entry.clone(),
		resolved_entry,
	)
	.await;
	let (reinstalled, _, _) = resolve_with(
		&mut scope,
		&validation,
		&redistributed,
		&json!({}),
		Resolution::Submitted(&[]),
		&BTreeMap::new(),
		"aidash://receiver",
	)
	.await
	.unwrap();
	assert_eq!(
		reinstalled.config["instructions"],
		"Original frozen instructions"
	);
	assert_eq!(
		reinstalled.config["exposure"],
		json!({"version":"deferred@1"})
	);
	assert_eq!(
		reinstalled.config["bindings"][0]["target"]["registry_deployment"],
		"aidash://receiver"
	);

	// 3. Same-deployment frozen pre-0138 package with explicit 1.0.0 describe/load
	// pins re-pins them to the current versions against the receiving tenant's seeded built-ins.
	let local_node = "aidash://local";
	let mut frozen_local = pre_0138_revision_entry;
	frozen_local.config["bindings"] = json!([
		{
			"kind": "tool",
			"target": {"registry_deployment": local_node, "id": "aidash.capability_unload", "version": "1.0.0"},
			"narrow": {}
		},
		{
			"kind": "tool",
			"target": {"registry_deployment": local_node, "id": "aidash.capability_describe", "version": "1.0.0"},
			"narrow": {}
		},
		{
			"kind": "tool",
			"target": {"registry_deployment": local_node, "id": "aidash.capability_load", "version": "1.0.0"},
			"narrow": {}
		}
	]);
	let local_manifest = serde_json::to_string(&Package {
		entity: frozen_local,
		author: "fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	})
	.unwrap();
	let local_source = Version {
		key: "pre-0138-local-package".into(),
		repository: local_node.into(),
		owner_tenant: "publisher".into(),
		package_id: "pre-0138-local".into(),
		version: "1.0.0".into(),
		kind: "agent".into(),
		publisher: "fixture".into(),
		source: r("mkt-pre-0138"),
		digest: format!("sha256:{:x}", Sha256::digest(local_manifest.as_bytes())),
		manifest_source: local_manifest,
		dependencies: vec![aidash_domain::marketplace::Dependency {
			reference: r("model"),
			kind: "model".into(),
			digest: content(&model_entry),
			package: None,
		}],
		lineage: BTreeSet::new(),
	};
	let mut local_scope = Fixture {
		entries: seed_builtins(local_node, model_entry),
		..Fixture::default()
	};
	let (resolved_local, _, _) = resolve_with(
		&mut local_scope,
		&validation,
		&local_source,
		&json!({}),
		Resolution::Submitted(&[]),
		&BTreeMap::new(),
		local_node,
	)
	.await
	.unwrap();
	let resolved_bindings = resolved_local.config["bindings"].as_array().unwrap();
	assert_eq!(resolved_bindings.len(), 2);
	assert!(resolved_bindings.iter().all(|b| {
		matches!(
			b["target"]["id"].as_str(),
			Some("aidash.capability_describe" | "aidash.capability_load")
		) && b["target"]["version"] == exposure_version
	}));

	// Caller-supplied retired budget keys in `config` must still be strictly rejected.
	let mut caller_scope = Fixture {
		entries: BTreeMap::from([("model".into(), entry("model", "model", json!({})))]),
		..Fixture::default()
	};
	let err = resolve_with(
		&mut caller_scope,
		&validation,
		&source,
		&json!({"exposure": {"version": "deferred@1", "schema_bytes": 4096}}),
		Resolution::Submitted(&[]),
		&BTreeMap::new(),
		"aidash://receiver",
	)
	.await
	.unwrap_err();
	assert!(matches!(err, Error::Invalid(_)), "{err}");
}

#[rstest]
#[case::no_publication(None)]
#[case::published_native(Some("agent-package".into()))]
#[tokio::test]
async fn native_agent_frozen_dependency_requires_the_exact_migration_and_digest(
	#[case] publication: Option<String>,
) {
	let original = entry(
		"local-agent",
		"agent",
		json!({
			"model": r("model"), "instructions":"Assist.", "bindings":[],
			"exposure":{"version":"deferred@1","schema_bytes":45454}
		}),
	);
	let mut source = package(entry(
		"bundle",
		"bundle",
		json!({
			"members":[{"registry_deployment":"aidash://publisher","id":"local-agent","version":"1.0.0"}]
		}),
	));
	source.dependencies.push(Dependency {
		reference: reference(&original),
		kind: "agent".into(),
		digest: content(&original),
		package: publication,
	});
	let mut scope = graph();
	scope.pre_0138 = Some(original.clone());
	let mut migrated = original;
	migrated.config["exposure"] = json!({"version":"deferred@1"});
	scope.entries.insert(migrated.id.clone(), migrated.clone());
	let (_, dependencies, _) = install(&mut scope, &source, json!({})).await.unwrap();
	assert!(dependencies.contains(&reference(&migrated)));

	scope.entries.get_mut("local-agent").unwrap().config["instructions"] = json!("Different");
	assert!(matches!(
		install(&mut scope, &source, json!({})).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
	scope.entries.insert(migrated.id.clone(), migrated);
	scope.pre_0138.as_mut().unwrap().config["exposure"]["schema_bytes"] = json!(12345);
	assert!(matches!(
		install(&mut scope, &source, json!({})).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
	scope.pre_0138 = None;
	assert!(matches!(
		install(&mut scope, &source, json!({})).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
}
