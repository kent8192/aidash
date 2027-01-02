//! What a Tenant has approved for its Workspaces: Connections, Models, Skills and Agents
//! (ADR 0285, ADR 0291).
//!
//! Administrators change it in a transaction of the Tenant. A Workspace reads it, and may use of it
//! what the Connections allow there. Plugins and Script tools have repositories of their own, since
//! their files do not belong in a locked row.
use crate::{Error, Result, tenants::TenantState};
use aidash_domain::{
	AgentEngine, ConnectionScope, ConnectionWorkspaceScope, ForbiddenReason, Tenant, TenantId,
	Workspace,
	external_agent::{Harness, IsolationFacts},
	ids::{ConnectionId, IdentityId, PluginId, RunId},
	model::ModelConfig,
	offering::Offering,
	plan_connections::Scope,
	provider_credentials::{Grant, Provider},
	registry::{Entry, rules},
	task::{
		AgentRef,
		specialist::{NewSpecialist, WorkingSet},
	},
	workspace_secrets::{endpoint_host, normalize_host},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The name that the use of a model has among the operations of a Connection.
pub const INFERENCE: &str = "inference";
/// The operation reserved strictly for private OCI image imports (`IM19`, `IM20`).
pub const IMAGE_IMPORT: &str = "image_import";

/// The roles that Aidash plays in a Task itself.
pub(crate) const GOAL_JUDGE: &str = "goal-judge";
pub(crate) const DREAMING: &str = "dreaming";

pub(crate) fn host_agent(role: &str) -> AgentRef {
	AgentRef {
		agent_id: role.into(),
		agent_version: "1.0.0".into(),
	}
}

/// Whether no Agent of a person can have this id.
pub(crate) fn is_host_agent(id: &str) -> bool {
	[GOAL_JUDGE, DREAMING].contains(&id)
}

/// The provider that a Connection for model calls names.
pub fn inference_provider(name: &str) -> Option<Provider> {
	let name = if name == "gemini" { "google" } else { name };
	Provider::credential(name).ok()
}

/// The host that takes model calls of a known provider.
pub fn inference_host(provider: &str) -> Option<&'static str> {
	match inference_provider(provider)? {
		Provider::Openrouter => Some("openrouter.ai"),
		Provider::Anthropic => Some("api.anthropic.com"),
		Provider::Openai => Some("api.openai.com"),
		Provider::Google => Some("generativelanguage.googleapis.com"),
		Provider::Chatgpt => None,
	}
}

/// Whether the maker of a model takes calls at `host`, which a key that a person pasted pays for.
pub fn is_makers_host(host: &str) -> bool {
	Provider::DIRECT
		.iter()
		.any(|maker| inference_host(maker.id()) == Some(host))
}

/// How Aidash calls the model that `provider` names `slug`. Endpoints and grants are its own to
/// choose, never a client's.
pub fn definition(provider: Provider, slug: &str) -> Result<ModelConfig> {
	let grant = match provider.grant() {
		Grant::ProviderCredential => "provider_credential",
		Grant::PlanConnection => "plan_connection",
	};
	Ok(serde_json::from_value(json!({
		"model_id": slug.trim(),
		"provider": provider.id(),
		"endpoint": provider.base_url(),
		grant: provider.id(),
		"modalities": ["text"],
		"context_window": 128_000,
		// The reasoning of a model that always thinks counts toward this bound.
		"provider_max_output_tokens": if provider.is_direct() { 64_000 } else { 16_384 },
		"cost": {},
	}))?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "TenantConnectionState")]
