//! The Tenant Configurator: an assistant with which administrators set their Tenant up (ADR 0151,
//! ADR 0292).
//!
//! It works in the Tenant and in no Workspace. Its turns are no Tasks, no Run can read them and
//! Dreaming learns nothing from them. What it changes it changes under the authority of the person
//! it answers, and the message that holds the change names that person.
//!
//! Three things it can only ask a person for, with an [`ActionCard`]. None of its tools has a place
//! for them: a Secret or the hosts that one goes to, the signing secret of a webhook, and the
//! deletion of a Workspace or of the Tenant.
use crate::{
	Error, OutsideTx, Result,
	coordination::Spending,
	plugins::{PluginRepository, PluginTrialHost},
	ports::{ModelProvider, TenantRepository, WorkspaceRepository},
	registry::Subscription,
	script_tools::{ScriptRepository, ScriptRunner},
	tenants::TenantState,
};
use aidash_domain::{
	AgentEngine, TenantAccess, TenantId, TenantKind, WorkspaceId,
	budgets::BudgetMonth,
	external_agent::Harness,
	ids::{AttemptId, ConnectionId, DutyId, IdentityId},
	model::ModelConfig,
	provider::usage::ReportedUsage,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};
use uuid::Uuid;

mod commands;
mod diff;
mod tools;
mod turn;
mod view;
pub use diff::{Change, ConfiguratorDiff, DiffField, TargetKind};
pub use tools::catalog;

/// After this a turn was lost, not slow. Clients wait for as long.
pub const TURN_LIMIT: Duration = Duration::minutes(15);
pub const MAX_PROMPT_CHARS: usize = 16_000;
const MAX_TITLE_CHARS: usize = 80;
const CUT_OFF: &str = "This turn was cut off before it was over.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfiguratorSession {
	pub id: Uuid,
	pub tenant_id: TenantId,
	/// Empty until the first prompt gives it one.
	pub title: String,
	pub created_by: IdentityId,
	/// `None` leaves the choice to Aidash.
	pub selected_engine: Option<AgentEngine>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorAuthorKind")]
