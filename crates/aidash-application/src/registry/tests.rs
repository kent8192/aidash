use super::*;
use crate::ports::registry::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	model::ModelConfig,
	registry::{
		AgentConfig,
		rules::{digest, overlay_config},
	},
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};

mod agent_plugins;
mod memory;
mod pinned_policies;
mod projection;

struct CoreContracts;
impl CoreToolCatalog for CoreContracts {
	fn specifications(
		&self,
		_: &aidash_domain::capabilities::CoreCapabilities,
	) -> BTreeMap<String, aidash_domain::provider::ToolSpec> {
		BTreeMap::new()
	}
}
#[fixture]
fn validation() -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(CoreContracts))
}
fn validate(entry: &Entry) -> Result<()> {
	validation().validate_in(entry, true)
}
fn skill_instructions(entry: &Entry) -> Result<String> {
	aidash_domain::registry::rules::skill_instructions(entry).map_err(Into::into)
}

#[derive(Default)]
struct Scope {
	entries: BTreeMap<String, Entry>,
	pages: Vec<(String, String, Value)>,
	generated: BTreeSet<String>,
	trace: Vec<String>,
	events: Vec<(String, Value)>,
	documents: Option<Value>,
	image_index: Option<Value>,
	image_data: Option<Value>,
	fail_documents: bool,
	fail_image_embedding: bool,
	denied_documents: BTreeSet<String>,
	secret_hosts: BTreeMap<String, Vec<String>>,
	plugins: BTreeMap<String, crate::ports::bindings::StoredAgentPlugin>,
	/// Stored Reference Document texts, by document index.
	texts: Vec<(usize, String)>,
}

#[async_trait]
impl PrivateKnowledgeRead for Scope {
	async fn documents(&mut self, entry: &Entry) -> Result<Option<Value>> {
		self.trace.push("private_read".into());
		if self.denied_documents.contains(&entry.id) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(self.documents.clone())
	}
	async fn image_index(&mut self, _: &Entry) -> Result<Option<Value>> {
		Ok(self.image_index.clone())
	}
	async fn texts(&mut self, _: &Entry) -> Result<Vec<(usize, String)>> {
		Ok(self.texts.clone())
	}
}
impl Scope {
	async fn embed_fixture(
		&mut self,
		reference: &aidash_domain::registry::EntityRef,
		images: &[aidash_domain::registry::knowledge::ValidatedImage],
	) -> Result<(Entry, Vec<Vec<f32>>)> {
		self.trace.push("image_embedding".into());
		if self.fail_image_embedding {
			return Err(Error::upstream(
				crate::upstream::Service::Semantic,
				"embed images",
				"embedding unavailable",
			));
		}
		let entry = self
			.entries
			.get(&identity(&reference.id, &reference.version))
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		Ok((entry, images.iter().map(|_| vec![1.0, 0.0]).collect()))
	}
}
#[async_trait]
impl PrivateKnowledgeScope for Scope {
	async fn insert_documents(&mut self, _: &Entry, documents: Value) -> Result<()> {
		self.trace.push("private_documents".into());
		if self.fail_documents {
			return Err(Error::Conflict("private documents changed".into()));
		}
		self.documents = Some(documents);
		Ok(())
	}
	async fn insert_image_index(&mut self, _: &Entry, index: Value) -> Result<()> {
		self.trace.push("image_index".into());
		self.image_index = Some(index);
		Ok(())
	}
	async fn insert_image_data(&mut self, _: &Entry, data: Value) -> Result<()> {
		self.trace.push("image_data".into());
		self.image_data = Some(data);
		Ok(())
	}
	async fn insert_texts(
		&mut self,
		_: &Entry,
		texts: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		self.texts = texts
			.into_iter()
			.map(|text| (text.document_index, text.text))
			.collect();
		Ok(())
	}
}