pub enum ConnectionState {
	/// Nobody has given its key or signed in yet.
	Pending,
	Active,
	/// The service no longer takes the key or the sign-in.
	NeedsReconnection,
	Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantConnection {
	pub scope: ConnectionScope,
	pub name: String,
	/// The service, such as `openrouter` or `github`.
	pub provider: String,
	/// The account there, if the service told.
	pub account: Option<String>,
	pub state: ConnectionState,
	pub created_by: Option<IdentityId>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl TenantConnection {
	pub fn id(&self) -> ConnectionId {
		self.scope.connection_id
	}

	pub fn is_active(&self) -> bool {
		self.state == ConnectionState::Active && self.scope.revoked_at.is_none()
	}

	/// The service refused the key. Nothing is sent with it any more, and the Runs that need it
	/// wait until an Administrator [connects](TenantState::connect) it again.
	///
	/// `asked` is when the call began. What a person gave after that is not what was refused.
	pub fn refused(&mut self, asked: DateTime<Utc>, now: DateTime<Utc>) {
		if self.is_active() && self.updated_at <= asked {
			self.state = ConnectionState::NeedsReconnection;
			self.updated_at = now;
		}
	}

	/// The host that gets the key for a call of a model.
	pub fn inference_host(&self) -> Result<String> {
		if let Some(host) = inference_host(&self.provider) {
			return Ok(host.into());
		}
		let mut hosts = self.scope.destinations.iter();
		match (hosts.next(), hosts.next()) {
			(Some(only), None) => Ok(only.clone()),
			_ => Err(Error::Invalid(format!(
				"Connection {} has to name the one host that takes its model calls",
				self.name
			))),
		}
	}
}

#[derive(Debug, Clone)]
pub struct TenantModel {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub name: String,
	pub connection_id: Option<ConnectionId>,
	pub definition: ModelConfig,
	pub enabled: bool,
	pub created_by: Option<IdentityId>,
	pub created_at: DateTime<Utc>,
}

impl TenantModel {
	/// `None` if its endpoint asks for no key.
	pub fn source(&self) -> Option<ModelSource> {
		if self.definition.uses_plan_connection() {
			return Some(ModelSource::ChatgptPlan);
		}
		self.connection_id
			.map(|connection_id| ModelSource::Connection { connection_id })
	}
}

#[derive(Debug, Clone, PartialEq)]
pub struct TenantSkill {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub definition: Entry,
	pub sha256: String,
	pub enabled: bool,
	pub saved_by: IdentityId,
	pub created_at: DateTime<Utc>,
}

/// One version of an Agent. A new version leaves the earlier ones to the Tasks that pinned them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantAgent {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub definition: NewSpecialist,
	pub description: String,
	pub removed_default_tools: BTreeSet<String>,
	pub created_by_run_id: Option<RunId>,
	pub saved_by: IdentityId,
	pub created_at: DateTime<Utc>,
}

/// An account that the one person of a Personal Tenant is signed in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subscription {
	ChatgptPlan,
	ExternalAgent(Harness),
}

/// Who pays for the model calls of an engine.
#[derive(Debug, Clone)]
pub enum Payer<'a> {
	/// The key of this Connection, which goes to `destination`.
	Connection {
		connection: &'a TenantConnection,
		destination: String,
	},
	Subscription(Subscription),
	/// The endpoint asks for no key.
	Nobody,
}

/// A model that the operator of the deployment gives to the Configurator of one Tenant and pays for.
/// Host Access sets it, and the key stays with the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LentModel {
	/// What people call it.
	pub label: String,
	pub provider: Provider,
	pub slug: String,
}

impl LentModel {
	pub fn new(label: &str, provider: &str, slug: &str) -> Result<Self> {
		check_name("The model of the Configurator", label)?;
		let provider = Provider::credential(provider)?;
		aidash_domain::provider_credentials::validate_model_id(slug)?;
		Ok(Self {
			label: label.trim().into(),
			provider,
			slug: slug.into(),
		})
	}

	pub fn definition(&self) -> Result<ModelConfig> {
		definition(self.provider, &self.slug)
	}
}

/// The models that operators set for the Tenant Configurator (ADR 0292).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperatorModels {
	pub deployment: Option<LentModel>,
	/// A Model of the Tenant, which an administrator chose.
	pub tenant: Option<Uuid>,
}

/// Deployment-level custom image and official variant settings loaded into [`Registry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSettings {
	pub enabled: std::result::Result<(), String>,
	pub default_official: Option<String>,
	pub official: BTreeMap<aidash_domain::task::specialist::BaseImage, String>,
	pub external_agent_image: Option<String>,
	pub grace: chrono::Duration,
	pub dormant_days: i64,
	pub max_image_bytes: u64,
	pub storage_quota_bytes: u64,
}

impl Default for ImageSettings {
	fn default() -> Self {
		Self {
			enabled: Err("no custom image registry is configured".into()),
			default_official: None,
			official: BTreeMap::new(),
			external_agent_image: None,
			grace: chrono::Duration::days(7),
			dormant_days: 30,
			max_image_bytes: 20 * 1024 * 1024 * 1024,
			storage_quota_bytes: 0,
		}
	}
}