pub enum AuthorKind {
	Person,
	Configurator,
	/// Aidash itself, where no engine had a part in the answer.
	System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConfiguratorMessage {
	pub id: Uuid,
	pub session_id: Uuid,
	pub sequence: u64,
	pub author_kind: AuthorKind,
	/// Who wrote it, or for whom the Configurator acted.
	pub author_id: Option<IdentityId>,
	pub body: String,
	pub tool_calls: Vec<ConfiguratorToolCall>,
	pub diffs: Vec<ConfiguratorDiff>,
	pub action_cards: Vec<ActionCard>,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorToolStatus")]
pub enum ToolStatus {
	Succeeded,
	Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConfiguratorToolCall {
	pub id: Uuid,
	pub name: String,
	/// Empty if they did not fit the tool. What was wrong in them may have been a Secret.
	pub arguments: Map<String, Value>,
	pub status: ToolStatus,
	/// What it answered, or why it refused.
	pub result: Value,
	pub started_at: DateTime<Utc>,
	pub finished_at: DateTime<Utc>,
}

/// What only a person can do. The Configurator can ask for it, no more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorActionCard")]
pub enum ActionCard {
	/// Give a Connection its key. The person sends it to the server directly, with the hosts it may
	/// go to.
	SecretInput {
		connection_id: ConnectionId,
		name: String,
		provider: String,
		suggested_hosts: BTreeSet<String>,
	},
	/// Make a new signing secret for the webhook of a Duty, and see it once.
	IssueWebhookSecret {
		workspace_id: WorkspaceId,
		duty_id: DutyId,
	},
	ConfirmPurge {
		target_kind: PurgeTarget,
		target_id: Uuid,
		label: String,
	},
	/// Set up the first engine.
	BootstrapConnection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorPurgeTarget")]
pub enum PurgeTarget {
	Tenant,
	Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConfiguratorEngineOption")]
pub struct EngineOption {
	pub engine: AgentEngine,
	/// What people call it.
	pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConfiguratorStatus")]
pub struct Status {
	pub ready: bool,
	/// No engine can answer yet, so a person has to connect the first provider.
	pub bootstrap_required: bool,
	pub tenant_kind: TenantKind,
	pub available_engines: Vec<EngineOption>,
	pub default_engine: Option<EngineOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConfiguratorSessionDetail")]
pub struct SessionDetail {
	pub session: ConfiguratorSession,
	pub messages: Vec<ConfiguratorMessage>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "NewConfiguratorSession")]
pub struct NewSession {
	#[serde(default)]
	pub title: Option<String>,
	#[serde(default)]
	pub selected_engine: Option<AgentEngine>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "NewConfiguratorMessage")]
pub struct NewPrompt {
	pub prompt: String,
	/// The session stays on it from now on.
	#[serde(default)]
	pub selected_engine: Option<AgentEngine>,
}

/// What a running turn tells, in the order in which it happens.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum ConfiguratorEvent {
	ToolStart {
		id: Uuid,
		name: String,
		arguments: Map<String, Value>,
		started_at: DateTime<Utc>,
	},
	ToolEnd {
		id: Uuid,
		status: ToolStatus,
		result: Value,
		finished_at: DateTime<Utc>,
	},
	/// More of the answer. The texts follow each other without anything between them.
	Delta {
		text: String,
	},
	Diff(ConfiguratorDiff),
	ActionCard(ActionCard),
	/// The answer as the session keeps it. It ends the turn.
	Message(ConfiguratorMessage),
}

pub trait ConfiguratorProgressSink: Send + Sync {
	/// Never blocks the turn, which goes on when nobody watches.
	fn offer(&self, event: ConfiguratorEvent);
}

/// One session as the repository stores and locks it.
#[derive(Debug, Clone, PartialEq)]
pub struct Conversation {
	pub session: ConfiguratorSession,
	pub messages: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
	pub message: ConfiguratorMessage,
	/// How the answer came about. A person's message has none.
	pub turn: Option<Turn>,
}

/// The making of one answer, and what its model calls cost.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
	/// `None` while it goes on.
	pub ended_at: Option<DateTime<Utc>>,
	/// What people call the engine, if one had a part in it.
	pub engine: Option<String>,
	pub spending: Spending,
}

impl Entry {
	fn is_running(&self) -> bool {
		self.turn
			.as_ref()
			.is_some_and(|turn| turn.ended_at.is_none())
	}

	fn add_text(&mut self, text: &str) {
		let body = &mut self.message.body;
		if !body.is_empty() && !text.is_empty() {
			body.push_str("\n\n");
		}
		body.push_str(text);
	}

	/// End a turn whose process is gone.
	fn end_lost(&mut self, now: DateTime<Utc>) {
		if self.is_running() && now - self.message.created_at >= TURN_LIMIT {
			self.add_text(CUT_OFF);
			self.turn.as_mut().expect("a running turn").ended_at = Some(now);
		}
	}
}

impl Conversation {
	/// What the turns that began this month cost.
	pub fn spending(&self, now: DateTime<Utc>) -> Spending {
		let month = BudgetMonth::of(now);
		self.messages
			.iter()
			.filter(|entry| BudgetMonth::of(entry.message.created_at) == month)
			.filter_map(|entry| entry.turn.as_ref())
			.map(|turn| turn.spending)
			.fold(Spending::default(), Spending::and)
	}

	/// The session as people read it. An answer appears when it is over: until then the prompt is
	/// the last message, by which clients tell that somebody is still at it.
	fn detail(mut self, now: DateTime<Utc>) -> SessionDetail {
		for entry in &mut self.messages {
			entry.end_lost(now);
		}
		SessionDetail {
			session: self.session,
			messages: self
				.messages
				.into_iter()
				.filter(|entry| !entry.is_running())
				.map(|entry| entry.message)
				.collect(),
		}
	}
}

/// Sessions are rows of the Tenant. Nothing under the scope of a Workspace can reach them.
#[async_trait]
pub trait ConfiguratorRepository: Send + Sync {
	async fn sessions(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> Result<Vec<ConfiguratorSession>>;
	/// Store the new session that `open` makes under the Tenant's lock.
	async fn open_session(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		open: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> Result<ConfiguratorSession> + Send,
	) -> Result<ConfiguratorSession>;
	/// Like [`TenantRepository::transact_tenant`], with one session of the Tenant beside it. Both
	/// are committed together or not at all, and [`TenantState::spending`] has in it what
	/// [`Conversation::spending`] says of every session.
	async fn transact_session<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		session: Uuid,
		change: impl for<'a> FnOnce(
			&'a mut TenantState,
			&'a mut Conversation,
			DateTime<Utc>,
		) -> Result<T>
		+ Send,
	) -> Result<T>;
	/// Look at one session and its Tenant and change nothing, as
	/// [`TenantRepository::read_tenant`] does.
	async fn read_session<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		session: Uuid,
		inspect: impl for<'a> FnOnce(&'a TenantState, &'a Conversation, DateTime<Utc>) -> Result<T>
		+ Send,
	) -> Result<T> {
		self.transact_session(outside, tenant, session, |state, conversation, now| {
			inspect(state, conversation, now)
		})
		.await
	}
	/// What the sign-ins of the Tenant's people told about them.
	async fn people(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> Result<BTreeMap<IdentityId, Person>>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Person {
	pub display_name: Option<String>,
	pub email: Option<String>,
}

/// A model that the deployment gives to every Configurator and pays for.
#[derive(Debug, Clone)]
pub struct SystemModel {
	pub id: Uuid,
	pub label: String,
	pub definition: ModelConfig,
}

impl SystemModel {
	fn engine(&self) -> AgentEngine {
		AgentEngine::InternalModel { model_id: self.id }
	}
}

/// Who pays for the model calls of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPayer {
	Deployment,
	/// The key of this Connection. It goes to `destination` and nowhere else.
	Connection {
		id: ConnectionId,
		destination: String,
	},
	/// The account of the one person of a Personal Tenant.
	Subscription(Subscription),
	/// The endpoint asks for no key.
	Nobody,
}

/// What an engine is asked for within a turn.
#[derive(Debug, Clone)]
pub struct EngineCall {
	pub tenant_id: TenantId,
	/// Whose turn it is.
	pub person: IdentityId,
	pub attempt: AttemptId,
	pub payer: TurnPayer,
}

/// The Tenant's Models in no Workspace. An adapter reads the current rights to the credential when
/// a request leaves.
#[async_trait]
pub trait ConfiguratorModels: Send + Sync {
	async fn bind(
		&self,
		outside: &mut OutsideTx,
		call: EngineCall,
		definition: &ModelConfig,
	) -> Result<Arc<dyn ModelProvider>>;
}

/// The tools of one turn, for an engine that runs its own loop.
#[async_trait]
pub trait ConfiguratorTools: Send + Sync {
	/// The whole answer is for the engine: a refusal is a result as well. An error ends the turn.
	async fn call(&self, outside: &mut OutsideTx, name: String, arguments: Value) -> Result<Value>;
}

pub struct AgentPrompt {
	pub harness: Harness,
	pub model: Option<String>,
	pub instructions: String,
	/// What was said before, and the new prompt as the last part.
	pub prompt: String,
}

/// External Agents in no Workspace. They get no files and no tools but those of [`catalog`].
#[async_trait]
pub trait ConfiguratorAgents: Send + Sync {
	/// Run one whole turn. `say` takes the answer as it grows.
	async fn answer(
		&self,
		outside: &mut OutsideTx,
		call: EngineCall,
		prompt: AgentPrompt,
		tools: &dyn ConfiguratorTools,
		say: &(dyn Fn(String) + Send + Sync),
	) -> Result<ReportedUsage>;
}

pub struct Configurator<'a, R> {
	pub repository: &'a R,
	pub models: &'a dyn ConfiguratorModels,
	/// `None` where the deployment runs no External Agent outside a Workspace.
	pub agents: Option<&'a dyn ConfiguratorAgents>,
	pub system: Option<SystemModel>,
	pub plugins: &'a dyn PluginRepository,
	pub trials: &'a dyn PluginTrialHost,
	pub scripts: &'a dyn ScriptRepository,
	pub runner: &'a dyn ScriptRunner,
}

/// Every use of the Configurator asks this again, also within a turn.
fn administrator(state: &TenantState, person: IdentityId) -> Result<TenantAccess> {
	let access = state.access(person)?;
	access.require_administrator(state.tenant.id)?;
	Ok(access)
}

impl<R: TenantRepository + WorkspaceRepository + ConfiguratorRepository> Configurator<'_, R> {
	async fn access(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<TenantAccess> {
		self.repository
			.read_tenant(outside, tenant, |state, _| administrator(state, person))
			.await
	}

	pub async fn status(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<Status> {
		let (tenant_kind, available_engines) = self
			.repository
			.read_tenant(outside, tenant, |state, _| {
				administrator(state, person)?;
				Ok((state.tenant.kind, self.engines(state)))
			})
			.await?;
		Ok(Status {
			ready: !available_engines.is_empty(),
			bootstrap_required: available_engines.is_empty(),
			tenant_kind,
			default_engine: available_engines.first().cloned(),
			available_engines,
		})
	}

	/// All administrators see all sessions, since what was done in them is the Tenant's.
	pub async fn sessions(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<Vec<ConfiguratorSession>> {
		let by = self.access(outside, tenant, person).await?;
		self.repository.sessions(outside, by).await
	}

	pub async fn open(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		new: NewSession,
	) -> Result<SessionDetail> {
		let title = new.title.map_or_else(String::new, |title| title_of(&title));
		let session = self
			.repository
			.open_session(outside, tenant, |state, now| {
				administrator(state, person)?;
				if let Some(engine) = &new.selected_engine {
					self.require_engine(state, engine)?;
				}
				Ok(ConfiguratorSession {
					id: Uuid::now_v7(),
					tenant_id: tenant,
					title,
					created_by: person,
					selected_engine: new.selected_engine,
					created_at: now,
					updated_at: now,
				})
			})
			.await?;
		Ok(SessionDetail {
			session,
			messages: Vec::new(),
		})
	}

	pub async fn detail(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
	) -> Result<SessionDetail> {
		self.repository
			.read_session(outside, tenant, session, |state, conversation, now| {
				administrator(state, person)?;
				Ok(conversation.clone().detail(now))
			})
			.await
	}

	/// The engines that could answer now. Without a choice the first one does: what the deployment
	/// gives comes before what the Tenant set up, and that in the order in which it did.
	fn engines(&self, state: &TenantState) -> Vec<EngineOption> {
		let registry = &state.registry;
		let system = self.system.iter().map(|model| EngineOption {
			engine: model.engine(),
			label: model.label.clone(),
		});
		let mut models: Vec<_> = registry.models.values().collect();
		models.sort_by_key(|model| (model.created_at, model.id));
		let mut own: Vec<_> = models
			.into_iter()
			.map(|model| EngineOption {
				engine: AgentEngine::InternalModel { model_id: model.id },
				label: model.name.clone(),
			})
			.collect();
		if self.agents.is_some() {
			own.extend(registry.subscriptions.iter().filter_map(|signed_in| {
				let Subscription::ExternalAgent(harness) = signed_in else {
					return None;
				};
				Some(EngineOption {
					engine: AgentEngine::ExternalAcp {
						harness: *harness,
						model: None,
						connection_id: None,
					},
					label: harness.as_str().into(),
				})
			}));
			own.extend(
				registry
					.current_agents()
					.into_iter()
					.map(|agent| &agent.definition)
					.filter(|agent| matches!(agent.engine, AgentEngine::ExternalAcp { .. }))
					.map(|agent| EngineOption {
						engine: agent.engine.clone(),
						label: agent.name.clone(),
					}),
			);
		}
		let mut known = BTreeSet::new();
		own.retain(|option| {
			registry
				.admit_engine(&state.tenant, state.offering, None, &option.engine)
				.is_ok() && known.insert(option.engine.clone())
		});
		system.chain(own).collect()
	}

	fn require_engine(&self, state: &TenantState, engine: &AgentEngine) -> Result<()> {
		// The deployment's model answers until whoever pays for `engine` is connected.
		let is_covered = || {
			let registry = &state.registry;
			self.system.is_some()
				&& registry
					.check_engine(&state.tenant, state.offering, engine)
					.is_ok()
		};
		if self.engines(state).iter().any(|o| o.engine == *engine) || is_covered() {
			return Ok(());
		}
		Err(Error::Conflict(
			"The chosen engine cannot answer now. Choose another one.".into(),
		))
	}
}

/// The first line of `text`, as far as it fits a list of sessions.
fn title_of(text: &str) -> String {
	let line: String = text
		.trim()
		.lines()
		.next()
		.unwrap_or_default()
		.chars()
		.filter(|c| !c.is_control())
		.collect();
	match line.char_indices().nth(MAX_TITLE_CHARS) {
		Some((end, _)) => format!("{}…", line[..end].trim_end()),
		None => line,
	}
}

#[cfg(test)]
mod tests;
