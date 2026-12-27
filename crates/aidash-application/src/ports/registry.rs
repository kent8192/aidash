//! Registry scopes keep reference reads, immutable writes and events atomic.
use crate::Result;
use aidash_domain::{capabilities::CoreCapabilities, provider::ToolSpec, registry::Entry};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Input contracts advertised by the capability runner are shared with prompt budgeting.
pub trait CoreToolCatalog: Send + Sync {
	fn specifications(&self, config: &CoreCapabilities) -> BTreeMap<String, ToolSpec>;
	/// The 1.0.0 declarations of native tools whose declaration changed since,
	/// so databases seeded with them keep their exact bytes (#745). None here
	/// keeps the current declaration as the 1.0.0 one.
	fn legacy_specifications(&self) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
	/// Published versions of tools changed by Working Area retirement.
	fn pre_scratch_specifications(&self) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
	/// The Skill tool declarations that needed a Skill digest from the model:
	/// `skill_list` 1.0.0, `skill_load` 1.0.0 and `skill_read` 1.1.0 (#1844).
	/// A tool missing here keeps its current declaration for that version.
	fn digest_skill_specifications(&self) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
	fn provider_available(
		&self,
		descriptor: &aidash_domain::tool::providers::ToolDescriptor,
	) -> Result<()> {
		if descriptor.tier.needs_approval() {
			return Err(crate::Error::Invalid(
				"PROVIDER_UNAVAILABLE: the Deployment offers no such provider".into(),
			));
		}
		Ok(())
	}
}

/// The caller owns the scope and its authority locks through protected writes.
#[async_trait]
pub trait DefinitionLookup: Send {
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry>;
	/// Resolve a new definition's selector under the writing Node's Catalog.
	async fn latest_version(
		&mut self,
		reference: &aidash_domain::registry::EntityRef,
		_kind: &str,
	) -> Result<String> {
		Err(crate::Error::Invalid(format!(
			"{}@latest must be resolved on its writing Node",
			reference.id
		)))
	}

	/// The documents of a private Source that keep its Runs from starting:
	/// still being extracted or cancelled (#1168). A lookup that stores no
	/// extractions has none.
	async fn unsettled_documents(
		&mut self,
		_source: &Entry,
	) -> Result<aidash_domain::registry::knowledge::extraction::Unsettled> {
		Ok(Default::default())
	}
	/// A Source can bind only what the person registering it may read, because
	/// whoever may run its Agent can then read it too (ADR 0114).
	async fn require_reference_read(&mut self, _: uuid::Uuid) -> Result<()> {
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
	}
	/// The Tenant's stored Agent Plugin copy with this tree digest, as registration and
	/// admission read it. A lookup that never stores plugins refuses.
	async fn agent_plugin(
		&mut self,
		_: &str,
	) -> Result<Option<super::bindings::StoredAgentPlugin>> {
		Err(crate::Error::Invalid("AGENT_PLUGIN_UNAVAILABLE".into()))
	}
	/// Exact installed references must be active and individually approved for
	/// new registration/admission. A default adapter never invents that authority.
	async fn binding_installation(
		&mut self,
		_: &aidash_domain::registry::Projection,
	) -> Result<()> {
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		))
	}
	async fn executor_kind(&mut self, id: &str, version: &str) -> Result<Option<String>> {
		Ok(Some(self.definition(id, version).await?.kind))
	}
	/// The hosts the Tenant's active Tenant Secret `name` records, or `None`
	/// when there is none. A scope without a Secret Store holds none.
	async fn tenant_secret_hosts(&mut self, _name: &str) -> Result<Option<Vec<String>>> {
		Ok(None)
	}
}

#[async_trait]
pub trait RegistryRead: DefinitionLookup {
	async fn definitions(
		&mut self,
		kind: Option<&str>,
		offset: usize,
		limit: Option<usize>,
	) -> Result<Vec<DefinitionDocument>>;
	async fn generated(&mut self, id: &str, version: &str) -> Result<bool>;
}

/// Storage identity is retained before decoding metadata or excluding installations.
pub struct DefinitionDocument {
	pub id: String,
	pub version: String,
	pub metadata: Value,
}

#[async_trait]
pub trait DefinitionWriter: DefinitionLookup {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool>;
	/// Overwrites the stored bytes of a system declaration with the running
	/// build's (ADR 0202). Only startup seeding calls this. A writer that
	/// serves Tenant registration keeps the default, which refuses: Tenant
	/// entries stay immutable per version.
	/// Called before `seed` locks `Registry` rows in ascending key order so a
	/// carrying writer can take earlier locks (such as Node inventory) and
	/// return any carry-source `(id, version)` keys to include in that sort.
	async fn prepare_seed(&mut self, _entries: &[Entry]) -> Result<Vec<(String, String)>> {
		Ok(Vec::new())
	}
	async fn replace_system_definition(&mut self, _entry: &Entry) -> Result<()> {
		Err(crate::Error::Conflict(
			"published versions are immutable; choose a new version".into(),
		))
	}
}