#[rstest]
#[tokio::test]
async fn reference_embedding_failure_precedes_all_registration_writes() {
	let mut scope = Scope {
		fail_image_embedding: true,
		..Default::default()
	};
	let entry = definition(
		"",
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Work","reference_embedding":{"id":"embed","version":"1.0.0"}}),
	);
	let registration = personal::PersonalRegistration {
		entry,
		documents: json!([{"name":"chart.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]),
		source: definition("private", "source", json!({})),
		objects: Default::default(),
	};
	let (reference, images) = personal::reference_images(&registration).unwrap().unwrap();
	let error = scope.embed_fixture(&reference, &images).await.unwrap_err();
	assert!(error.to_string().contains("embedding unavailable"));
	assert_eq!(scope.trace, ["image_embedding"]);
	assert!(scope.entries.is_empty());
	assert!(scope.documents.is_none());
	assert!(scope.events.is_empty());
}

#[rstest]
#[tokio::test]
async fn malformed_reference_set_is_refused_before_any_embedding() {
	let scope = Scope::default();
	let entry = definition(
		"",
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Work","reference_embedding":{"id":"embed","version":"1.0.0"}}),
	);
	let registration = personal::PersonalRegistration {
		entry,
		documents: json!([
			{"name":"good.png","media_type":"image/png","data_base64":"iVBORw0KGgo="},
			{"name":"bad.png","media_type":"image/png","data_base64":"%%%"}
		]),
		source: definition("private", "source", json!({})),
		objects: Default::default(),
	};
	assert!(personal::reference_images(&registration).is_err());
	assert!(scope.trace.is_empty());
	assert!(scope.entries.is_empty());
}

#[rstest]
#[tokio::test]
async fn reference_images_are_embedded_before_the_private_index_is_written(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::default();
	scope.put_builtins("aidash://home");
	scope.put(definition("model", "model", json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"https://example.test","context_window":131072,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}})));
	scope.put(definition("embed", "embedding", json!({"provider":"openai_compatible","endpoint":"https://example.com","model":"embed","model_version":"1.0.0","dimensions":2,"inputs":["text","image"]})));
	let mut entry = definition(
		"",
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Work","reference_embedding":{"id":"embed","version":"1.0.0"}}),
	);
	let documents =
		json!([{"name":"chart.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	let source = bindings::private::attach(&mut entry, "aidash://home", &documents).unwrap();
	let retry_entry = entry.clone();
	let retry_source = source.clone();
	let key = Uuid::new_v4();
	let registration = personal::PersonalRegistration {
		entry,
		documents: documents.clone(),
		source,
		objects: Default::default(),
	};
	let (reference, images) = personal::reference_images(&registration).unwrap().unwrap();
	let prepared = scope.embed_fixture(&reference, &images).await.unwrap();
	let registered = personal::register(
		&mut scope,
		&validation,
		registration,
		Some(prepared),
		key,
		"aidash://home",
	)
	.await
	.unwrap();
	assert_eq!(registered.id, "assigned");
	let index = scope.image_index.as_ref().unwrap();
	assert_eq!(index["agent_id"], "assigned");
	assert_eq!(index["agent_version"], registered.version);
	assert!(
		!scope
			.documents
			.as_ref()
			.unwrap()
			.to_string()
			.contains("iVBORw0KGgo=")
	);
	assert_eq!(
		scope.image_data.as_ref().unwrap()[0]["data_base64"],
		"iVBORw0KGgo="
	);
	assert!(!index.to_string().contains("iVBORw0KGgo="));
	let position = |name: &str| scope.trace.iter().position(|step| step == name).unwrap();
	assert!(position("image_embedding") < position("assign"));
	assert!(position("private_documents") < position("image_index"));
	// Providers may produce slightly different vectors on an idempotent retry.
	// The previously committed collection remains authoritative for this version.
	scope.image_index.as_mut().unwrap()["points"][0]["vector"] = json!([0.0, 1.0]);
	let saved = scope.image_index.clone();
	let retry_embedding = scope.entries.get("embed@1.0.0").unwrap().clone();
	personal::register(
		&mut scope,
		&validation,
		personal::PersonalRegistration {
			entry: retry_entry,
			documents,
			source: retry_source,
			objects: Default::default(),
		},
		Some((retry_embedding, vec![vec![1.0, 0.0]])),
		key,
		"aidash://home",
	)
	.await
	.unwrap();
	assert_eq!(scope.image_index, saved);
}
fn identity(id: &str, version: &str) -> String {
	format!("{id}@{version}")
}
impl Scope {
	fn put_builtins(&mut self, node: &str) {
		for declaration in crate::test_support::builtin_entries(node) {
			self.put(declaration);
		}
	}
	fn put(&mut self, entry: Entry) {
		self.entries
			.insert(identity(&entry.id, &entry.version), entry);
	}
	fn event(&mut self, kind: &str, payload: Value) {
		self.trace.push(kind.into());
		self.events.push((kind.into(), payload));
	}
}
#[async_trait]
impl DefinitionLookup for Scope {
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> Result<Option<crate::ports::bindings::StoredAgentPlugin>> {
		Ok(self.plugins.get(digest).cloned())
	}
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		self.trace.push(format!("read:{id}@{version}"));
		self.entries
			.get(&identity(id, version))
			.cloned()
			.ok_or_else(|| Error::NotFound(id.into()))
	}
	async fn tenant_secret_hosts(&mut self, name: &str) -> Result<Option<Vec<String>>> {
		Ok(self.secret_hosts.get(name).cloned())
	}
}
#[async_trait]
impl DefinitionWriter for Scope {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		self.trace.push("insert".into());
		if let Some(existing) = self.entries.get(&identity(&entry.id, &entry.version)) {
			if existing != entry {
				return Err(Error::Conflict("immutable definition".into()));
			}
			return Ok(false);
		}
		self.put(entry.clone());
		Ok(true)
	}
}
#[async_trait]
impl RegistrationScope for Scope {
	async fn assign_id(&mut self, entry: &mut Entry, _: Option<Uuid>) -> Result<()> {
		self.trace.push("assign".into());
		if entry.id.is_empty() {
			entry.id = "assigned".into();
		}
		Ok(())
	}
	async fn authorize(&mut self, entry: &Entry) -> Result<()> {
		self.trace.push(format!("authorize:{}", entry.id));
		Ok(())
	}
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()> {
		self.event(kind, payload);
		Ok(())
	}
}
#[async_trait]
impl RegistryRead for Scope {
	async fn definitions(
		&mut self,
		_: Option<&str>,
		offset: usize,
		limit: Option<usize>,
	) -> Result<Vec<DefinitionDocument>> {
		Ok(self
			.pages
			.iter()
			.skip(offset)
			.take(limit.unwrap_or(usize::MAX))
			.map(|(id, version, metadata)| DefinitionDocument {
				id: id.clone(),
				version: version.clone(),
				metadata: metadata.clone(),
			})
			.collect())
	}
	async fn generated(&mut self, id: &str, version: &str) -> Result<bool> {
		Ok(self.generated.contains(&identity(id, version)))
	}
}
fn definition(id: &str, kind: &str, config: Value) -> Entry {
	let name = if id.is_empty() { "Fixture" } else { id };
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":name},"description":{"en":"fixture"},"config":config})).unwrap()
}
#[rstest]
#[tokio::test]
async fn registration_rejects_wrong_reference_kind_before_any_write(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::default();
	scope.put(definition(
		"model",
		"skill",
		json!({"instructions":"not a model"}),
	));
	let agent = definition(
		"agent",
		"agent",
		json!({"bindings":[],"remove_default":[],"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"execute"}),
	);
	let error = register_definition(&mut scope, &validation, &agent, "aidash://home")
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "model must reference a model");
	// The new-Agent defaults look for a stored version of this Agent and never
	// read the model (ADR 0115); reference validation reads it.
	assert_eq!(
		scope.trace,
		[
			"read:agent@1.0.0",
			"read:aidash.word@1.0.0",
			"read:aidash.excel@1.0.0",
			"read:aidash.powerpoint@1.0.0",
			"read:aidash.pdf@1.0.0",
			"read:aidash.web-research@1.0.0",
			"read:aidash.data-analysis@1.0.0",
			"read:aidash.request-and-thread@1.0.0",
			"read:aidash.working-in-a-team@1.0.0",
			"read:aidash.approvals-and-sign-in@1.0.0",
			"read:aidash.scratch-space-and-drives@1.0.0",
			"read:aidash.memory-and-history@1.0.0",
			"read:aidash.skill-creator@1.0.0",
			"read:aidash.memory_list@1.0.0",
			"read:aidash.memory_grep@1.0.0",
			"read:aidash.memory_read@1.0.0",
			"read:aidash.memory_amend@1.0.0",
			"read:model@1.0.0",
		]
	);
	assert!(scope.events.is_empty());
}

#[rstest]
#[tokio::test]
async fn idempotent_registration_emits_one_event_and_preserves_input(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::default();
	let mut input = definition(
		"skill",
		"skill",
		json!({"instructions":"Use the original evidence"}),
	);
	input.id.clear();
	let first = register(
		&mut scope,
		&validation,
		input.clone(),
		None,
		true,
		"aidash://home",
	)
	.await
	.unwrap();
	let replay = register(&mut scope, &validation, input, None, true, "aidash://home")
		.await
		.unwrap();
	assert_eq!(first, replay);
	assert_eq!(
		scope.trace,
		[
			"assign",
			"authorize:assigned",
			"insert",
			"registry.registered",
			"assign",
			"authorize:assigned",
			"insert"
		]
	);
	assert_eq!(
		scope.events,
		[(
			"registry.registered".into(),
			json!({"id":"assigned","version":"1.0.0","kind":"skill"})
		)]
	);
}

#[rstest]
#[case::remote(false)]
#[case::local(true)]
fn tool_registration_rejects_a_deployment_secret(
	validation: DefinitionValidation,
	#[case] local: bool,
) {
	for name in [json!("AIDASH_SECRET_BRAVE_SEARCH"), json!(null)] {
		let mut tool = crate::test_support::http_tool("aidash://local", "tool", "lookup");
		tool.config["transport"]["credential_env"] = name;
		let error = validation.validate_in(&tool, local).unwrap_err();
		assert!(
			error
				.to_string()
				.contains("cannot name a Deployment secret"),
			"{error}"
		);
	}
}

fn tool_with_secret(name: &str) -> Entry {
	let mut tool = crate::test_support::http_tool("aidash://home", "tool", "lookup");
	tool.config["transport"]["secret"] = json!(name);
	tool
}
#[rstest]
fn a_tenant_secret_is_refused_where_the_deployment_offers_none(validation: DefinitionValidation) {
	let tool = tool_with_secret("search");
	let error = validation.validate_in(&tool, true).unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Tenant Secrets are not available"),
		"{error}"
	);
}
#[rstest]
#[case::malformed_name("Not A Name")]
fn tool_registration_validates_the_tenant_secret_name(
	validation: DefinitionValidation,
	#[case] name: &str,
) {
	let validation = validation.with_tenant_secrets(true);
	assert!(
		validation
			.validate_in(&tool_with_secret(name), true)
			.is_err()
	);
}
#[rstest]
#[tokio::test]
async fn registration_sends_a_tenant_secret_only_to_a_recorded_host(
	validation: DefinitionValidation,
) {
	let validation = validation.with_tenant_secrets(true);
	let tool = tool_with_secret("search");
	// No such Tenant Secret.
	let mut scope = Scope::default();
	assert!(
		register_definition(&mut scope, &validation, &tool, "aidash://home")
			.await
			.is_err()
	);
	// It exists, but records another host.
	scope
		.secret_hosts
		.insert("search".into(), vec!["other.example".into()]);
	let error = register_definition(&mut scope, &validation, &tool, "aidash://home")
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains("does not record the host"),
		"{error}"
	);
	assert!(scope.entries.is_empty());
	// It records the endpoint's host.
	scope
		.secret_hosts
		.insert("search".into(), vec!["production.example".into()]);
	assert!(
		register_definition(&mut scope, &validation, &tool, "aidash://home")
			.await
			.unwrap()
	);
}

