//! Definition admission borrows the current Marketplace authority transaction.
use crate::Result;
use aidash_domain::{
	marketplace::{Installation, Revision, Version},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait DefinitionScope: Send {
	fn tenant(&self) -> &str;
	async fn raw(&mut self, reference: &EntityRef) -> Result<Entry>;
	/// Original native Registry definition saved by migration 0138. A scope
	/// without retained history can only accept an exact current digest.
	async fn native_before_0138(&mut self, _reference: &EntityRef) -> Result<Option<Entry>> {
		Ok(None)
	}
	async fn installation(&mut self, id: &str) -> Result<Option<Installation>>;
	async fn revision(&mut self, id: &str, revision: i64) -> Result<Revision>;
	async fn require_installation_read(
		&mut self,
		installation: &Installation,
		revision: i64,
	) -> Result<()>;
	async fn catalog(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	async fn require_export(&mut self, entry: &Entry) -> Result<()>;
	async fn matching_publication(
		&mut self,
		reference: &EntityRef,
		content: &str,
	) -> Result<Option<Version>>;
	async fn require_reference_read(&mut self, id: Uuid) -> Result<()>;
	/// The newest version of the definition `id` of `kind` in this Tenant's
	/// Registry. A Playbook seat that recommends an Agent without a version
	/// resolves to it when the Playbook is published (contract section 6), so
	/// the package records one exact version. A scope that cannot list
	/// versions resolves none.
	async fn newest_version(&mut self, _id: &str, _kind: &str) -> Result<Option<String>> {
		Ok(None)
	}
	/// The Recall of the exact published Playbook version, if any. The package
	/// read shows it, and an install of a recalled version is refused. A scope
	/// without Recall storage has none.
	async fn playbook_recall(
		&mut self,
		_version_key: &str,
		_version: &str,
	) -> Result<Option<PlaybookRecall>> {
		Ok(None)
	}
	/// The hosts the Tenant's active Tenant Secret `name` records, or `None`
	/// when there is none. A scope without a Secret Store holds none.
	async fn tenant_secret_hosts(&mut self, _name: &str) -> Result<Option<Vec<String>>> {
		Ok(None)
	}
}

/// One exact Playbook version published in the Marketplace, with the
/// publisher's Registry reference it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPlaybook {
	/// The version key includes its repository and publisher.
	pub package_id: String,
	pub version: String,
	pub reference: EntityRef,
}

/// A Recall of one exact Playbook version (contract section 8): no new Thread
/// or Duty Task starts it, it leaves the search, and running Threads continue.
#[derive(
	Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[schemars(rename = "MarketplacePlaybookRecall")]
pub struct PlaybookRecall {
	/// The version key includes its repository and publisher.
	pub package_id: String,
	pub version: String,
	pub reason: String,
	pub recalled_at: chrono::DateTime<chrono::Utc>,
}

impl PlaybookRecall {
	pub fn refusal(&self, reference: &EntityRef) -> String {
		format!(
			"PLAYBOOK_RECALLED: {}@{}: {}",
			reference.id, reference.version, self.reason
		)
	}
}

/// One Duty in one Tenant whose start names a recalled Playbook version, and
/// the person its Bell tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecalledDuty {
	pub id: Uuid,
	pub tenant: String,
	pub requester: String,
	/// The reference the Duty names, for the notice text.
	pub reference: EntityRef,
}

/// The Deployment's Playbook Recalls and the Duties they affect.
///
/// A Recall is Deployment-owned and append-only. Reading one for a Registry
/// reference resolves the entry to the Marketplace version it came from: an
/// installed copy, or the publisher's own source entry of that version.
#[async_trait]
pub trait PlaybookRecallScope: Send {
	/// The published Playbook version a package key names, if it is one.
	async fn published_playbook(&mut self, key: &str) -> Result<Option<PublishedPlaybook>>;
	/// The Recall that applies to `reference`, if it resolves to one.
	async fn recall_of(&mut self, reference: &EntityRef) -> Result<Option<PlaybookRecall>>;
	/// Record `recall` once and say whether this call recorded it. Returns the
	/// Recall already stored when it existed.
	async fn record_recall(
		&mut self,
		recall: &PlaybookRecall,
		recalled_by: &str,
	) -> Result<(PlaybookRecall, bool)>;
	/// Every Duty in every Tenant whose next start resolves to this Recall.
	async fn duties_starting(&mut self, recall: &PlaybookRecall) -> Result<Vec<RecalledDuty>>;
	/// Halt `duty` as `playbook_unusable`, so that its Requester reads the
	/// refusal in the Bell.
	async fn notice_recall(&mut self, duty: &RecalledDuty, recall: &PlaybookRecall) -> Result<()>;
}