/// Idempotency reservation, the authority check, the immutable insert and its
/// event use this same scope.
#[async_trait]
pub trait RegistrationScope: DefinitionWriter {
	async fn assign_id(&mut self, entry: &mut Entry, key: Option<Uuid>) -> Result<()>;
	/// A saved result for this exact selector request, before selecting again.
	async fn replay_selectors(&mut self, _entry: &Entry, _key: Uuid) -> Result<Option<Entry>> {
		Ok(None)
	}

	/// Whether the requester may create this definition or version in its
	/// Tenant (`registry.create`), decided in the same transaction as the write.
	async fn authorize(&mut self, entry: &Entry) -> Result<()>;
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()>;
}

/// A definition's private reference text stays separate from discoverable metadata.
#[async_trait]
pub trait PrivateKnowledgeRead: Send {
	async fn documents(&mut self, entry: &Entry) -> Result<Option<Value>>;
	async fn image_index(&mut self, _entry: &Entry) -> Result<Option<Value>> {
		Ok(None)
	}
	/// The stored extracted texts of a private Source's Reference Documents,
	/// by document index. A store that keeps none leaves stored documents
	/// unloaded, so they are listed in a table of contents (#624).
	async fn texts(&mut self, _entry: &Entry) -> Result<Vec<(usize, String)>> {
		Ok(Vec::new())
	}
	/// The extractions of a private Source's documents sent as uploads, by
	/// document index (#1168).
	async fn extractions(
		&mut self,
		_entry: &Entry,
	) -> Result<
		Vec<(
			usize,
			aidash_domain::registry::knowledge::extraction::DocumentExtraction,
		)>,
	> {
		Ok(Vec::new())
	}
}

/// Definition reservation, private contents and event publication commit together.
#[async_trait]
pub trait PrivateKnowledgeScope: RegistrationScope + PrivateKnowledgeRead {
	async fn insert_documents(&mut self, entry: &Entry, documents: Value) -> Result<()>;
	async fn insert_image_index(&mut self, _entry: &Entry, _index: Value) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn insert_image_data(&mut self, _entry: &Entry, _data: Value) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Store the extracted texts the canonical records of `entry` describe.
	async fn insert_texts(
		&mut self,
		_entry: &Entry,
		_texts: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Record the extractions of `entry`'s uploaded documents, each with the
	/// object that keeps its original.
	async fn insert_extractions(
		&mut self,
		_entry: &Entry,
		_extractions: Vec<(aidash_domain::registry::knowledge::NewExtraction, Uuid)>,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
}

/// Import a bounded snapshot from a permitted public Skill source.
#[async_trait::async_trait]
pub trait SkillSource: Send + Sync {
	async fn import(
		&self,
		request: aidash_domain::registry::skill_import::ImportRequest,
	) -> crate::Result<aidash_domain::registry::skill_import::ImportResult>;
}

/// One dependency file of a Script tool, checked against its pin and read but
/// not extracted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPackage {
	pub filename: String,
	pub bytes: Vec<u8>,
	/// Every path inside the archive.
	pub entries: Vec<String>,
	/// A file in it is native code by its first bytes.
	pub native: bool,
}

/// Fetches the exact file a Script tool dependency pins (#1657 d5).
#[async_trait]
pub trait ScriptPackages: Send + Sync {
	/// Refuses a file that is larger than `limit` or does not match its pin.
	async fn fetch(
		&self,
		dependency: &aidash_domain::tool::script::ScriptDependency,
		limit: usize,
	) -> Result<ScriptPackage>;
}

/// Names the Agent Plugin to import from a public GitHub URL.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginImportRequest {
	pub url: String,
	/// A plugin directory from an earlier `Choose` answer, relative to the repository root.
	pub plugin_path: Option<String>,
}

/// One plugin directory at an exact commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPlugin {
	/// Authoritative acquisition receipt; absent for an unlimited entitlement or GitHub.
	pub entitlement_expires_at: Option<chrono::DateTime<chrono::Utc>>,
	/// The plugin directory relative to the repository root; empty for the root.
	pub root: String,
	/// `https://github.com/<owner>/<repo>/tree/<commit sha>[/<root>]`.
	pub source: String,
	/// Paths relative to the plugin root, sorted.
	pub files: Vec<aidash_domain::agent_plugin::PluginFile>,
	/// Paths left out because the Agent Plugins specification forbids access to them, sorted.
	pub denied: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginFetch {
	/// The repository holds several plugins; these are their roots.
	Choose(Vec<String>),
	Fetched(FetchedPlugin),
}

/// Fetch a bounded plugin directory from a permitted public source.
#[async_trait::async_trait]
pub trait AgentPluginSource: Send + Sync {
	async fn fetch(&self, request: PluginImportRequest) -> crate::Result<PluginFetch>;
}

pub mod workbench;
