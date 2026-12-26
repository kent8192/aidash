use super::*;
use crate::ports::marketplace::{DefinitionScope, DistributionScope};
use crate::ports::registry::CoreToolCatalog;
use aidash_domain::ForbiddenReason;
use aidash_domain::marketplace::definitions::content;
use aidash_domain::policy::Resource;
use aidash_domain::registry::Entry;
use async_trait::async_trait;
use rstest::rstest;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};

struct CoreContracts;
impl CoreToolCatalog for CoreContracts {
	fn specifications(
		&self,
		_: &aidash_domain::capabilities::CoreCapabilities,
	) -> BTreeMap<String, aidash_domain::provider::ToolSpec> {
		BTreeMap::new()
	}
}
pub(crate) fn validation() -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(CoreContracts))
}
pub(crate) fn entry(id: &str) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":"skill","name":{"en":id},"description":{"en":"Fixture"},"config":{"instructions":"Frozen instructions"}})).unwrap()
}

#[derive(Default)]
pub(crate) struct Fixture {
	pub(crate) entries: BTreeMap<String, Entry>,
	pub(crate) versions: BTreeMap<String, Version>,
	pub(crate) audiences: BTreeMap<String, Audience>,
	pub(crate) grants: BTreeMap<String, Audience>,
	pub(crate) revisions: BTreeMap<String, Revision>,
	pub(crate) installations: BTreeMap<String, Installation>,
	pub(crate) documents: BTreeMap<String, Value>,
	pub(crate) requests: BTreeMap<(String, Uuid), Replay>,
	pub(crate) copies: BTreeSet<ConsentEdge>,
	pub(crate) provenance: BTreeMap<String, BTreeSet<ConsentEdge>>,
	pub(crate) allocation: u128,
	pub(crate) revision_only: bool,
	pub(crate) calls: Vec<String>,
	pub(crate) authority: Vec<(String, i64)>,
	pub(crate) denied: Option<String>,
	pub(crate) hidden: BTreeSet<String>,
	pub(crate) source_refs: Vec<EntityRef>,
	pub(crate) source_pages: Vec<(usize, u64)>,
	/// The hosts of the installing Tenant's Tenant Secrets, by name.
	pub(crate) secret_hosts: BTreeMap<String, Vec<String>>,
	/// The Node a thread event's check stopped at, when `denied` is
	/// `thread_event_silent` (#770).
	pub(crate) silence: Option<String>,
}
impl Fixture {
	fn new() -> Self {
		Self {
			entries: BTreeMap::from([("source".into(), entry("source"))]),
			..Default::default()
		}
	}
	pub(crate) fn record(&mut self, action: &str) -> Result<()> {
		self.calls.push(action.into());
		if self.denied.as_deref() == Some(action) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	fn resource(&self, kind: &str, id: &str) -> Resource {
		Resource {
			tenant: "owner".into(),
			kind: kind.into(),
			id: id.into(),
			attributes: json!({}),
		}
	}
}
#[async_trait]
impl DefinitionScope for Fixture {
	fn tenant(&self) -> &str {
		"owner"
	}
	async fn raw(&mut self, reference: &EntityRef) -> Result<Entry> {
		self.record("raw")?;
		self.entries
			.get(&reference.id)
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn installation(&mut self, id: &str) -> Result<Option<Installation>> {
		Ok(self.installations.get(id).cloned())
	}
	async fn revision(&mut self, id: &str, revision: i64) -> Result<Revision> {
		self.revisions
			.get(&format!("{id}:{revision}"))
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn require_installation_read(&mut self, _: &Installation, _: i64) -> Result<()> {
		self.record("installation.read")
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		self.record(action)?;
		if self.hidden.contains(&reference.id) {
			return Err(Error::NotFound(reference.id.clone()));
		}
		self.entries
			.values()
			.find(|entry| entry.id == reference.id && entry.version == reference.version)
			.cloned()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn require_export(&mut self, _: &Entry) -> Result<()> {
		self.record("registry.export")
	}
	async fn matching_publication(
		&mut self,
		reference: &EntityRef,
		source_content: &str,
	) -> Result<Option<Version>> {
		// A locally published exact dependency supplies a disclosure path, as
		// the port promises: owner, source reference and content must all agree.
		Ok(self
			.versions
			.values()
			.find(|version| {
				version.owner_tenant == self.tenant()
					&& version.source == *reference
					&& manifest(version)
						.is_ok_and(|package| content(&package.entity) == source_content)
			})
			.cloned())
	}
	async fn newest_version(&mut self, id: &str, kind: &str) -> Result<Option<String>> {
		Ok(self
			.entries
			.get(id)
			.filter(|entry| entry.kind == kind)
			.map(|entry| entry.version.clone()))
	}
	async fn require_reference_read(&mut self, _: Uuid) -> Result<()> {
		self.record("reference.read")
	}
	async fn tenant_secret_hosts(&mut self, name: &str) -> Result<Option<Vec<String>>> {
		Ok(self.secret_hosts.get(name).cloned())
	}
}
#[async_trait]
impl DistributionScope for Fixture {
	async fn version(&mut self, key: &str) -> Result<Option<Version>> {
		self.record("version")?;
		Ok(self.versions.get(key).cloned())
	}
	async fn audience(&mut self, key: &str) -> Result<Option<Audience>> {
		Ok(self.audiences.get(key).cloned())
	}
	async fn consent(&mut self, key: &str) -> Result<Option<Audience>> {
		Ok(self.grants.get(key).cloned())
	}
	fn authority(&mut self, name: String, revision: i64) {
		self.authority.push((name, revision));
	}
	fn operation(&mut self, name: &str, _: Value, _: Option<Uuid>) {
		self.calls.push(format!("operation:{name}"));
	}
	fn package_resource(&self, version: &Version) -> Resource {
		self.resource("package", &version.key)
	}
	fn registry_resource(&self, kind: &str, id: &str) -> Resource {
		self.resource("registry", &format!("{kind}/{id}"))
	}
	fn installation_resource(
		&self,
		installation: &Installation,
		revision: Option<i64>,
	) -> Resource {
		Resource {
			attributes: json!({"revision":revision}),
			..self.resource("installation", &installation.id)
		}
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		if action == "marketplace.browse" && self.hidden.contains(&resource.id) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		if self.revision_only && resource.attributes["revision"].is_null() {
			self.calls.push(action.into());
			return Ok(());
		}
		self.record(action)
	}
	async fn decide(&mut self, _: &Resource, action: &str) -> Result<bool> {
		self.record(action)?;
		Ok(true)
	}
}

#[async_trait]
impl InstallationRead for Fixture {
	async fn installation_lease(&mut self) -> Result<()> {
		self.record("installation_lease")
	}
	async fn selected_installation(&mut self, id: &str) -> Result<Option<Installation>> {
		self.record("selected_installation")?;
		Ok(self.installations.get(id).cloned())
	}
	fn audit_installation(&mut self, _: Value) {
		self.calls.push("audit_installation".into());
	}
	async fn approved(&mut self, _: &str, _: &EntityRef) -> Result<bool> {
		Ok(false)
	}
}
#[async_trait]
impl crate::ports::registry::PrivateKnowledgeRead for Fixture {
	async fn documents(&mut self, entry: &Entry) -> Result<Option<Value>> {
		self.record("documents")?;
		Ok(self.documents.get(&entry.id).cloned())
	}
}
#[async_trait]
impl StagingScope for Fixture {
	fn actor(&self) -> &str {
		"publisher"
	}
	fn allocate_entry_id(&mut self) -> Uuid {
		let id = Uuid::from_u128(self.allocation);
		self.allocation += 1;
		id
	}
	async fn persist_revision(
		&mut self,
		install: &Installation,
		revision: &Revision,
	) -> Result<()> {
		self.record("persist_revision")?;
		self.installations
			.insert(install.id.clone(), install.clone());
		self.entries
			.insert(revision.entry.id.clone(), revision.entry.clone());
		self.revisions.insert(
			format!("{}:{}", install.id, revision.revision),
			revision.clone(),
		);
		Ok(())
	}
	async fn insert_documents(&mut self, entry: &Entry, documents: Value) -> Result<()> {
		self.record("insert_documents")?;
		self.documents.insert(entry.id.clone(), documents);
		Ok(())
	}
	async fn copy_texts(&mut self, _: &Entry, _: &Entry) -> Result<()> {
		self.record("copy_texts")
	}

	async fn save_provenance(
		&mut self,
		entry: &Entry,
		provenance: &BTreeSet<ConsentEdge>,
	) -> Result<()> {
		self.record("save_provenance")?;
		self.provenance.insert(entry.id.clone(), provenance.clone());
		Ok(())
	}
	async fn copy_provenance(&mut self, _: &Entry, _: &str) -> Result<BTreeSet<ConsentEdge>> {
		self.record("copy_provenance")?;
		Ok(self.copies.clone())
	}
	async fn save_copy_provenance(
		&mut self,
		_: &Entry,
		_: &str,
		provenance: &BTreeSet<ConsentEdge>,
	) -> Result<()> {
		self.record("save_copy_provenance")?;
		self.copies = provenance.clone();
		Ok(())
	}
	async fn installed_event(&mut self, _: Value) -> Result<()> {
		self.record("event:marketplace.installed")
	}
}
#[async_trait]
impl InstallationScope for Fixture {
	async fn installation_replay(
		&mut self,
		operation: &str,
		request: Uuid,
	) -> Result<Option<Replay>> {
		Ok(self.requests.get(&(operation.into(), request)).cloned())
	}
	async fn remember_installation(
		&mut self,
		operation: &str,
		request: Uuid,
		fingerprint: String,
		result: Value,
	) -> Result<()> {
		self.record("remember_installation")?;
		self.requests.insert(
			(operation.into(), request),
			Replay {
				fingerprint,
				result,
			},
		);
		Ok(())
	}
}
pub(crate) fn published() -> Fixture {
	published_entity(entry("source"))
}
/// `entity`, whose id is `source`, published as the package `package`.
fn published_entity(entity: Entry) -> Fixture {
	let mut scope = Fixture::new();
	scope.entries.insert("source".into(), entity.clone());
	let package = aidash_domain::registry::Package {
		entity: entity.clone(),
		author: "Fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	};
	let manifest_source = serde_json::to_string(&package).unwrap();
	use sha2::{Digest, Sha256};
	let version = Version {
		key: "package".into(),
		repository: "node".into(),
		owner_tenant: "owner".into(),
		package_id: "package".into(),
		version: entity.version.clone(),
		kind: entity.kind.clone(),
		publisher: "publisher".into(),
		source: reference(&entity),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	};
	scope.audiences.insert(
		version.key.clone(),
		aidash_domain::marketplace::publication::initial_audience(&version),
	);
	scope.versions.insert(version.key.clone(), version);
	scope
}
pub(crate) fn input(scope: &Fixture) -> InstallCommand {
	InstallCommand {
		digest: scope.versions["package"].digest.clone(),
		config: json!({}),
		bindings: vec![],
		secrets: Default::default(),
		idempotency_key: Uuid::nil(),
	}
}

#[rstest]
#[tokio::test]
async fn installation_stays_pending_and_a_retry_reuses_the_same_revision() {
	// Arrange
	let mut scope = published();
	let input = input(&scope);
	// Act
	let installed = install(&mut scope, &validation(), "package", &input, "node")
		.await
		.unwrap();
	scope.calls.clear();
	let retry = install(&mut scope, &validation(), "package", &input, "node")
		.await
		.unwrap();
	// Assert
	assert_eq!(installed.entry, retry.entry);
	assert_eq!(installed.digest, retry.digest);
	assert_eq!(retry.installation.latest_revision, 1);
	assert_eq!(retry.installation.active_revision, None);
	assert!(!retry.approved);
	assert_eq!(scope.allocation, 1);
	assert!(
		!scope
			.calls
			.iter()
			.any(|c| c == "persist_revision" || c == "event:marketplace.installed")
	);
	assert!(scope.calls.iter().any(|c| c == "marketplace.install"));
	assert!(scope.calls.iter().any(|c| c == "installation.read"));
}
#[rstest]
#[tokio::test]
async fn unchanged_configuration_with_an_older_revision_does_not_create_new_pending_work() {
	// Arrange
	let mut scope = published();
	let initial_input = input(&scope);
	let installed = install(&mut scope, &validation(), "package", &initial_input, "node")
		.await
		.unwrap();
	let changed = ConfigureCommand {
		expected_revision: 1,
		config: json!({"instructions":"Changed instructions"}),
		bindings: vec![],
		secrets: Default::default(),
		idempotency_key: Uuid::from_u128(1),
	};
	let second = configure(
		&mut scope,
		&validation(),
		&installed.installation.id,
		&changed,
		"node",
	)
	.await
	.unwrap();
	scope.calls.clear();
	let mut retry = changed;
	retry.idempotency_key = Uuid::from_u128(2);
	// Act
	let unchanged = configure(
		&mut scope,
		&validation(),
		&installed.installation.id,
		&retry,
		"node",
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(second.revision, 2);
	assert_eq!(unchanged.revision, 2);
	assert_eq!(unchanged.entry, second.entry);
	assert_eq!(scope.allocation, 2);
	assert!(
		!scope
			.calls
			.iter()
			.any(|c| c == "persist_revision" || c == "event:marketplace.installed")
	);
	assert_eq!(unchanged.installation.active_revision, None);
}
/// A revision staged before the registration defaults omits what they fill. A
/// retry must neither conflict with it nor stage a second one; only a real
/// change does, and that one pins the current defaults (ADR 0249).
#[tokio::test]
async fn a_revision_staged_without_the_defaults_survives_an_unchanged_retry() {
	// Arrange
	let mut model = entry("source");
	model.kind = "model".into();
	model.config = json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"anthropic/claude-haiku-5.5","endpoint":"https://openrouter.ai/api/v1","context_window":200_000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}});
	let mut scope = published_entity(model);
	let validation = validation().with_provider_credentials(true);
	let mut request = input(&scope);
	let installed = install(&mut scope, &validation, "package", &request, "node")
		.await
		.unwrap();
	assert_eq!(installed.entry.config["wire_api"], "responses");
	assert_eq!(installed.entry.config["cache_mode"], "explicit");
	let id = installed.installation.id;
	let older = scope.revisions.get_mut(&format!("{id}:1")).unwrap();
	for field in ["wire_api", "cache_mode"] {
		older.entry.config.as_object_mut().unwrap().remove(field);
	}
	let older = older.entry.clone();
	// Act
	request.idempotency_key = Uuid::from_u128(1);
	let retried = install(&mut scope, &validation, "package", &request, "node")
		.await
		.unwrap();
	let mut change = ConfigureCommand {
		expected_revision: 1,
		config: json!({}),
		bindings: vec![],
		secrets: Default::default(),
		idempotency_key: Uuid::from_u128(2),
	};
	let unchanged = configure(&mut scope, &validation, &id, &change, "node")
		.await
		.unwrap();
	change.config = json!({"context_window":100_000,"wire_api":null});
	change.idempotency_key = Uuid::from_u128(3);
	let changed = configure(&mut scope, &validation, &id, &change, "node")
		.await
		.unwrap();
	// Assert
	assert_eq!((retried.revision, &retried.entry), (1, &older));
	assert_eq!((unchanged.revision, &unchanged.entry), (1, &older));
	assert_eq!(changed.revision, 2);
	assert_eq!(changed.entry.config["wire_api"], "responses");
	assert_eq!(changed.entry.config["cache_mode"], "explicit");
}
#[rstest]
#[tokio::test]
async fn revoked_revision_hides_the_diagnostic_for_a_changed_replay_input() {
	// Arrange
	let mut scope = published();
	let mut input = input(&scope);
	install(&mut scope, &validation(), "package", &input, "node")
		.await
		.unwrap();
	input.config = json!({"instructions":"Changed input"});
	scope.denied = Some("installation.read".into());
	scope.revision_only = true;
	scope.calls.clear();
	// Act
	let result = install(&mut scope, &validation(), "package", &input, "node").await;
	// Assert
	assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	assert_eq!(scope.allocation, 1);
	assert!(
		!scope
			.calls
			.iter()
			.any(|c| c == "persist_revision" || c == "event:marketplace.installed")
	);
}
#[rstest]
#[case::matching(true)]
#[case::tampered(false)]
#[tokio::test]
async fn private_document_copy_precedes_provenance_and_requires_the_frozen_digest(
	#[case] matching: bool,
) {
	// Arrange
	let mut scope = published();
	let mut source = scope.versions["package"].clone();
	let documents = json!([{"name":"Private text","media_type":"text/plain","text":"Retained immutable reference"}]);
	scope.documents.insert("source".into(), documents.clone());
	let mut agent = entry("source");
	agent.kind = "source".into();
	agent.config = json!({"schema_version":1,"source":{"adapter":"private_references","digest":aidash_domain::registry::knowledge::digest(&documents)}});
	let mut package = manifest(&source).unwrap();
	package.entity = agent.clone();
	source.kind = "source".into();
	source.manifest_source = serde_json::to_string(&package).unwrap();
	use sha2::{Digest, Sha256};
	source.digest = format!(
		"sha256:{:x}",
		Sha256::digest(source.manifest_source.as_bytes())
	);
	if !matching {
		agent.config["source"]["digest"] = json!("0".repeat(64));
	}
	let installation = prospective("owner", "package");
	// Act
	let result = stage(
		&mut scope,
		&validation(),
		installation,
		&source,
		json!({}),
		(agent, vec![], vec![]),
	)
	.await;
	// Assert
	if matching {
		assert_eq!(result.unwrap(), 1);
		assert_eq!(
			scope.calls,
			vec![
				"documents",
				"persist_revision",
				"insert_documents",
				"save_provenance",
				"copy_provenance",
				"save_copy_provenance",
				"event:marketplace.installed"
			]
		);
		assert_eq!(
			scope.documents["mkt-00000000000000000000000000000000"],
			documents
		);
		assert_eq!(
			scope.provenance["mkt-00000000000000000000000000000000"].len(),
			2
		);
	} else {
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
		assert_eq!(scope.calls, vec!["documents"]);
		assert!(scope.provenance.is_empty());
	}
}

#[tokio::test]
async fn installation_refuses_to_transfer_private_reference_images() {
	let mut scope = published();
	let mut source = scope.versions["package"].clone();
	let documents =
		json!([{"name":"private.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	scope.documents.insert("source".into(), documents.clone());
	let mut private_source = entry("source");
	private_source.kind = "source".into();
	private_source.config = json!({"schema_version":1,"source":{"adapter":"private_references","digest":aidash_domain::registry::knowledge::digest(&documents)}});
	let mut package = manifest(&source).unwrap();
	package.entity = private_source.clone();
	source.kind = "source".into();
	source.manifest_source = serde_json::to_string(&package).unwrap();
	use sha2::{Digest, Sha256};
	source.digest = format!(
		"sha256:{:x}",
		Sha256::digest(source.manifest_source.as_bytes())
	);
	let error = stage(
		&mut scope,
		&validation(),
		prospective("owner", "package"),
		&source,
		json!({}),
		(private_source, vec![], vec![]),
	)
	.await
	.unwrap_err();
	assert!(error.to_string().contains("private reference images"));
	assert!(
		!scope
			.calls
			.iter()
			.any(|call| call == "persist_revision" || call == "insert_documents")
	);
}
#[rstest]
#[tokio::test]
async fn deterministic_staging_retains_source_version_and_current_active_pointer() {
	// Arrange
	let scope = published();
	let mut installation = prospective("owner", "package");
	installation.latest_revision = 4;
	installation.active_revision = Some(3);
	installation.activation_revision = 9;
	let source = &scope.versions["package"];
	let mut entity = entry("source");
	entity.version = "9.8.7".into();
	// Act
	let staged = stage_revision(
		installation,
		source,
		json!({"local":true}),
		(entity, vec![], vec![]),
		Uuid::nil(),
	);
	// Assert
	assert_eq!(staged.installation.latest_revision, 5);
	assert_eq!(staged.installation.active_revision, Some(3));
	assert_eq!(staged.installation.activation_revision, 9);
	assert_eq!(
		staged.revision.entry.id,
		"mkt-00000000000000000000000000000000"
	);
	assert_eq!(staged.revision.entry.version, "1.0.0");
	assert_eq!(
		staged
			.revision
			.entry
			.installation
			.as_ref()
			.unwrap()
			.revision,
		5
	);
	assert_eq!(staged.revision.source.version, source.version);
	assert_eq!(staged.revision.digest, key(&staged.revision.entry));
	assert_eq!(staged.provenance.len(), 2);
}

#[async_trait]
impl crate::ports::marketplace::MarketplaceRead for Fixture {
	async fn version_page(&mut self, after: &str, limit: u64) -> Result<Vec<(String, Version)>> {
		Ok(self
			.versions
			.iter()
			.filter(|(key, _)| key.as_str() > after)
			.take(limit as usize)
			.map(|(key, version)| (key.clone(), version.clone()))
			.collect())
	}
	async fn source_references(&mut self, offset: usize, limit: u64) -> Result<Vec<EntityRef>> {
		self.source_pages.push((offset, limit));
		Ok(self
			.source_refs
			.iter()
			.skip(offset)
			.take(limit as usize)
			.cloned()
			.collect())
	}
	async fn installation_documents(&mut self) -> Result<Vec<Value>> {
		self.installations
			.values()
			.filter(|i| i.tenant == "owner")
			.map(|i| serde_json::to_value(i).map_err(Into::into))
			.collect()
	}
}

#[rstest]
#[case::wrong_tenant("other", 1, false, false)]
#[case::unknown_contract("owner", 2, false, false)]
#[case::missing_selected_row("owner", 1, false, false)]
#[case::retained_inactive_revision("owner", 1, true, false)]
#[case::selected_active_revision("owner", 1, true, true)]
#[tokio::test]
async fn active_admission_takes_the_lease_then_rechecks_the_selected_row(
	#[case] tenant: &str,
	#[case] contract: u8,
	#[case] has_row: bool,
	#[case] selected: bool,
) {
	// Arrange
	let mut scope = published();
	let installation = prospective("owner", "package");
	let mut projected = entry("projected");
	projected.installation = Some(aidash_domain::registry::Projection {
		tenant: tenant.into(),
		installation: installation.id.clone(),
		revision: 2,
		contract,
	});
	if has_row {
		scope.installations.insert(
			installation.id.clone(),
			Installation {
				active_revision: selected.then_some(2),
				..installation
			},
		);
	}
	// Act
	let result = active(&mut scope, &projected).await.unwrap();
	// Assert: invalid projection metadata does not acquire a lease or decode rows.
	assert_eq!(result, selected);
	assert_eq!(
		scope.calls,
		if tenant != "owner" || contract != 1 {
			vec![]
		} else {
			vec!["installation_lease", "selected_installation"]
		}
	);
}
#[rstest]
#[tokio::test]
async fn unprojected_definitions_need_no_marketplace_lease() {
	let mut scope = published();
	scope.denied = Some("installation_lease".into());
	let active = active(&mut scope, &entry("native")).await.unwrap();
	assert!(active);
	assert_eq!(scope.calls, Vec::<String>::new());
}

impl crate::ports::authorization::visibility::RowOutcome for Fixture {
	fn begin_row(&mut self) {
		self.silence = None;
	}
	fn row_silence(&self) -> Option<String> {
		self.silence.clone()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.silence.take()
	}
}
#[async_trait]
impl crate::ports::marketplace::EventScope for Fixture {
	async fn thread_allowed(&mut self, _: Uuid, action: &str) -> Result<bool> {
		self.calls.push(action.into());
		Ok(self.denied.as_deref() != Some(action))
	}
	async fn thread_event_visible(&mut self, _: &aidash_domain::Event) -> Result<bool> {
		self.calls.push("thread_event_visible".into());
		if self.denied.as_deref() == Some("thread_event_silent") {
			self.silence = Some("aidash://other/silent".into());
			return Ok(false);
		}
		Ok(self.denied.as_deref() != Some("thread_event_visible"))
	}
}
#[async_trait]
impl crate::ports::marketplace::ProvenanceScope for Fixture {
	async fn raw_definition(&mut self, reference: &EntityRef) -> Result<Entry> {
		DefinitionScope::raw(self, reference).await
	}
	async fn provenance(&mut self, entry: &Entry, _: &str) -> Result<BTreeSet<ConsentEdge>> {
		let mut edges = self.provenance.get(&entry.id).cloned().unwrap_or_default();
		edges.extend(self.copies.clone());
		Ok(edges)
	}
	async fn save_provenance(
		&mut self,
		entry: &Entry,
		edges: &BTreeSet<ConsentEdge>,
	) -> Result<()> {
		StagingScope::save_provenance(self, entry, edges).await
	}
}
#[rstest]
#[case::known_provenance(true)]
#[case::native_untracked(false)]
#[tokio::test]
async fn provenance_propagation_preserves_ancestor_edges_without_manufacturing_empty_records(
	#[case] tracked: bool,
) {
	let mut scope = published();
	let edge = ConsentEdge {
		source: "ancestor".into(),
		redistributor: "owner".into(),
		grant: SourceGrant::Consent,
	};
	if tracked {
		scope.copies.insert(edge.clone());
	}
	propagate_provenance(
		&mut scope,
		&EntityRef {
			id: "source".into(),
			version: "1.0.0".into(),
		},
		&entry("target"),
		"owner",
	)
	.await
	.unwrap();
	assert_eq!(
		scope.provenance.get("target").cloned(),
		tracked.then(|| BTreeSet::from([edge]))
	);
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|c| c.as_str() == "save_provenance")
			.count(),
		usize::from(tracked)
	);
}

const NODE: &str = "aidash://node";
/// A published Tool whose endpoint needs a Tenant Secret the installer fills.
fn published_with_secret_slot() -> Fixture {
	published_with_secret_owner(false)
}
fn published_with_secret_owner(personal: bool) -> Fixture {
	let mut scope = published();
	let mut tool = crate::test_support::http_tool(NODE, "source", "lookup");
	tool.config["transport"]["secret"] = json!("publisher-key");
	if personal {
		tool.config["transport"]["secret_owner"] = json!("personal");
	}
	scope.entries.insert("source".into(), tool.clone());
	let package = aidash_domain::registry::Package {
		entity: tool.clone(),
		author: "Fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec!["publisher-key".into()],
	};
	let manifest_source = serde_json::to_string(&package).unwrap();
	use sha2::{Digest, Sha256};
	let version = scope.versions.get_mut("package").unwrap();
	version.repository = NODE.into();
	version.kind = tool.kind.clone();
	version.source = reference(&tool);
	version.digest = format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes()));
	version.manifest_source = manifest_source;
	scope
}
fn with_secrets(scope: &Fixture, secrets: &[(&str, &str)]) -> InstallCommand {
	InstallCommand {
		secrets: secrets
			.iter()
			.map(|(slot, name)| ((*slot).to_owned(), (*name).to_owned()))
			.collect(),
		..input(scope)
	}
}

#[rstest]
#[tokio::test]
async fn the_installer_fills_each_declared_secret_with_a_tenant_secret_that_records_the_host() {
	let validation = validation().with_tenant_secrets(true);
	let mut scope = published_with_secret_slot();
	scope
		.secret_hosts
		.insert("mine".into(), vec!["production.example".into()]);
	// Not choosing, or choosing a name the package never declared, is refused.
	for chosen in [&[][..], &[("other", "mine")][..]] {
		let command = with_secrets(&scope, chosen);
		assert!(
			install(&mut scope, &validation, "package", &command, NODE)
				.await
				.is_err(),
			"{chosen:?}"
		);
	}
	// The chosen Tenant Secret must exist.
	let command = with_secrets(&scope, &[("publisher-key", "absent")]);
	assert!(
		install(&mut scope, &validation, "package", &command, NODE)
			.await
			.is_err()
	);
	// The installer needs `secret.use` on it.
	scope.denied = Some("secret.use".into());
	let command = with_secrets(&scope, &[("publisher-key", "mine")]);
	assert!(matches!(
		install(&mut scope, &validation, "package", &command, NODE).await,
		Err(Error::ForbiddenBecause(_))
	));
	scope.denied = None;
	// The installed copy names the installer's Tenant Secret, not the publisher's.
	let installed = install(&mut scope, &validation, "package", &command, NODE)
		.await
		.unwrap();
	assert_eq!(
		aidash_domain::tenant_secrets::definition_secret(&installed.entry).as_deref(),
		Some("mine")
	);
	assert!(scope.calls.iter().any(|c| c == "secret.use"));
}

#[rstest]
#[tokio::test]
async fn a_personal_only_package_installs_with_no_shared_row_and_still_maps_its_slot() {
	let validation = validation().with_tenant_secrets(true);
	// No shared Tenant Secret `mine` exists: each person's own row is checked at dispatch.
	let mut scope = published_with_secret_owner(true);
	let command = with_secrets(&scope, &[("publisher-key", "mine")]);
	let installed = install(&mut scope, &validation, "package", &command, NODE)
		.await
		.unwrap();
	assert_eq!(
		aidash_domain::tenant_secrets::definition_secret(&installed.entry).as_deref(),
		Some("mine")
	);
	assert!(aidash_domain::tenant_secrets::definition_personal_only(
		&installed.entry
	));
	// The name is still validated.
	let mut scope = published_with_secret_owner(true);
	let command = with_secrets(&scope, &[("publisher-key", "Not A Name")]);
	assert!(
		install(&mut scope, &validation, "package", &command, NODE)
			.await
			.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn a_package_whose_endpoint_is_not_among_a_tenant_secrets_hosts_cannot_be_given_it() {
	let validation = validation().with_tenant_secrets(true);
	let mut scope = published_with_secret_slot();
	scope
		.secret_hosts
		.insert("mine".into(), vec!["elsewhere.example".into()]);
	let command = with_secrets(&scope, &[("publisher-key", "mine")]);
	let Err(error) = install(&mut scope, &validation, "package", &command, NODE).await else {
		panic!("a Tenant Secret that does not record the host was accepted");
	};
	assert!(
		error.to_string().contains("does not record the host"),
		"{error}"
	);
}

#[rstest]
#[tokio::test]
async fn configuration_cannot_name_a_tenant_secret() {
	let validation = validation().with_tenant_secrets(true);
	let mut scope = published_with_secret_slot();
	scope
		.secret_hosts
		.insert("mine".into(), vec!["production.example".into()]);
	let mut command = with_secrets(&scope, &[("publisher-key", "mine")]);
	command.config = json!({"transport": {"transport": "http", "secret": "mine"}});
	let Err(error) = install(&mut scope, &validation, "package", &command, NODE).await else {
		panic!("configuration named a Tenant Secret");
	};
	assert!(
		error.to_string().contains("chosen with `secrets`"),
		"{error}"
	);
}

/// An Agent whose plugin's remote server names `secret` in its settings.
fn agent_with_server_secret(secret: serde_json::Value) -> Entry {
	let stored = crate::test_support::stored_plugin_with_servers(
		"acme-tools",
		serde_json::json!({"docs": {"type": "streamable-http", "url": "https://docs.example.com/mcp"}}),
		&[],
	);
	let mut agent = crate::test_support::agent("agent");
	agent.config["agent_plugins"] =
		serde_json::json!([crate::test_support::plugin_reference(&stored)]);
	agent.config["agent_plugin_settings"] =
		serde_json::json!({"acme-tools": {"docs": {"secret": secret}}});
	agent
}

#[rstest]
#[case::shared_may_be_used(serde_json::json!({"name": "docs-token"}), true)]
#[case::personal_only(serde_json::json!({"name": "docs-token", "owner": "personal"}), false)]
#[tokio::test]
async fn installing_an_agent_needs_secret_use_on_a_shared_plugin_server_secret(
	#[case] secret: serde_json::Value,
	#[case] needs_use: bool,
) {
	let entry = agent_with_server_secret(secret);
	let mut scope = Fixture::new();
	scope.denied = Some("secret.use".into());

	let refused = require_secret_use(&mut scope, &entry).await;

	assert_eq!(
		matches!(refused, Err(Error::ForbiddenBecause(_))),
		needs_use
	);
	assert_eq!(scope.calls.iter().any(|c| c == "secret.use"), needs_use);
}

/// A private Source whose stored documents are `documents`, staged for install.
fn private_install(documents: Value) -> (Fixture, Version, Entry) {
	let mut scope = published();
	let mut source = scope.versions["package"].clone();
	scope.documents.insert("source".into(), documents.clone());
	let mut agent = entry("source");
	agent.kind = "source".into();
	agent.config = json!({"schema_version":1,"source":{"adapter":"private_references","digest":aidash_domain::registry::knowledge::digest(&documents)}});
	let mut package = manifest(&source).unwrap();
	package.entity = agent.clone();
	source.kind = "source".into();
	source.manifest_source = serde_json::to_string(&package).unwrap();
	use sha2::{Digest, Sha256};
	source.digest = format!(
		"sha256:{:x}",
		Sha256::digest(source.manifest_source.as_bytes())
	);
	(scope, source, agent)
}

#[tokio::test]
async fn an_installed_copy_takes_its_uploaded_originals_with_it() {
	// Arrange: a document sent as an upload names its original (#1168).
	let documents = json!([{"name":"book.pdf","media_type":"application/pdf","text":"",
		"original":{"digest":"a".repeat(64),"size":4096}}]);
	let (mut scope, source, agent) = private_install(documents);
	// Act
	stage(
		&mut scope,
		&validation(),
		prospective("owner", "package"),
		&source,
		json!({}),
		(agent, vec![], vec![]),
	)
	.await
	.unwrap();
	// Assert: the copy gets the extractions and an object of its own for the
	// same original, so page images work for it and reclaiming one version's
	// objects never takes the copy's.
	assert!(
		scope.calls.contains(&"copy_texts".to_owned()),
		"{:?}",
		scope.calls
	);
}

#[tokio::test]
async fn a_private_source_the_installing_tenant_cannot_read_is_not_installed() {
	// The private documents are read in the installing Tenant only; a Source
	// whose documents are another Tenant's is never copied across (#1168).
	let documents = json!([{"name":"Private text","media_type":"text/plain","text":"Elsewhere"}]);
	let (mut scope, source, agent) = private_install(documents);
	scope.documents.clear();
	let result = stage(
		&mut scope,
		&validation(),
		prospective("owner", "package"),
		&source,
		json!({}),
		(agent, vec![], vec![]),
	)
	.await;
	assert!(
		matches!(result, Err(Error::ForbiddenBecause(_))),
		"{result:?}"
	);
	assert!(!scope.calls.contains(&"insert_documents".to_owned()));
}