#[rstest]
#[case::tool(crate::test_support::http_tool("aidash://home", "tool", "lookup"))]
#[case::bundle(definition(
	"bundle",
	"bundle",
	json!({"members":[{"registry_deployment":"aidash://home","id":"tool","version":"1.0.0"}]}),
))]
#[tokio::test]
async fn a_definition_of_another_deployment_is_invalid(
	validation: DefinitionValidation,
	#[case] entry: Entry,
) {
	let mut scope = Scope::default();
	let error = register_definition(&mut scope, &validation, &entry, "aidash://elsewhere")
		.await
		.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(message) if message.contains("another Registry Deployment")),
		"{error}"
	);
	assert!(scope.entries.is_empty());
}

#[rstest]
#[tokio::test]
async fn a_personal_only_tool_registers_without_a_shared_row_or_host(
	validation: DefinitionValidation,
) {
	let validation = validation.with_tenant_secrets(true);
	let mut personal = tool_with_secret("search");
	personal.config["transport"]["secret_owner"] = json!("personal");
	// No Tenant Secret named `search`, shared or recorded: hosts are checked against the
	// person's own row at dispatch.
	let mut scope = Scope::default();
	assert!(
		register_definition(&mut scope, &validation, &personal, "aidash://home")
			.await
			.unwrap()
	);
	// The same definition without `personal` still needs the shared row.
	assert!(
		register_definition(
			&mut Scope::default(),
			&validation,
			&tool_with_secret("search"),
			"aidash://home"
		)
		.await
		.is_err()
	);
	// Even a personal-only definition names a well-formed secret.
	let mut bad = tool_with_secret("Not A Name");
	bad.config["transport"]["secret_owner"] = json!("personal");
	assert!(
		register_definition(&mut Scope::default(), &validation, &bad, "aidash://home")
			.await
			.is_err()
	);
	// A shared row that records another host does not matter to a personal-only one.
	let mut scope = Scope::default();
	scope
		.secret_hosts
		.insert("search".into(), vec!["other.example".into()]);
	assert!(
		register_definition(&mut scope, &validation, &personal, "aidash://home")
			.await
			.unwrap()
	);
}