impl ImageSettings {
	pub fn official_reference(
		&self,
		variant: aidash_domain::task::specialist::BaseImage,
	) -> Option<&str> {
		self.official.get(&variant).map(String::as_str).or_else(|| {
			(variant == aidash_domain::task::specialist::BaseImage::Base)
				.then_some(self.default_official.as_deref())
				.flatten()
		})
	}
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
	pub connections: BTreeMap<ConnectionId, TenantConnection>,
	pub models: BTreeMap<Uuid, TenantModel>,
	/// By `id@version`.
	pub skills: BTreeMap<String, TenantSkill>,
	pub agents: BTreeMap<AgentRef, TenantAgent>,
	/// The Plugins that an Administrator saved and enabled.
	pub enabled_plugins: BTreeSet<PluginId>,
	/// Always empty in a Shared Tenant.
	pub subscriptions: BTreeSet<Subscription>,
	pub operator: OperatorModels,
	pub dependencies: aidash_domain::dependency_policy::DependencyPolicy,
	pub images: BTreeMap<Uuid, aidash_domain::custom_image::TenantImage>,
	/// Global Deployment-revoked/retired image digests.
	pub withdrawn_digests: BTreeMap<String, aidash_domain::custom_image::Withdrawal>,
	pub image_settings: ImageSettings,
}

impl Registry {
	pub fn connection(&self, id: ConnectionId) -> Result<&TenantConnection> {
		self.connections
			.get(&id)
			.filter(|connection| connection.id() == id)
			.ok_or_else(|| Error::NotFound("Connection".into()))
	}

	pub fn model(&self, id: Uuid) -> Result<&TenantModel> {
		self.models
			.get(&id)
			.filter(|model| model.enabled)
			.ok_or_else(|| Error::NotFound("Model".into()))
	}

	pub fn model_named(&self, name: &str) -> Option<&TenantModel> {
		self.models.values().find(|model| model.name == name)
	}

	/// The newest version of each Agent, in the order of their names.
	pub fn current_agents(&self) -> Vec<&TenantAgent> {
		let mut newest: BTreeMap<&str, &TenantAgent> = BTreeMap::new();
		for agent in self.agents.values() {
			let id = agent.definition.agent.agent_id.as_str();
			if newest.get(id).is_none_or(|other| {
				(other.created_at, &other.definition.agent.agent_version)
					< (agent.created_at, &agent.definition.agent.agent_version)
			}) {
				newest.insert(id, agent);
			}
		}
		let mut agents: Vec<_> = newest.into_values().collect();
		agents.sort_by(|a, b| a.definition.name.cmp(&b.definition.name));
		agents
	}

	/// The newest enabled version of each Skill.
	pub fn current_skills(&self) -> Vec<&TenantSkill> {
		let mut newest: BTreeMap<&str, &TenantSkill> = BTreeMap::new();
		for skill in self.skills.values().filter(|skill| skill.enabled) {
			let id = skill.definition.id.as_str();
			if newest
				.get(id)
				.is_none_or(|other| other.created_at < skill.created_at)
			{
				newest.insert(id, skill);
			}
		}
		newest.into_values().collect()
	}

	pub fn payer(&self, engine: &AgentEngine) -> Result<Payer<'_>> {
		match engine {
			AgentEngine::InternalModel { model_id } => self.model_payer(self.model(*model_id)?),
			AgentEngine::ExternalAcp {
				harness: Harness::Codex,
				connection_id: None,
				..
			} => Ok(Payer::Subscription(Subscription::ChatgptPlan)),
			AgentEngine::ExternalAcp {
				harness,
				connection_id: None,
				..
			} => Ok(Payer::Subscription(Subscription::ExternalAgent(*harness))),
			AgentEngine::ExternalAcp {
				connection_id: Some(id),
				..
			} => {
				let connection = self.connection(*id)?;
				Ok(Payer::Connection {
					destination: connection.inference_host()?,
					connection,
				})
			}
		}
	}

	pub fn model_payer(&self, model: &TenantModel) -> Result<Payer<'_>> {
		if model.definition.uses_plan_connection() {
			return Ok(Payer::Subscription(Subscription::ChatgptPlan));
		}
		let Some(id) = model.connection_id else {
			return Ok(Payer::Nobody);
		};
		Ok(Payer::Connection {
			connection: self.connection(id)?,
			destination: endpoint_host(&model.definition.endpoint)?,
		})
	}

	/// Whether `engine` could work for `tenant` once whoever pays is connected.
	pub fn check_engine(
		&self,
		tenant: &Tenant,
		offering: Offering,
		isolation: IsolationFacts,
		engine: &AgentEngine,
	) -> Result<()> {
		engine.auth_mode(tenant, offering, isolation)?;
		match self.payer(engine)? {
			Payer::Connection {
				connection,
				destination,
			} => Ok(connection
				.scope
				.allows(INFERENCE, &destination)
				.map_err(aidash_domain::Error::from)?),
			Payer::Subscription(_) => Ok(tenant.require_personal_account()?),
			Payer::Nobody => Ok(()),
		}
	}

	/// Whether a model call on `engine` may leave now, from `workspace` if one makes it. Ask again
	/// before each call.
	pub fn admit_engine(
		&self,
		tenant: &Tenant,
		offering: Offering,
		isolation: IsolationFacts,
		workspace: Option<&Workspace>,
		engine: &AgentEngine,
	) -> Result<Payer<'_>> {
		self.check_engine(tenant, offering, isolation, engine)?;
		let payer = self.payer(engine)?;
		match &payer {
			Payer::Connection { connection, .. } => {
				if let Some(workspace) = workspace {
					connection.scope.for_workspace(workspace)?;
				}
				if !connection.is_active() {
					return Err(Error::ProviderUnbound {
						provider: connection.provider.clone(),
					});
				}
			}
			Payer::Subscription(subscription) if !self.subscriptions.contains(subscription) => {
				return Err(Error::ProviderUnbound {
					provider: match subscription {
						Subscription::ChatgptPlan => Provider::Chatgpt.id().into(),
						Subscription::ExternalAgent(harness) => harness.as_str().into(),
					},
				});
			}
			Payer::Subscription(_) | Payer::Nobody => {}
		}
		Ok(payer)
	}
}