/// Read and distribution decisions use the same scope as dependency admission.
#[async_trait]
pub trait DistributionScope: DefinitionScope {
	async fn version(&mut self, key: &str) -> Result<Option<Version>>;
	async fn audience(&mut self, key: &str)
	-> Result<Option<aidash_domain::marketplace::Audience>>;
	async fn consent(&mut self, key: &str) -> Result<Option<aidash_domain::marketplace::Audience>>;
	fn authority(&mut self, name: String, revision: i64);
	fn operation(&mut self, name: &str, resource: serde_json::Value, request: Option<Uuid>);
	/// Snapshot the current context once, before nested dependency reads change it.
	fn package_resource(&self, version: &Version) -> aidash_domain::policy::Resource;
	fn installation_resource(
		&self,
		installation: &Installation,
		revision: Option<i64>,
	) -> aidash_domain::policy::Resource;
	/// The `registry` resource `{kind}/{id}` that `registry.create` is decided on.
	fn registry_resource(&self, kind: &str, id: &str) -> aidash_domain::policy::Resource;
	/// The `secret` resource that `secret.use` is decided on.
	fn secret_resource(&self, name: &str) -> aidash_domain::policy::Resource {
		aidash_domain::policy::Resource {
			tenant: self.tenant().to_owned(),
			kind: "secret".into(),
			id: name.to_owned(),
			attributes: serde_json::json!({"name": name}),
		}
	}
	async fn require(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		action: &str,
	) -> Result<()>;
	async fn decide(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		action: &str,
	) -> Result<bool>;
}

/// Writes, authority evidence and outbox effects use the existing distribution lease.
#[async_trait]
pub trait DistributionWriter: DistributionScope {
	async fn distribution(
		&mut self,
		package: &str,
		redistributor: Option<&str>,
	) -> Result<Option<aidash_domain::marketplace::Audience>>;
	async fn save_distribution(
		&mut self,
		package: &str,
		redistributor: Option<&str>,
		audience: &aidash_domain::marketplace::Audience,
	) -> Result<()>;
	async fn event(&mut self, kind: &str, payload: serde_json::Value) -> Result<()>;
}

#[async_trait]
pub trait PublicationScope: DistributionWriter {
	fn actor(&self) -> &str;
	fn audit_resource(&mut self, resource: serde_json::Value);
	async fn provenance(
		&mut self,
		entry: &Entry,
	) -> Result<std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>>;
	async fn publication_replay(
		&mut self,
		request: Uuid,
	) -> Result<Option<aidash_domain::marketplace::Replay>>;
	async fn remember_publication(
		&mut self,
		request: Uuid,
		fingerprint: String,
		result: serde_json::Value,
	) -> Result<()>;
	async fn package_kind(&mut self, repository: &str, package: &str) -> Result<Option<String>>;
	async fn insert_version(
		&mut self,
		version: &Version,
		audience: &aidash_domain::marketplace::Audience,
	) -> Result<()>;
}

#[async_trait]
pub trait InstallationRead: DistributionScope {
	/// Acquire the distribution lease before selected-installation row locks.
	async fn installation_lease(&mut self) -> Result<()>;
	async fn selected_installation(&mut self, id: &str) -> Result<Option<Installation>>;
	fn audit_installation(&mut self, installation: serde_json::Value);
	async fn approved(
		&mut self,
		tenant: &str,
		reference: &aidash_domain::registry::EntityRef,
	) -> Result<bool>;
}
/// Immutable staged records and all side effects borrow one protected transaction.
#[async_trait]
pub trait StagingScope: crate::ports::registry::PrivateKnowledgeRead {
	fn actor(&self) -> &str;
	fn allocate_entry_id(&mut self) -> Uuid;
	async fn persist_revision(
		&mut self,
		installation: &aidash_domain::marketplace::Installation,
		revision: &aidash_domain::marketplace::Revision,
	) -> Result<()>;
	async fn insert_documents(&mut self, entry: &Entry, documents: serde_json::Value)
	-> Result<()>;
	/// Copy the stored Reference Document texts of `original` to `entry`.
	async fn copy_texts(&mut self, _original: &Entry, _entry: &Entry) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn save_provenance(
		&mut self,
		entry: &Entry,
		provenance: &std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>,
	) -> Result<()>;
	async fn copy_provenance(
		&mut self,
		entry: &Entry,
		tenant: &str,
	) -> Result<std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>>;
	async fn save_copy_provenance(
		&mut self,
		entry: &Entry,
		tenant: &str,
		provenance: &std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>,
	) -> Result<()>;
	async fn installed_event(&mut self, payload: serde_json::Value) -> Result<()>;
}
#[async_trait]
pub trait InstallationScope: InstallationRead + StagingScope {
	async fn installation_replay(
		&mut self,
		operation: &str,
		request: Uuid,
	) -> Result<Option<aidash_domain::marketplace::Replay>>;
	async fn remember_installation(
		&mut self,
		operation: &str,
		request: Uuid,
		fingerprint: String,
		result: serde_json::Value,
	) -> Result<()>;
}