#[rstest]
#[case::remote(false)]
#[case::local(true)]
fn embedding_validation_needs_no_environment_credentials(#[case] local: bool) {
	let validation = DefinitionValidation::new(Arc::new(CoreContracts));
	let embedding = definition(
		"embedding",
		"embedding",
		json!({"provider":"openai_compatible","endpoint":"https://embedding.example.test","model":"text","model_version":"1","dimensions":3}),
	);
	// ADR 0006: embeddings name a Provider Catalog entry or no key at all.
	assert!(validation.validate_in(&embedding, local).is_ok());
}

#[rstest]
#[case::missing(
	0,
	"private documents are unavailable on this node; run the original agent on its owning node"
)]
#[case::changed(1, "private document digest mismatch")]
#[case::original(2, "")]
#[tokio::test]
async fn private_context_requires_the_original_node_content(
	#[case] state: u8,
	#[case] error: &str,
) {
	let documents =
		json!([{"name":"private.pdf","media_type":"application/pdf","text":"private evidence"}]);
	let entry = definition(
		"private",
		"source",
		json!({"schema_version":1,"source":{"adapter":"private_references","digest":aidash_domain::registry::knowledge::digest(&documents)}}),
	);
	let mut scope = Scope {
		documents: match state {
			0 => None,
			1 => Some(json!([])),
			_ => Some(documents.clone()),
		},
		..Default::default()
	};
	let result = personal::load(&mut scope, &entry).await;
	if error.is_empty() {
		assert_eq!(result.unwrap(), documents);
	} else {
		assert_eq!(result.unwrap_err().to_string(), error);
	}
	assert_eq!(scope.trace, ["private_read"]);
}

#[tokio::test]
async fn mixed_on_demand_references_do_not_read_the_excluded_private_store() {
	use aidash_domain::{
		context::source::{PinPolicy, SourceTools},
		registry::bindings::{QualifiedRef, sources::NativeContext},
	};
	let node = "aidash://local";
	let documents =
		json!([{"name":"always.txt","media_type":"text/plain","text":"Always evidence"}]);
	let always = definition(
		"always-references",
		"source",
		json!({"schema_version":1,"source":{"adapter":"private_references","digest":aidash_domain::registry::knowledge::digest(&documents)}}),
	);
	let mut on_demand = always.clone();
	on_demand.id = "on-demand-references".into();
	let mut descriptor: NativeContext = serde_json::from_value(on_demand.config.clone()).unwrap();
	let mut declaration = descriptor.declaration(&QualifiedRef {
		registry_deployment: node.into(),
		id: on_demand.id.clone(),
		version: on_demand.version.clone(),
	});
	declaration.pin = PinPolicy::OnDemand;
	declaration.tools = SourceTools::default();
	descriptor.context_source = Some(declaration);
	on_demand.config = json!(descriptor);
	let mut root = crate::test_support::agent("agent");
	for source in [&always.id, &on_demand.id] {
		root.config["bindings"]
			.as_array_mut()
			.unwrap()
			.push(crate::test_support::binding("source", node, source));
	}
	let snapshot =
		crate::test_support::resolve(node, &root, false, vec![always, on_demand.clone()]);
	let mut scope = Scope {
		documents: Some(documents.clone()),
		denied_documents: BTreeSet::from([on_demand.id.clone()]),
		..Default::default()
	};

	assert_eq!(
		personal::automatic_documents(
			&mut scope,
			&snapshot.bindings,
			&aidash_domain::registry::knowledge::delivery::Budget::from_stable_quota(400_000),
		)
		.await
		.unwrap(),
		documents
	);
	assert_eq!(scope.trace, ["private_read"]);
	assert!(
		matches!(
			personal::load(&mut scope, &on_demand).await,
			Err(Error::ForbiddenBecause(_))
		),
		"the excluded store still rejects a real explicit read"
	);
}