/// What an Administrator, or the Tenant Configurator for them, says about a Connection. It has no
/// place for a key: a person gives that to the server directly.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionDraft {
	/// What people call it. An existing Connection of this name is changed.
	pub name: String,
	/// The service, such as `openrouter`, `anthropic`, `openai`, `google` or `github`.
	pub provider: String,
	/// Host names the service takes calls on. Left out, they stay as they are, or are a known
	/// provider's own host. A key goes to them only after a person has given it for them.
	#[serde(default)]
	pub destinations: Option<BTreeSet<String>>,
	/// What it may be used for, such as `inference` for model calls. Left out, it stays as it is.
	#[serde(default)]
	pub operations: Option<BTreeSet<String>>,
	/// Which Workspaces may use it. Left out, it stays as it is, or is all of them.
	#[serde(default)]
	pub workspace_scope: Option<ConnectionWorkspaceScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelSource {
	/// The API key of a Connection pays.
	Connection { connection_id: ConnectionId },
	/// The ChatGPT plan of the person whose Personal Tenant this is.
	ChatgptPlan,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelDraft {
	/// The provider's own name for the model: `openai/gpt-6.3-astra` at OpenRouter,
	/// `gpt-6.3-astra` at OpenAI.
	pub slug: String,
	/// What people call it. An existing Model of this name is changed.
	pub label: String,
	pub source: ModelSource,
}

impl ModelDraft {
	/// The Connection that pays says whose API takes the calls.
	pub fn definition(&self, registry: &Registry) -> Result<ModelConfig> {
		let provider = match self.source {
			ModelSource::ChatgptPlan => Provider::Chatgpt,
			ModelSource::Connection { connection_id } => {
				let connection = registry.connection(connection_id)?;
				inference_provider(&connection.provider).ok_or_else(|| {
					Error::Invalid(format!(
						"Aidash calls no models of {}, the service of Connection {}",
						connection.provider, connection.name
					))
				})?
			}
		};
		definition(provider, &self.slug)
	}

	fn connection(&self) -> Option<ConnectionId> {
		match self.source {
			ModelSource::Connection { connection_id } => Some(connection_id),
			ModelSource::ChatgptPlan => None,
		}
	}
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillDraft {
	/// An existing Skill of this name gets a new version.
	pub name: String,
	pub description: String,
	pub instructions: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentDraft {
	pub base_image: Option<aidash_domain::custom_image::ImageChoice>,
	/// An existing Agent of this name gets a new version.
	pub name: String,
	#[serde(default)]
	pub description: String,
	pub instructions: String,
	pub engine: AgentEngine,
	#[serde(default)]
	pub skill_ids: Vec<Uuid>,
	#[serde(default)]
	pub plugin_ids: Vec<PluginId>,
	#[serde(default)]
	pub removed_default_tools: BTreeSet<String>,
}

fn named(names: &aidash_domain::registry::Localized, name: &str) -> bool {
	names.values().any(|known| known == name)
}

fn check_name(what: &str, name: &str) -> Result<()> {
	if name.trim().is_empty() || name.chars().count() > 200 || name.chars().any(char::is_control) {
		return Err(Error::Invalid(format!(
			"{what} needs a name of up to 200 printable characters"
		)));
	}
	Ok(())
}

fn normalize_all(hosts: &BTreeSet<String>) -> Result<BTreeSet<String>> {
	Ok(hosts
		.iter()
		.map(|host| normalize_host(host))
		.collect::<aidash_domain::Result<_>>()?)
}

impl TenantState {
	/// Who may change the Registry. The rule is the same for every item in it.
	fn administrates(&self, person: IdentityId) -> Result<()> {
		Ok(self.access(person)?.require_administrator(self.tenant.id)?)
	}

	/// Write down a Connection without its key, or change one of the same name.
	///
	/// The hosts decide who gets the key, so they are settled by the person who gives it. Once
	/// there is one, a draft only suggests others. Returns the hosts to suggest, unless the
	/// Connection already works as drafted.
	pub fn draft_connection(
		&mut self,
		person: IdentityId,
		draft: ConnectionDraft,
		now: DateTime<Utc>,
	) -> Result<(ConnectionId, Option<BTreeSet<String>>)> {
		self.administrates(person)?;
		check_name("A Connection", &draft.name)?;
		check_name("A provider", &draft.provider)?;
		let name = draft.name.trim().to_owned();
		let provider = draft.provider.trim().to_ascii_lowercase();
		let saved = self
			.registry
			.connections
			.values()
			.find(|c| c.name == name && c.scope.revoked_at.is_none());
		let is_open = saved.is_none_or(|saved| saved.state == ConnectionState::Pending);
		// Another service has nothing to do with the hosts and operations of the former one.
		let kept = saved.filter(|connection| connection.provider == provider);
		if kept.is_none() && !is_open {
			return Err(Error::Conflict(format!(
				"Connection {name} is of another service. Give this one a name of its own"
			)));
		}
		let host = inference_host(&provider);
		let hosts = match (draft.destinations, kept) {
			(Some(hosts), _) => normalize_all(&hosts)?,
			(None, Some(kept)) => kept.scope.destinations.clone(),
			(None, None) => host.map(str::to_owned).into_iter().collect(),
		};
		let operations = match (draft.operations, kept) {
			(Some(operations), _) => operations,
			(None, Some(kept)) => kept.scope.operations.clone(),
			(None, None) => host.map(|_| INFERENCE.to_owned()).into_iter().collect(),
		};
		let workspace_scope = draft
			.workspace_scope
			.or_else(|| saved.map(|connection| connection.scope.workspace_scope.clone()))
			.unwrap_or_default();
		self.check_scope(&hosts, &operations, &workspace_scope)?;
		let mut connection = saved.cloned().unwrap_or_else(|| TenantConnection {
			scope: ConnectionScope {
				connection_id: Uuid::now_v7().into(),
				tenant_id: self.tenant.id,
				workspace_scope: ConnectionWorkspaceScope::default(),
				destinations: BTreeSet::new(),
				operations: BTreeSet::new(),
				revoked_at: None,
			},
			name,
			provider: provider.clone(),
			account: None,
			state: ConnectionState::Pending,
			created_by: Some(person),
			created_at: now,
			updated_at: now,
		});
		if is_open {
			connection.provider = provider;
			connection.scope.destinations = hosts.clone();
		}
		connection.scope.operations = operations;
		connection.scope.workspace_scope = workspace_scope;
		connection.updated_at = now;
		let id = connection.id();
		let works = connection.is_active() && connection.scope.destinations == hosts;
		self.registry.connections.insert(id, connection);
		Ok((id, (!works).then_some(hosts)))
	}

	/// Add a Connection whose key or sign-in the caller stores in the same transaction.
	pub fn add_connection(
		&mut self,
		person: IdentityId,
		connection: TenantConnection,
	) -> Result<()> {
		self.administrates(person)?;
		check_name("A Connection", &connection.name)?;
		let scope = &connection.scope;
		if scope.tenant_id != self.tenant.id || scope.revoked_at.is_some() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		self.check_scope(
			&scope.destinations,
			&scope.operations,
			&scope.workspace_scope,
		)?;
		if self.registry.connections.contains_key(&connection.id()) {
			return Err(Error::Conflict("Connection already exists".into()));
		}
		self.registry
			.connections
			.insert(connection.id(), connection);
		Ok(())
	}

	fn check_scope(
		&self,
		destinations: &BTreeSet<String>,
		operations: &BTreeSet<String>,
		workspaces: &ConnectionWorkspaceScope,
	) -> Result<()> {
		if destinations.is_empty()
			|| operations.is_empty()
			|| destinations
				.iter()
				.chain(operations)
				.any(|name| name.trim().is_empty() || name.chars().any(char::is_control))
		{
			return Err(Error::Invalid(
				"A Connection needs the hosts it goes to and the operations it is for".into(),
			));
		}
		if operations.contains(IMAGE_IMPORT) && operations.len() > 1 {
			return Err(Error::Invalid(
				"A Connection for `image_import` cannot be shared with other operations".into(),
			));
		}
		if let ConnectionWorkspaceScope::SelectedWorkspaces(selected) = workspaces
			&& (selected.is_empty() || selected.iter().any(|id| !self.workspaces.contains_key(id)))
		{
			return Err(Error::NotFound("Workspace of the Connection".into()));
		}
		Ok(())
	}

	/// A person has given the key, for these hosts, or has signed in.
	pub fn connect(
		&mut self,
		person: IdentityId,
		id: ConnectionId,
		destinations: Option<BTreeSet<String>>,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.administrates(person)?;
		let known = self.registry.connection(id)?;
		if known.scope.revoked_at.is_some() {
			return Err(Error::Conflict("the Connection was revoked".into()));
		}
		let destinations = match destinations {
			Some(hosts) => normalize_all(&hosts)?,
			None => known.scope.destinations.clone(),
		};
		self.check_scope(
			&destinations,
			&known.scope.operations,
			&known.scope.workspace_scope,
		)?;
		let connection = self
			.registry
			.connections
			.get_mut(&id)
			.expect("just read the Connection");
		connection.scope.destinations = destinations;
		connection.state = ConnectionState::Active;
		connection.updated_at = now;
		Ok(())
	}

	/// See [`TenantConnection::refused`].
	pub fn connection_refused(
		&mut self,
		id: ConnectionId,
		asked: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.registry.connection(id)?;
		let connection = self
			.registry
			.connections
			.get_mut(&id)
			.expect("just read the Connection");
		connection.refused(asked, now);
		Ok(())
	}

	/// Its calls stop at once: each one reads the Connection again. What still waits for it in a
	/// Workspace ends with [`apply_tenant_changes`].
	///
	/// [`apply_tenant_changes`]: crate::coordination::WorkspaceState::apply_tenant_changes
	pub fn revoke_connection(
		&mut self,
		person: IdentityId,
		id: ConnectionId,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.administrates(person)?;
		self.registry.connection(id)?;
		let connection = self
			.registry
			.connections
			.get_mut(&id)
			.expect("just read the Connection");
		connection.scope.revoked_at.get_or_insert(now);
		connection.state = ConnectionState::Revoked;
		connection.updated_at = now;
		Ok(())
	}

	/// Whoever saves a Model answers for its payer: the plan is the person's own.
	fn check_model(
		&self,
		person: IdentityId,
		name: &str,
		definition: &ModelConfig,
		connection: Option<ConnectionId>,
	) -> Result<()> {
		check_name("A Model", name)?;
		if definition.model_id.trim().is_empty()
			|| definition.provider_credential.is_some() != connection.is_some()
		{
			return Err(Error::Invalid(
				"A Model needs the provider's name for it and the Connection that pays".into(),
			));
		}
		if definition.uses_plan_connection() {
			Scope::of(&self.tenant, person)?;
		}
		if let Some(id) = connection {
			self.registry
				.connection(id)?
				.scope
				.allows(INFERENCE, &endpoint_host(&definition.endpoint)?)
				.map_err(aidash_domain::Error::from)?;
		}
		definition.validate_provider_grant()?;
		definition.validate_direct_usage()?;
		definition.validate_plan_usage()?;
		definition.validate_provider_route()?;
		definition.validate_wire_api()?;
		definition.validate_model_variant()?;
		definition.validate_model_family()?;
		definition.validate_cache_mode()?;
		definition.validate_compaction_threshold()?;
		Ok(())
	}

	pub fn register_model(
		&mut self,
		person: IdentityId,
		name: String,
		definition: ModelConfig,
		connection: Option<ConnectionId>,
		now: DateTime<Utc>,
	) -> Result<TenantModel> {
		self.administrates(person)?;
		self.check_model(person, &name, &definition, connection)?;
		if self.registry.model_named(&name).is_some() {
			return Err(Error::Conflict("Model already exists".into()));
		}
		let model = TenantModel {
			id: Uuid::new_v4(),
			tenant_id: self.tenant.id,
			name,
			connection_id: connection,
			definition,
			enabled: true,
			created_by: Some(person),
			created_at: now,
		};
		self.registry.models.insert(model.id, model.clone());
		Ok(model)
	}

	/// Agents name a Model by its id, so they follow it when it changes.
	pub fn save_model(
		&mut self,
		person: IdentityId,
		draft: &ModelDraft,
		now: DateTime<Utc>,
	) -> Result<TenantModel> {
		self.administrates(person)?;
		let (name, definition) = (
			draft.label.trim().to_owned(),
			draft.definition(&self.registry)?,
		);
		let Some(id) = self.registry.model_named(&name).map(|model| model.id) else {
			return self.register_model(person, name, definition, draft.connection(), now);
		};
		self.check_model(person, &name, &definition, draft.connection())?;
		let model = self
			.registry
			.models
			.get_mut(&id)
			.expect("just found the Model");
		model.definition = definition;
		model.connection_id = draft.connection();
		model.enabled = true;
		Ok(model.clone())
	}

	/// Runs on it wait until somebody saves a Model of that name again.
	pub fn disable_model(&mut self, person: IdentityId, id: Uuid) -> Result<()> {
		self.administrates(person)?;
		self.registry.model(id)?;
		self.registry
			.models
			.get_mut(&id)
			.expect("just read the Model")
			.enabled = false;
		if self.registry.operator.tenant == Some(id) {
			self.registry.operator.tenant = None;
		}
		Ok(())
	}

	/// Let a Model of the Tenant answer in the Configurator, or leave that to the accounts that are
	/// connected.
	pub fn set_configurator_model(
		&mut self,
		person: IdentityId,
		model: Option<Uuid>,
	) -> Result<()> {
		self.administrates(person)?;
		if let Some(model_id) = model {
			let engine = AgentEngine::InternalModel { model_id };
			self.registry
				.check_engine(&self.tenant, self.offering, self.isolation, &engine)?;
		}
		self.registry.operator.tenant = model;
		Ok(())
	}

	pub fn save_skill(
		&mut self,
		person: IdentityId,
		definition: Entry,
		now: DateTime<Utc>,
	) -> Result<TenantSkill> {
		self.administrates(person)?;
		if definition.kind != "skill" {
			return Err(Error::Invalid("Expected a Skill".into()));
		}
		rules::validate_metadata(&definition, true)?;
		rules::validate_skill(&definition)?;
		let key = format!("{}@{}", definition.id, definition.version);
		if self.registry.skills.contains_key(&key) {
			return Err(Error::Conflict("Skill version already exists".into()));
		}
		let saved = TenantSkill {
			id: Uuid::new_v4(),
			tenant_id: self.tenant.id,
			sha256: rules::digest(&definition.config),
			definition,
			enabled: true,
			saved_by: person,
			created_at: now,
		};
		self.registry.skills.insert(key, saved.clone());
		Ok(saved)
	}

	/// The first version of a Skill, or the next one of the Skill with this name.
	pub fn write_skill(
		&mut self,
		person: IdentityId,
		draft: SkillDraft,
		now: DateTime<Utc>,
	) -> Result<TenantSkill> {
		check_name("A Skill", &draft.name)?;
		let name = draft.name.trim();
		let (id, version) = match self
			.registry
			.current_skills()
			.into_iter()
			.find(|skill| named(&skill.definition.name, name))
		{
			Some(former) => {
				let mut version = semver::Version::parse(&former.definition.version)
					.map_err(|_| Error::Conflict("the Skill's version cannot be raised".into()))?;
				version.minor += 1;
				version.patch = 0;
				(former.definition.id.clone(), version.to_string())
			}
			None => (Uuid::new_v4().to_string(), "1.0.0".into()),
		};
		let definition = serde_json::from_value(json!({
			"id": id,
			"version": version,
			"kind": "skill",
			"name": {"en": name},
			"description": {"en": draft.description},
			"config": {"instructions": draft.instructions},
		}))?;
		self.save_skill(person, definition, now)
	}

	/// Agents that pinned it can no longer load it.
	pub fn disable_skill(&mut self, person: IdentityId, id: Uuid) -> Result<()> {
		self.administrates(person)?;
		self.registry
			.skills
			.values_mut()
			.find(|skill| skill.id == id)
			.ok_or_else(|| Error::NotFound("Skill".into()))?
			.enabled = false;
		Ok(())
	}

	/// Whether everything an Agent pins is in the Registry and may be used.
	fn check_agent(&self, definition: &NewSpecialist) -> Result<()> {
		let pin = &definition.agent;
		check_name("An Agent", &definition.name)?;
		if pin.agent_id.trim().is_empty()
			|| is_host_agent(&pin.agent_id)
			|| pin.agent_version.trim().is_empty()
			|| pin.agent_version == "latest"
			|| definition.instructions.trim().is_empty()
		{
			return Err(Error::Invalid(
				"An Agent needs a pinned version, a name and instructions".into(),
			));
		}
		if self.registry.agents.contains_key(pin) {
			return Err(Error::Conflict("Agent version already exists".into()));
		}
		self.registry.check_engine(
			&self.tenant,
			self.offering,
			self.isolation,
			&definition.engine,
		)?;
		let WorkingSet {
			skills,
			plugins,
			connections,
			..
		} = &definition.uses;
		for key in skills {
			if !self.registry.skills.get(key).is_some_and(|s| s.enabled) {
				return Err(Error::NotFound(format!("Skill {key}")));
			}
		}
		for id in plugins {
			let enabled = id
				.parse()
				.is_ok_and(|id: PluginId| self.registry.enabled_plugins.contains(&id));
			if !enabled {
				return Err(Error::NotFound(format!("enabled Plugin {id}")));
			}
		}
		for id in connections {
			let conn = self.registry.connection(*id)?;
			if conn.scope.revoked_at.is_some() {
				return Err(Error::Conflict("the Connection was revoked".into()));
			}
			if conn.scope.operations.contains(IMAGE_IMPORT) {
				return Err(Error::Invalid(
					"An Agent cannot bind a Connection reserved for `image_import`".into(),
				));
			}
		}
		Ok(())
	}

	pub fn register_agent(
		&mut self,
		person: IdentityId,
		definition: NewSpecialist,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		self.insert_agent(person, definition, Default::default(), None, now)
	}

	/// The first version of an Agent, or the next one of the Agent with this name.
	pub fn save_agent(
		&mut self,
		person: IdentityId,
		draft: AgentDraft,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		self.administrates(person)?;
		let name = draft.name.trim().to_owned();
		let former = self
			.registry
			.current_agents()
			.into_iter()
			.find(|agent| agent.definition.name == name)
			.map(|agent| agent.definition.agent.clone());
		let agent = match former {
			Some(former) => AgentRef {
				agent_version: self.next_version(&former),
				agent_id: former.agent_id,
			},
			None => AgentRef {
				agent_id: Uuid::new_v4().to_string(),
				agent_version: "1".into(),
			},
		};
		let mut uses = WorkingSet {
			base_image: draft.base_image,
			plugins: draft.plugin_ids.iter().map(PluginId::to_string).collect(),
			..WorkingSet::default()
		};
		for id in &draft.skill_ids {
			let (key, _) = self
				.registry
				.skills
				.iter()
				.find(|(_, skill)| skill.id == *id && skill.enabled)
				.ok_or_else(|| Error::NotFound(format!("Skill {id}")))?;
			uses.skills.insert(key.clone());
		}
		// The Agent may call whatever else the Connection behind its engine is for.
		uses.connections.extend(match &draft.engine {
			AgentEngine::InternalModel { model_id } => {
				self.registry.model(*model_id)?.connection_id
			}
			AgentEngine::ExternalAcp { connection_id, .. } => *connection_id,
		});
		self.insert_agent(
			person,
			NewSpecialist {
				agent,
				name,
				instructions: draft.instructions,
				engine: draft.engine,
				uses,
			},
			(draft.description, draft.removed_default_tools),
			None,
			now,
		)
	}

	fn next_version(&self, former: &AgentRef) -> String {
		let taken = |version: &str| {
			self.registry.agents.contains_key(&AgentRef {
				agent_id: former.agent_id.clone(),
				agent_version: version.into(),
			})
		};
		let mut next = former.agent_version.parse::<u64>().map_or(2, |n| n + 1);
		while taken(&next.to_string()) {
			next += 1;
		}
		next.to_string()
	}

	/// Keep a Task's specialist for other Tasks. Its Workspace has checked who saves it
	/// ([`export_specialist`](crate::coordination::WorkspaceState::export_specialist)).
	pub fn register_specialist(
		&mut self,
		person: IdentityId,
		definition: NewSpecialist,
		created_by_run_id: RunId,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		if let Some(saved) = self.registry.agents.get(&definition.agent)
			&& saved.created_by_run_id == Some(created_by_run_id)
		{
			return Ok(definition.agent);
		}
		self.insert_agent(
			person,
			definition,
			Default::default(),
			Some(created_by_run_id),
			now,
		)
	}

	fn insert_agent(
		&mut self,
		person: IdentityId,
		definition: NewSpecialist,
		(description, removed_default_tools): (String, BTreeSet<String>),
		created_by_run_id: Option<RunId>,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		self.administrates(person)?;
		self.check_agent(&definition)?;
		let pin = definition.agent.clone();
		self.registry.agents.insert(
			pin.clone(),
			TenantAgent {
				id: Uuid::new_v4(),
				tenant_id: self.tenant.id,
				definition,
				description,
				removed_default_tools,
				created_by_run_id,
				saved_by: person,
				created_at: now,
			},
		);
		Ok(pin)
	}

	/// All versions go. A Run of one of them has nothing left to work by and fails.
	pub fn remove_agent(&mut self, person: IdentityId, agent_id: &str) -> Result<()> {
		self.administrates(person)?;
		let before = self.registry.agents.len();
		self.registry
			.agents
			.retain(|pin, _| pin.agent_id != agent_id);
		if self.registry.agents.len() == before {
			return Err(Error::NotFound("Agent".into()));
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