/// Candidate reads preserve database tenant filtering and bounded traversal.
#[async_trait]
pub trait MarketplaceRead: InstallationRead {
	async fn version_page(&mut self, after: &str, limit: u64) -> Result<Vec<(String, Version)>>;
	/// Every published version of one package of one publisher on one Node,
	/// before any authorization: the candidates a Duty installed from a
	/// template is offered as updates (#1011 D4). An adapter with an index
	/// overrides this walk over every version.
	async fn package_versions(
		&mut self,
		repository: &str,
		owner_tenant: &str,
		package_id: &str,
	) -> Result<Vec<Version>> {
		let mut found = vec![];
		let mut cursor = String::new();
		loop {
			let page = self.version_page(&cursor, 64).await?;
			let exhausted = page.len() < 64;
			for (key, version) in page {
				cursor = key;
				if version.repository == repository
					&& version.owner_tenant == owner_tenant
					&& version.package_id == package_id
				{
					found.push(version);
				}
			}
			if exhausted {
				return Ok(found);
			}
		}
	}
	async fn source_references(&mut self, offset: usize, limit: u64) -> Result<Vec<EntityRef>>;
	/// Filter by the current tenant before decoding any persisted document.
	async fn installation_documents(&mut self) -> Result<Vec<serde_json::Value>>;
}

/// Deployment Administrator maintenance and adoption preserve one browser/tenant/distribution transaction.
#[async_trait]
pub trait DeploymentAdministratorScope: StagingScope {
	fn principal(&self) -> &aidash_domain::identity::Principal;
	/// The Tenant whose subject already holds `catalog.approve` for every
	/// version this scope's activation approves. A Deployment Administrator
	/// activates nothing in a Tenant (ADR 0029).
	fn approving_tenant(&self) -> Option<&str>;
	async fn load_tenant(&mut self, tenant: &str) -> Result<()>;
	async fn distribution_lock(&mut self, exclusive: bool) -> Result<()>;
	async fn enable_writer(&mut self) -> Result<()>;
	async fn installation(&mut self, id: &str) -> Result<Option<Installation>>;
	async fn revision(&mut self, id: &str, revision: i64) -> Result<Revision>;
	async fn approved(&mut self, tenant: &str, reference: &EntityRef) -> Result<bool>;
	async fn catalog_revision(&mut self, _tenant: &str, _reference: &EntityRef) -> Result<i64> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn set_approval(
		&mut self,
		tenant: &str,
		reference: &EntityRef,
		expected_revision: i64,
		enabled: bool,
		restriction: aidash_domain::identity::catalog::RestrictionChange,
	) -> Result<()>;
	async fn save_installation(&mut self, installation: &Installation) -> Result<()>;
	async fn event(&mut self, kind: &str, payload: serde_json::Value) -> Result<()>;
	async fn adoption_replay(&mut self, key: &str) -> Result<Option<serde_json::Value>>;
	async fn remember_adoption(&mut self, key: &str, record: serde_json::Value) -> Result<()>;
	async fn raw_definition(&mut self, reference: &EntityRef) -> Result<Entry>;
	async fn provenance(
		&mut self,
		entry: &Entry,
		tenant: &str,
	) -> Result<std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>>;
	async fn version(&mut self, key: &str) -> Result<Option<Version>>;
	async fn insert_version(
		&mut self,
		version: &Version,
		audience: &aidash_domain::marketplace::Audience,
	) -> Result<()>;
	async fn revision_documents(
		&mut self,
		tenant: &str,
		offset: usize,
		limit: u64,
	) -> Result<Vec<(serde_json::Value, serde_json::Value)>>;
}

/// Polling and frame handoff share current authority; the handoff caller owns its lease.
#[async_trait]
pub trait EventScope: InstallationRead + super::authorization::visibility::RowOutcome {
	async fn thread_allowed(&mut self, thread: Uuid, action: &str) -> Result<bool>;
	async fn thread_event_visible(&mut self, event: &aidash_domain::Event) -> Result<bool>;
}
/// Provenance propagation borrows the enclosing authorized mutation transaction.
#[async_trait]
pub trait ProvenanceScope: Send {
	async fn raw_definition(&mut self, reference: &EntityRef) -> Result<Entry>;
	async fn provenance(
		&mut self,
		entry: &Entry,
		tenant: &str,
	) -> Result<std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>>;
	async fn save_provenance(
		&mut self,
		entry: &Entry,
		edges: &std::collections::BTreeSet<aidash_domain::marketplace::ConsentEdge>,
	) -> Result<()>;
}
