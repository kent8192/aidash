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
	provider_access::ConfiguratorTurn,
	registry::{INFERENCE, Subscription, inference_host},
	script_tools::{ScriptRepository, ScriptRunner},
	tenants::TenantState,
};
use aidash_domain::{
	ForbiddenReason, TenantAccess, TenantId, TenantKind, WorkspaceId,
	budgets::BudgetMonth,
	ids::{AttemptId, ConnectionId, DutyId, IdentityId},
	model::ModelConfig,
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
mod drafts;
mod engines;
mod tools;
mod turn;
mod view;
pub use diff::{Change, ConfiguratorDiff, DiffField, TargetKind};
pub use engines::{Engine, EnginePayer, PayerLoss};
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
	/// Those who may pay for the answers of this session when whoever comes before them cannot.
	pub approved_payers: BTreeSet<EnginePayer>,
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
	/// What answered last in it. A person's message has none.
	pub engine: Option<Engine>,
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
	/// Agree that `to` pays for the answers of this session when `from` cannot.
	ApprovePayer {
		from: EnginePayer,
		to: Engine,
		reason: PayerLoss,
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
#[schemars(rename = "ConfiguratorStatus")]
pub struct Status {
	pub ready: bool,
	pub tenant_kind: TenantKind,
	/// What answers the next prompt. Aidash chooses it, nobody else.
	pub engine: Option<Engine>,
	/// What the operator of the deployment calls the model that they pay for here.
	pub deployment_model: Option<String>,
	/// The Model that an administrator set for the Configurator.
	pub tenant_model_id: Option<Uuid>,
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
}

/// What a person says next: a prompt, or their answer to an [`ActionCard::ApprovePayer`].
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
#[schemars(rename = "NewConfiguratorMessage")]
pub enum NewPrompt {
	Prompt {
		prompt: String,
	},
	/// Go on with the last prompt, now that this one pays.
	Approval {
		approve: EnginePayer,
	},
}

/// Which Model of the Tenant answers in the Configurator. `None` leaves it to the accounts that are
/// connected.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ConfiguratorModelChoice")]
pub struct ModelChoice {
	pub model_id: Option<Uuid>,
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

	fn require_going_on(&self, now: DateTime<Utc>) -> Result<()> {
		if !self.is_running() || now - self.message.created_at >= TURN_LIMIT {
			return Err(Error::Conflict("This turn took too long.".into()));
		}
		Ok(())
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
	pub turn: ConfiguratorTurn,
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

pub struct Configurator<'a, R> {
	pub repository: &'a R,
	pub models: &'a dyn ConfiguratorModels,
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

/// Whether a call for `person` may still leave, at `host` with the key of the Connection if one
/// pays for it. Ask before each call.
pub fn admit_call(
	state: &TenantState,
	person: IdentityId,
	key: Option<(ConnectionId, &str)>,
) -> Result<()> {
	administrator(state, person)?;
	let Some((id, host)) = key else {
		return Ok(());
	};
	let connection = state.registry.connection(id)?;
	connection
		.scope
		.allows(INFERENCE, host)
		.map_err(aidash_domain::Error::from)?;
	if !connection.is_active() {
		return Err(Error::ProviderUnbound {
			provider: connection.provider.clone(),
		});
	}
	Ok(())
}

/// Whether `turn` is still under way and may spend the key that all of `connections` hand out, at
/// the provider of one of them. No signature tells a broker either of them, so it asks before it
/// lends the key.
pub async fn admit_turn(
	repository: &impl ConfiguratorRepository,
	outside: &mut OutsideTx,
	tenant: TenantId,
	turn: ConfiguratorTurn,
	connections: Vec<ConnectionId>,
) -> Result<()> {
	// It asks every second, so this must not wait for the Runs at work.
	repository
		.read_session(
			outside,
			tenant,
			turn.session,
			move |state, conversation, now| {
				let entry = conversation.entry(turn.message)?;
				entry.require_going_on(now)?;
				let refused = || Error::ForbiddenBecause(ForbiddenReason::WrongScope);
				let person = entry.message.author_id.ok_or_else(refused)?;
				let may_pay = |id: ConnectionId| {
					let provider = &state.registry.connection(id)?.provider;
					let host = inference_host(provider).ok_or_else(refused)?;
					admit_call(state, person, Some((id, host)))
				};
				if connections.into_iter().any(|id| may_pay(id).is_ok()) {
					return Ok(());
				}
				Err(refused())
			},
		)
		.await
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
		self.repository
			.read_tenant(outside, tenant, |state, _| {
				administrator(state, person)?;
				Ok(status_of(state))
			})
			.await
	}

	pub async fn choose_model(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		choice: ModelChoice,
	) -> Result<Status> {
		self.repository
			.transact_tenant(outside, tenant, |state, _| {
				state.set_configurator_model(person, choice.model_id)?;
				Ok(status_of(state))
			})
			.await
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
				Ok(ConfiguratorSession {
					id: Uuid::now_v7(),
					tenant_id: tenant,
					title,
					created_by: person,
					approved_payers: BTreeSet::new(),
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
}

fn status_of(state: &TenantState) -> Status {
	let engine = engines::candidates(state).first().map(|one| one.engine(0));
	let operator = &state.registry.operator;
	Status {
		ready: engine.is_some(),
		tenant_kind: state.tenant.kind,
		engine,
		deployment_model: operator.deployment.as_ref().map(|lent| lent.label.clone()),
		tenant_model_id: operator.tenant,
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