#[rstest]
#[case::accepted(false)]
#[case::changed_private_content(true)]
#[tokio::test]
async fn private_registration_emits_only_after_private_content_is_saved(
	validation: DefinitionValidation,
	#[case] fail_documents: bool,
) {
	let mut scope = Scope {
		fail_documents,
		..Default::default()
	};
	scope.put_builtins("aidash://home");
	scope.put(definition("model", "model", json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"https://example.test","context_window":131072,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}})));
	let entry = definition(
		"",
		"agent",
		json!({"bindings":[],"remove_default":[],"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Use the private evidence"}),
	);
	let draft = personal::validate_input(
		entry,
		vec![
			serde_json::from_value(json!({
				"name": "private.pdf",
				"media_type": "application/pdf",
				"text": "PRIVATE-TEXT",
			}))
			.unwrap(),
		],
	)
	.unwrap();
	let prepared = personal::prepare(&mut scope, &validation, draft, "aidash://home")
		.await
		.unwrap();
	assert!(!json!(prepared.entry).to_string().contains("PRIVATE-TEXT"));
	scope.trace.clear();
	let result = personal::register(
		&mut scope,
		&validation,
		prepared,
		None,
		Uuid::new_v4(),
		"aidash://home",
	)
	.await;
	assert_eq!(result.is_ok(), !fail_documents);
	if fail_documents {
		assert_eq!(result.unwrap_err().to_string(), "private documents changed");
		assert_eq!(scope.events.len(), 0);
		assert_eq!(scope.trace.last().unwrap(), "private_documents");
	} else {
		let _entry = result.unwrap();
		assert_eq!(
			scope.trace[scope.trace.len() - 3..],
			["insert", "private_documents", "registry.registered"]
		);
		assert_eq!(
			scope.events,
			[(
				"registry.registered".into(),
				json!({"id":"assigned","version":"1.0.0","kind":"agent"})
			)]
		);
		assert_eq!(
			scope
				.entries
				.values()
				.find(
					|e| e.kind == "source" && e.config["source"]["adapter"] == "private_references"
				)
				.unwrap()
				.config["source"]["digest"],
			aidash_domain::registry::knowledge::digest(scope.documents.as_ref().unwrap())
		);
	}
}

#[test]
fn run_media_routes_follow_current_evidence_and_model_modalities() {
	let now = chrono::Utc::now();
	let mut model: ModelConfig = serde_json::from_value(json!({
		"provider":"openai_compatible", "model_id":"fixture", "endpoint":"https://example.test",
		"context_window":8192, "provider_max_output_tokens": 1024, "modalities":["text","image","audio"],
		"cost":{}, "media_routes":[
			{"tag":"image", "formats":["image/png"], "source":"test", "verified_at":now - chrono::Duration::hours(1), "expires_at":now + chrono::Duration::hours(1)},
			{"tag":"audio", "formats":["wav"], "source":"test", "verified_at":now - chrono::Duration::hours(1), "expires_at":now + chrono::Duration::hours(1)},
			{"tag":"expired", "formats":["image/jpeg"], "source":"test", "verified_at":now - chrono::Duration::hours(2), "expires_at":now - chrono::Duration::hours(1)}
		]
	})).unwrap();
	assert_eq!(
		model.current_media_input_routes(),
		vec![vec!["image/png"], vec!["audio/wav", "audio/x-wav"],]
	);
	model.modalities = vec!["text".into()];
	assert!(model.current_media_input_routes().is_empty());
}

fn entry() -> Entry {
	serde_json::from_value(json!({"id":"research","version":"1.0.0","kind":"skill","name":{"en":"Research","ja":"調査"},"description":{"en":"Research"},"capabilities":["web.search"],"languages":["ja","en"],"config":{"instructions":"Research carefully"}})).unwrap()
}
#[rstest::fixture]
fn behavior_config(
	#[default(None)] creation: Option<bool>,
	#[default(None)] delegation: Option<bool>,
) -> AgentConfig {
	{
		let mut entry = crate::test_support::agent("fixture");
		let mut removed = vec![];
		if creation == Some(false) {
			removed.push("task_create");
		}
		if delegation == Some(false) {
			removed.push("task_delegate");
		}
		entry.config["remove_default"] = json!(removed);
		serde_json::from_value(entry.config).unwrap()
	}
}
#[rstest::rstest]
#[case(None, None, true, true)]
#[case(Some(true), Some(false), true, false)]
#[case(Some(false), Some(true), false, true)]
#[case(Some(false), Some(false), false, false)]
fn task_assignment_obeys_delegation_independently_of_creation(
	#[case] _creation: Option<bool>,
	#[case] _delegation: Option<bool>,
	#[case] creates: bool,
	#[case] delegates: bool,
	#[with(_creation, _delegation)] behavior_config: AgentConfig,
) {
	assert_eq!(behavior_config.permits_builtin("task_create"), creates);
	assert_eq!(behavior_config.permits_builtin("task_delegate"), delegates);
	assert!(!behavior_config.permits_builtin("task_assign"));
}
#[rstest::rstest]
fn conjunctive_search_and_localization() {
	let mut e = entry();
	validate(&e).unwrap();
	e.config["bindings"] = json!([
		{"kind":"skill","target":{"id":"receipt-check","version":"1.0.0"}},
		{"kind":"tool","target":{"id":"spreadsheet","version":"1.0.0"}}
	]);
	assert!(
		Search {
			capability: Some("web.search".into()),
			language: Some("JA".into()),
			skill: Some("receipt-check".into()),
			..Default::default()
		}
		.matches(&e)
	);
	assert!(
		!Search {
			skill: Some("spreadsheet".into()),
			..Default::default()
		}
		.matches(&e)
	);
	assert!(
		!Search {
			capability: Some("web.search".into()),
			language: Some("fr".into()),
			..Default::default()
		}
		.matches(&e)
	);
	assert!(
		Search {
			query: Some("調査".into()),
			..Default::default()
		}
		.matches(&e)
	);
}
#[rstest::rstest]
fn bundled_skill_files_have_bounded_safe_paths_and_are_listed_on_demand() {
	let mut e = entry();
	e.config = json!({"instructions":"Read the guide when relevant","files":[{"path":"references/guide.md","content":"Evidence"}]});
	validate(&e).unwrap();
	assert!(
		skill_instructions(&e)
			.unwrap()
			.contains("references/guide.md")
	);
	assert!(!skill_instructions(&e).unwrap().contains("Evidence"));
	e.config["files"] = json!([{"path":"assets/logo.png","content":"AAEC","encoding":"base64"}]);
	validate(&e).unwrap();
	assert!(
		skill_instructions(&e)
			.unwrap()
			.contains("binary, base64 encoded")
	);
	e.config["files"][0]["content"] = json!("not base64");
	assert!(validate(&e).is_err());
	e.config["files"][0]["content"] = json!("AAEC");
	e.config["files"][0]["encoding"] = json!("unknown");
	assert!(validate(&e).is_err());
	e.config["files"] = json!([{"path":"references/guide.md","content":"Evidence"}]);
	for path in [
		"../secret",
		"/absolute",
		"references/../secret",
		"references\\secret",
		"references/.hidden",
	] {
		e.config["files"][0]["path"] = json!(path);
		assert!(validate(&e).is_err(), "{path}");
	}
}
#[rstest::rstest]
fn skills_only_agents_do_not_need_custom_prompts() {
	let mut e = entry();
	e.kind = "agent".into();
	e.config = json!({"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"bindings":[crate::test_support::binding("skill","aidash://home","research")],"remove_default":[]});
	assert!(validate(&e).is_err());
	e.config["bindings"][0]["exposure"] = json!("eager");
	assert!(validate(&e).is_ok());
	e.config["bindings"] = json!([]);
	assert!(validate(&e).is_err());
	e.config["instructions"] = json!("Legacy instructions");
	assert!(validate(&e).is_ok());
}
#[rstest::rstest]
fn rejects_invalid_metadata() {
	let mut e = entry();
	e.version = "latest".into();
	assert!(validate(&e).is_err());
	e.version = "1.0.0".into();
	e.id = "../../escape".into();
	assert!(validate(&e).is_err());
}
#[rstest::rstest]
fn unknown_search_requirements_are_rejected() {
	for value in [
		json!({"capabilty":"web.search"}),
		json!({"capabilities":["web.search"]}),
	] {
		assert!(serde_json::from_value::<Search>(value).is_err());
	}
}

#[rstest::rstest]
fn installation_overrides_cannot_clear_a_personal_agent_knowledge_digest() {
	let mut config = json!({"knowledge_digest":"immutable-digest"});
	assert!(overlay_config(&mut config, &json!({"knowledge_digest":null})).is_err());
	assert_eq!(config["knowledge_digest"], "immutable-digest");
	assert!(overlay_config(&mut config, &json!({"display_name":"Local name"})).is_ok());
	assert_eq!(config["display_name"], "Local name");
}

#[rstest]
#[tokio::test]
async fn dashboard_keyless_model_registration_uses_the_openai_compatible_contract(
	validation: DefinitionValidation,
) {
	// The browser's wire test checks these public required fields independently.
	let config: Value =
		serde_json::from_str(include_str!("tests/fixtures/keyless-dashboard-model.json")).unwrap();
	let input = definition("", "model", config.clone());
	let mut scope = Scope::default();
	let accepted = register(
		&mut scope,
		&validation,
		input.clone(),
		None,
		true,
		"aidash://home",
	)
	.await
	.unwrap();
	assert_eq!(
		scope.entries[&identity(&accepted.id, &accepted.version)].config,
		config
	);

	// A Keyless endpoint says so in `provider`: neither `openai` nor an
	// OpenRouter route without its Provider Credential is accepted (#1169).
	for (provider, reason) in [
		(
			"openai",
			"model requires openrouter with provider_credential",
		),
		("openrouter", "requires provider_credential"),
	] {
		let mut wrong_adapter = input.clone();
		wrong_adapter.config["provider"] = json!(provider);
		let mut refused = Scope::default();
		let error = register(
			&mut refused,
			&validation,
			wrong_adapter,
			None,
			true,
			"aidash://home",
		)
		.await
		.unwrap_err();
		assert!(error.to_string().contains(reason), "{error}");
		assert!(refused.entries.is_empty());
		assert!(refused.events.is_empty());
	}
}

/// A Keyless definition says so in `provider` (#1169): `openai_compatible`
/// names no grant, `openrouter` needs its Provider Credential, and a Keyless
/// model declares no explicit prompt caching.
#[rstest]
#[case::keyless_model("model", json!({"provider":"openai_compatible"}), None)]
#[case::keyless_model_named_openrouter("model", json!({"provider":"openrouter"}), Some("requires provider_credential"))]
#[case::keyless_model_with_credential("model", json!({"provider":"openai_compatible","provider_credential":"openrouter"}), Some("names neither"))]
#[case::keyless_model_with_plan("model", json!({"provider":"openai_compatible","plan_connection":"chatgpt"}), Some("names neither"))]
#[case::keyless_model_explicit_cache("model", json!({"provider":"openai_compatible","model_id":"anthropic/claude-fixture","cache_mode":"explicit"}), Some("explicit prompt caching"))]
#[case::keyless_embedding("embedding", json!({"provider":"openai_compatible"}), None)]
#[case::older_keyless_embedding_name("embedding", json!({"provider":"openai"}), Some("invalid embedding provider"))]
#[case::keyless_embedding_named_openrouter("embedding", json!({"provider":"openrouter"}), Some("requires provider_credential"))]
#[case::keyless_embedding_with_credential("embedding", json!({"provider":"openai_compatible","provider_credential":"openrouter"}), Some("names neither"))]
fn keyless_definitions_name_openai_compatible(
	#[case] kind: &str,
	#[case] changes: Value,
	#[case] refusal: Option<&str>,
) {
	let mut config = if kind == "model" {
		json!({"model_id":"vendor/model","endpoint":"https://model.example.test/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}})
	} else {
		json!({"endpoint":"https://embedding.example.test/v1","model":"vendor/model","model_version":"1","dimensions":3})
	};
	for (key, value) in changes.as_object().unwrap() {
		config[key] = value.clone();
	}
	let entry = definition(kind, kind, config);
	let validation = validation()
		.with_provider_credentials(true)
		.with_plan_connections(true);
	for local in [false, true] {
		let result = validation.validate_in(&entry, local);
		match refusal {
			None => result.unwrap(),
			Some(reason) => {
				let error = result.unwrap_err().to_string();
				assert!(error.contains(reason), "{error}");
			}
		}
	}
}

#[rstest]
#[case("model")]
#[case("embedding")]
fn provider_credential_definition_sources_are_portable_and_fail_closed_without_store(
	#[case] kind: &str,
) {
	let config = if kind == "model" {
		json!({"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}})
	} else {
		json!({"provider":"openrouter","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","model":"vendor/model","model_version":"1","dimensions":3})
	};
	let entry = definition(kind, kind, config);
	for local in [false, true] {
		assert!(
			validation()
				.validate_in(&entry, local)
				.unwrap_err()
				.to_string()
				.contains("Store is not configured")
		);
		let configured = validation().with_provider_credentials(true);
		configured.validate_in(&entry, local).unwrap();
		for invalid in [
			json!(Uuid::now_v7()),
			json!(format!("credential:{}", Uuid::now_v7())),
			json!("openai"),
			json!({"id":Uuid::now_v7()}),
		] {
			let mut changed = entry.clone();
			changed.config["provider_credential"] = invalid;
			assert!(configured.validate_in(&changed, local).is_err());
		}
		let mut changed = entry.clone();
		changed.config["credential_env"] = json!("AIDASH_SECRET_FALLBACK");
		assert!(configured.validate_in(&changed, local).is_err());
		changed = entry.clone();
		changed.config["endpoint"] = json!("https://attacker.test/api/v1");
		assert!(configured.validate_in(&changed, local).is_err());
	}
}

#[tokio::test]
async fn byok_timeout_is_validated_on_registration_import_and_consumption() {
	let validator = validation().with_provider_credentials(true);
	let mut entry = definition(
		"byok-timeout",
		"model",
		json!({"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
	);
	for timeout in [json!(null), json!(1), json!(3600)] {
		entry.config["request_timeout_secs"] = timeout;
		validator.validate_in(&entry, true).unwrap();
		validator.validate_in(&entry, false).unwrap();
	}
	for timeout in [3601_u32, u32::MAX] {
		entry.config["request_timeout_secs"] = json!(timeout);
		for local in [true, false] {
			assert!(
				validator
					.validate_in(&entry, local)
					.unwrap_err()
					.to_string()
					.contains("at most 3600")
			);
		}
		let mut scope = Scope::default();
		assert!(
			register_definition(&mut scope, &validator, &entry, "aidash://home")
				.await
				.is_err()
		);
		assert!(scope.trace.is_empty());
		assert!(scope.events.is_empty());
		assert!(scope.trace.is_empty());
	}
	// Keyless configurations keep their existing deadline range.
	entry
		.config
		.as_object_mut()
		.unwrap()
		.remove("provider_credential");
	entry.config["provider"] = json!("openai_compatible");
	validator.validate_in(&entry, true).unwrap();
}

#[rstest]
#[case("model", "model_id")]
#[case("embedding", "model")]
#[tokio::test]
async fn byok_model_scope_is_validated_before_registration_and_model_import(
	#[case] kind: &str,
	#[case] model_key: &str,
) {
	let validator = validation().with_provider_credentials(true);
	let config = if kind == "model" {
		json!({"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}})
	} else {
		json!({"provider":"openrouter","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","model":"vendor/model","model_version":"1","dimensions":3})
	};
	let mut entry = definition("byok-model-scope", kind, config);
	entry.config[model_key] = json!("m".repeat(256));
	for local in [true, false] {
		validator.validate_in(&entry, local).unwrap();
	}
	for invalid in [
		"m".repeat(257),
		"vendor/../model".into(),
		"vendor//model".into(),
	] {
		entry.config[model_key] = json!(invalid);
		for local in [true, false] {
			assert!(
				validator
					.validate_in(&entry, local)
					.unwrap_err()
					.to_string()
					.contains("at most 256")
			);
		}
		let mut scope = Scope::default();
		assert!(
			register_definition(&mut scope, &validator, &entry, "aidash://home")
				.await
				.is_err()
		);
		assert!(scope.trace.is_empty());
		assert!(scope.events.is_empty());
	}
	// Keyless definitions retain their prior model-ID contract.
	entry
		.config
		.as_object_mut()
		.unwrap()
		.remove("provider_credential");
	entry.config["provider"] = json!("openai_compatible");
	validator.validate_in(&entry, true).unwrap();
}

#[tokio::test]
async fn plan_models_need_enabled_plan_connections_and_plan_usage_limits() {
	let entry = definition(
		"chatgpt-model",
		"model",
		json!({"provider":"chatgpt","model_id":"gpt-fixture","endpoint":"https://api.openai.com/v1","plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":16384,"modalities":["text","image"],"cost":{}}),
	);
	for local in [false, true] {
		assert!(
			validation()
				.with_provider_credentials(true)
				.validate_in(&entry, local)
				.unwrap_err()
				.to_string()
				.contains("PostgreSQL Secret Store")
		);
		let enabled = validation().with_plan_connections(true);
		enabled.validate_in(&entry, local).unwrap();
		for (field, value) in [
			// ADR 0007: no Provider Credential serves the plan entry.
			("provider_credential", json!("openrouter")),
			("provider_credential", json!("chatgpt")),
			("plan_connection", json!("openrouter")),
			("provider", json!("openrouter")),
			("endpoint", json!("https://api.openai.com/v1/")),
			("endpoint", json!("https://attacker.test/v1")),
			("streaming", json!(false)),
			("modalities", json!(["text", "audio"])),
			("cache_mode", json!("explicit")),
			("model_id", json!("gpt/../fixture")),
		] {
			let mut changed = entry.clone();
			changed.config[field] = value;
			assert!(enabled.validate_in(&changed, local).is_err(), "{field}");
		}
	}
	// An OpenRouter route cannot name the plan entry either.
	let openrouter = definition(
		"openrouter-plan",
		"model",
		json!({"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1","plan_connection":"chatgpt","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
	);
	assert!(
		validation()
			.with_plan_connections(true)
			.with_provider_credentials(true)
			.validate_in(&openrouter, true)
			.is_err()
	);
}

#[rstest]
#[case::omitted(None)]
#[case::chat(Some("chat"))]
#[case::responses(Some("responses"))]
fn openrouter_models_may_declare_their_wire_api(#[case] wire_api: Option<&str>) {
	let mut config = json!({
		"provider":"openrouter","model_id":"vendor/model",
		"endpoint":"https://openrouter.ai/api/v1",
		"provider_credential":"openrouter","context_window":32768,
		"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}
	});
	if let Some(wire_api) = wire_api {
		config["wire_api"] = json!(wire_api);
	}
	let entry = definition("wire-api", "model", config);
	let configured = validation().with_provider_credentials(true);
	configured.validate_in(&entry, true).unwrap();
	configured.validate_in(&entry, false).unwrap();
}

#[rstest]
#[case::keyless(
	json!({"provider":"openai_compatible","model_id":"vendor/model","endpoint":"https://example.test","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
	"wire_api"
)]
#[case::plan(
	json!({"provider":"chatgpt","model_id":"gpt-fixture","endpoint":"https://api.openai.com/v1","plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":16384,"modalities":["text"],"cost":{}}),
	"Plan Connection"
)]
fn wire_api_is_refused_without_a_provider_credential(
	#[case] mut config: Value,
	#[case] expected: &str,
) {
	for wire_api in ["chat", "responses"] {
		config["wire_api"] = json!(wire_api);
		let entry = definition("wire-api-impossible", "model", config.clone());
		let error = validation()
			.with_provider_credentials(true)
			.with_plan_connections(true)
			.validate_in(&entry, true)
			.unwrap_err();
		assert!(error.to_string().contains(expected), "{error}");
	}
}

#[rstest]
#[case("node")]
#[case("cluster")]
#[case("memory")]
#[case("reranker")]
#[case("tokenizer")]
#[case("decider")]
fn retired_registry_kinds_are_refused(#[case] kind: &str) {
	let mut entry = entry();
	entry.kind = kind.into();
	let error = validation().validate_in(&entry, true).unwrap_err();
	assert!(
		error
			.to_string()
			.contains(&format!("unsupported Registry kind {kind}"))
	);
}

#[tokio::test]
async fn stored_texts_are_read_only_when_the_set_could_be_sent_whole() {
	use aidash_domain::registry::knowledge::{self, delivery::Budget};
	let documents: Vec<aidash_domain::registry::ReferenceDocument> =
		serde_json::from_value(json!([{"name":"a.txt","media_type":"text/plain","text":"Alpha"}]))
			.unwrap();
	let (canonical, _) = knowledge::canonical_documents(&documents).unwrap();
	let canonical = serde_json::to_value(canonical).unwrap();
	assert!(!canonical.to_string().contains("Alpha"));
	let source = definition(
		"references",
		"source",
		json!({"schema_version":1,"source":{"adapter":"private_references","digest":knowledge::digest(&canonical)}}),
	);
	let mut scope = Scope {
		documents: Some(canonical),
		texts: vec![(0, "Alpha".into())],
		..Default::default()
	};
	let sources = [source];
	// Small enough: the documents are sent exactly as before #624.
	assert_eq!(
		personal::deliver(&mut scope, &sources, &Budget::from_stable_quota(400_000))
			.await
			.unwrap(),
		knowledge::visible_documents(&documents).unwrap()
	);
	// Too large: only the table of contents, and the stored text is never read.
	scope.texts = vec![(0, "Tampered".into())];
	let contents = personal::deliver(
		&mut scope,
		&sources,
		&Budget {
			full_below: 3,
			contents: 10_000,
		},
	)
	.await
	.unwrap();
	assert!(
		contents["table_of_contents"][0]
			.as_str()
			.unwrap()
			.contains("| a.txt |")
	);
	// A stored text that no longer matches its record never reaches a request.
	assert!(matches!(
		personal::deliver(&mut scope, &sources, &Budget::from_stable_quota(400_000)).await,
		Err(Error::Conflict(_))
	));
}

#[rstest]
#[case::chatgpt(json!({"provider":"chatgpt","model_id":"gpt-fixture","endpoint":"https://api.openai.com/v1","plan_connection":"chatgpt","context_window":272_000,"provider_max_output_tokens":128_000,"modalities":["text"],"cost":{}}))]
#[case::openrouter(json!({"provider":"openrouter","model_id":"openai/gpt-5.4","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","context_window":272_000,"provider_max_output_tokens":128_000,"modalities":["text"],"cost":{}}))]
#[case::keyless(json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"https://example.test/v1","context_window":272_000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))]
fn registry_validates_compaction_threshold_across_all_model_providers(#[case] base: Value) {
	let validator = validation()
		.with_provider_credentials(true)
		.with_plan_connections(true);
	for threshold in [
		None,
		Some(Value::Null),
		Some(json!("maximum")),
		Some(json!(1)),
		Some(json!(272_000)),
	] {
		let mut entry = definition("compaction-ok", "model", base.clone());
		if let Some(value) = threshold {
			entry.config["compaction_threshold"] = value;
		}
		validator.validate_in(&entry, true).unwrap();
		validator.validate_in(&entry, false).unwrap();
	}
	for invalid in [json!(0), json!(272_001), json!("automatic"), json!(-1)] {
		let mut entry = definition("compaction-bad", "model", base.clone());
		entry.config["compaction_threshold"] = invalid;
		assert!(validator.validate_in(&entry, true).is_err());
		assert!(validator.validate_in(&entry, false).is_err());
	}
}
