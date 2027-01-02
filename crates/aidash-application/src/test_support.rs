//! Transactional adapters for downstream contract tests. No process-global state.
use crate::{
	Error, OutsideTx, Result,
	configurator::{
		AuthorKind, ConfiguratorMessage, ConfiguratorRepository, ConfiguratorSession, Conversation,
		Entry, Person, Turn,
	},
	coordination::{Spending, WorkspaceState},
	ports::{TenantRepository, WorkerScan, WorkspaceRepository},
	provider_access::ConfiguratorTurn,
	registry::INFERENCE,
	tenants::{TenantDirectory, TenantState},
};
use aidash_domain::{
	AgentEngine, RunAuthority, Tenant, TenantAccess, TenantId, TenantKind, TenantMembership,
	TenantSlug, Workspace, WorkspaceId, WorkspaceSlug,
	ids::{ConnectionId, IdentityId},
	model::ModelConfig,
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{
		Arc, Mutex, MutexGuard,
		atomic::{AtomicUsize, Ordering},
	},
};
use uuid::Uuid;

/// Tenants and Workspaces under one lock. Each transaction sees what the others have committed and
/// writes only what it may write in its scope.
pub struct MemoryRepository {
	inner: Mutex<Rows>,
	exclusive: AtomicUsize,
}

struct Rows {
	tenants: BTreeMap<TenantId, TenantState>,
	workspaces: BTreeMap<WorkspaceId, WorkspaceState>,
	conversations: BTreeMap<Uuid, Conversation>,
	people: BTreeMap<IdentityId, Person>,
	/// The Workspace that the repository was made with.
	first: Option<WorkspaceId>,
	now: DateTime<Utc>,
}

impl Rows {
	fn spending(&self, tenant: TenantId) -> Spending {
		let configurator = self
			.conversations
			.values()
			.filter(|conversation| conversation.session.tenant_id == tenant)
			.map(|conversation| conversation.spending(self.now));
		self.workspaces
			.values()
			.filter(|state| state.workspace.tenant_id == tenant)
			.map(|state| state.spending(self.now))
			.chain(configurator)
			.fold(Spending::default(), Spending::and)
	}

	fn tenant(&self, id: TenantId) -> Result<TenantState> {
		let mut state = self
			.tenants
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("Tenant".into()))?;
		state.spending = self.spending(id);
		state.workspaces = self
			.workspaces
			.values()
			.filter(|state| state.workspace.tenant_id == id)
			.map(|state| (state.workspace.id, state.workspace.clone()))
			.collect();
		Ok(state)
	}

	fn commit_tenant(&mut self, mut state: TenantState) {
		for workspace in std::mem::take(&mut state.workspaces).into_values() {
			let stored = self.workspaces.entry(workspace.id).or_insert_with(|| {
				let mut ws = WorkspaceState::new(state.tenant.clone(), workspace.clone());
				ws.isolation = state.isolation;
				ws
			});
			assert_eq!(
				stored.workspace, workspace,
				"a Tenant transaction changes no existing Workspace"
			);
		}
		for member in std::mem::take(&mut state.joined) {
			self.workspaces
				.get_mut(&member.workspace_id)
				.expect("the joined Workspace")
				.members
				.insert(member.identity_id, member);
		}
		self.tenants.insert(state.tenant.id, state);
	}

	fn workspace(&self, id: WorkspaceId) -> Result<WorkspaceState> {
		let mut state = self
			.workspaces
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("Workspace".into()))?;
		let tenant = self.tenant(state.workspace.tenant_id)?;
		state.tenant = Arc::new(tenant.tenant);
		state.tenant_members = Arc::new(tenant.members);
		state.registry = Arc::new(tenant.registry);
		state.offering = tenant.offering;
		state.isolation = tenant.isolation;
		Ok(state)
	}
}

impl MemoryRepository {
	pub fn new(state: WorkspaceState) -> Self {
		let repository = Self::empty(state.workspace.created_at);
		let tenant = tenant_of(&state);
		{
			let mut rows = repository.rows();
			rows.first = Some(state.workspace.id);
			rows.workspaces.insert(state.workspace.id, state);
			rows.commit_tenant(tenant);
		}
		repository
	}

	/// Without anybody in it yet.
	pub fn empty(now: DateTime<Utc>) -> Self {
		Self {
			inner: Mutex::new(Rows {
				tenants: BTreeMap::new(),
				workspaces: BTreeMap::new(),
				conversations: BTreeMap::new(),
				people: BTreeMap::new(),
				first: None,
				now,
			}),
			exclusive: AtomicUsize::new(0),
		}
	}

	/// With one Tenant and its Workspaces.
	pub fn of_tenant(state: TenantState) -> Self {
		let repository = Self::empty(state.tenant.created_at);
		repository.rows().commit_tenant(state);
		repository
	}

	fn rows(&self) -> MutexGuard<'_, Rows> {
		self.inner.lock().expect("repository")
	}

	/// How many transactions would have locked a Tenant in the database. A look at a Workspace or a
	/// Tenant is none.
	pub fn exclusive_transactions(&self) -> usize {
		self.exclusive.load(Ordering::SeqCst)
	}

	/// The Workspace that the repository was made with.
	pub fn snapshot(&self) -> WorkspaceState {
		let rows = self.rows();
		rows.workspace(rows.first.expect("a first Workspace"))
			.expect("the first Workspace")
	}

	pub fn workspace(&self, id: WorkspaceId) -> Result<WorkspaceState> {
		self.rows().workspace(id)
	}

	pub fn tenant(&self, id: TenantId) -> Result<TenantState> {
		self.rows().tenant(id)
	}

	/// A Configurator session as it is stored.
	pub fn conversation(&self, id: Uuid) -> Conversation {
		self.rows().conversations[&id].clone()
	}

	pub fn set_time(&self, now: DateTime<Utc>) {
		self.rows().now = now;
	}

	pub fn introduce(&self, id: IdentityId, person: Person) {
		self.rows().people.insert(id, person);
	}
}

#[async_trait::async_trait]
impl WorkspaceRepository for MemoryRepository {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		outside
			.exclusive(async move || {
				self.exclusive.fetch_add(1, Ordering::SeqCst);
				let mut rows = self.rows();
				let mut next = rows.workspace(workspace)?;
				let given = (
					Arc::clone(&next.tenant),
					Arc::clone(&next.tenant_members),
					Arc::clone(&next.registry),
				);
				let before = next.clone();
				let result = change(&mut next, rows.now)?;
				next.note_phase_changes(&before, rows.now);
				if next.workspace.id != workspace {
					return Err(Error::Conflict("Workspace identity changed".into()));
				}
				assert!(
					Arc::ptr_eq(&given.0, &next.tenant)
						&& Arc::ptr_eq(&given.1, &next.tenant_members)
						&& Arc::ptr_eq(&given.2, &next.registry),
					"a Workspace transaction changes nothing of its Tenant"
				);
				rows.workspaces.insert(workspace, next);
				Ok(result)
			})
			.await
	}

	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		outside
			.exclusive(async move || {
				let rows = self.rows();
				let mut state = rows.workspace(workspace)?;
				state.leave_out_conversations();
				inspect(&state, rows.now)
			})
			.await
	}

	async fn package_history(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		limit: usize,
	) -> Result<(Vec<aidash_domain::OsPackageChange>, u32)> {
		self.read_workspace(outside, auth.workspace_id, move |state, now| {
			state.admit(auth, now)?;
			let mut all: Vec<_> = state
				.task(auth.task_id)?
				.package_events
				.iter()
				.filter(|(run_id, _)| *run_id == auth.run_id)
				.map(|(_, change)| change.clone())
				.collect();
			if all.len() > limit {
				let omitted = all.len() - limit;
				all.drain(..omitted);
				Ok((all, u32::try_from(omitted).unwrap_or(u32::MAX)))
			} else {
				Ok((all, 0))
			}
		})
		.await
	}
}

#[async_trait::async_trait]
impl TenantRepository for MemoryRepository {
	async fn transact_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		change: impl for<'a> FnOnce(&'a mut TenantState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		outside
			.exclusive(async move || {
				self.exclusive.fetch_add(1, Ordering::SeqCst);
				let mut rows = self.rows();
				let mut next = rows.tenant(tenant)?;
				let result = change(&mut next, rows.now)?;
				rows.commit_tenant(next);
				Ok(result)
			})
			.await
	}

	async fn read_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		inspect: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		outside
			.exclusive(async move || {
				let rows = self.rows();
				inspect(&rows.tenant(tenant)?, rows.now)
			})
			.await
	}
}

#[async_trait::async_trait]
impl ConfiguratorRepository for MemoryRepository {
	async fn sessions(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> Result<Vec<ConfiguratorSession>> {
		outside
			.exclusive(async move || {
				Ok(self
					.rows()
					.conversations
					.values()
					.map(|conversation| conversation.session.clone())
					.filter(|session| session.tenant_id == by.tenant_id())
					.collect())
			})
			.await
	}

	async fn people(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> Result<BTreeMap<IdentityId, Person>> {
		outside
			.exclusive(async move || {
				let rows = self.rows();
				let members = rows.tenant(by.tenant_id())?.members;
				Ok(rows
					.people
					.iter()
					.filter(|(id, _)| members.contains_key(id))
					.map(|(id, person)| (*id, person.clone()))
					.collect())
			})
			.await
	}

	async fn open_session(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		open: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> Result<ConfiguratorSession> + Send,
	) -> Result<ConfiguratorSession> {
		outside
			.exclusive(async move || {
				let mut rows = self.rows();
				let session = open(&rows.tenant(tenant)?, rows.now)?;
				rows.conversations.insert(
					session.id,
					Conversation {
						session: session.clone(),
						messages: Vec::new(),
					},
				);
				Ok(session)
			})
			.await
	}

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
	) -> Result<T> {
		outside
			.exclusive(async move || {
				let mut rows = self.rows();
				let mut next = rows.tenant(tenant)?;
				let mut conversation = rows
					.conversations
					.get(&session)
					.filter(|conversation| conversation.session.tenant_id == tenant)
					.cloned()
					.ok_or_else(|| Error::NotFound("Configurator session".into()))?;
				let result = change(&mut next, &mut conversation, rows.now)?;
				rows.conversations.insert(session, conversation);
				rows.commit_tenant(next);
				Ok(result)
			})
			.await
	}
}

#[async_trait::async_trait]
impl TenantDirectory for MemoryRepository {
	async fn identity_tenants(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
	) -> Result<Vec<(Tenant, TenantMembership)>> {
		outside
			.exclusive(async move || {
				Ok(self
					.rows()
					.tenants
					.values()
					.filter_map(|state| {
						let member = state.members.get(&person)?;
						Some((state.tenant.clone(), member.clone()))
					})
					.collect())
			})
			.await
	}

	async fn tenant_workspaces(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<Vec<(Workspace, bool)>> {
		outside
			.exclusive(async move || {
				let rows = self.rows();
				let by = rows.tenant(tenant)?.access(person)?;
				let mut known = Vec::new();
				for id in rows.tenant(tenant)?.workspaces.into_keys() {
					let state = rows.workspace(id)?;
					let is_member = state.access(person).is_ok();
					if is_member || by.role().administrates() {
						known.push((state.workspace, is_member));
					}
				}
				Ok(known)
			})
			.await
	}

	async fn workspace_tenant(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
	) -> Result<Option<TenantId>> {
		outside
			.exclusive(async move || {
				Ok(self
					.rows()
					.workspaces
					.get(&workspace)
					.map(|state| state.workspace.tenant_id))
			})
			.await
	}

	async fn invitation_tenant(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> Result<Option<TenantId>> {
		outside
			.exclusive(async move || {
				Ok(self
					.rows()
					.tenants
					.values()
					.find(|state| {
						state
							.invitations
							.values()
							.any(|record| record.token_hash == token_hash)
					})
					.map(|state| state.tenant.id))
			})
			.await
	}

	async fn create_tenant(
		&self,
		outside: &mut OutsideTx,
		tenant: Tenant,
		owner: TenantMembership,
		first: Workspace,
	) -> Result<(Tenant, Workspace)> {
		outside
			.exclusive(async move || {
				let mut rows = self.rows();
				let existing = rows.tenants.values().find(|state| {
					tenant.kind == TenantKind::Personal
						&& state.tenant.kind == TenantKind::Personal
						&& state.tenant.owner_identity_id == tenant.owner_identity_id
				});
				if let Some(existing) = existing {
					let state = rows.tenant(existing.tenant.id)?;
					let oldest = state
						.workspaces
						.into_values()
						.min_by_key(|workspace| (workspace.created_at, workspace.id))
						.expect("a Personal Tenant has a Workspace");
					return Ok((state.tenant, oldest));
				}
				assert_eq!(owner, tenant.owner_membership());
				let mut state = TenantState::new(tenant.clone());
				state.workspaces.insert(first.id, first.clone());
				rows.commit_tenant(state);
				Ok((tenant, first))
			})
			.await
	}

	async fn delete_workspace(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: WorkspaceId,
		person: IdentityId,
	) -> Result<()> {
		outside
			.exclusive(async move || {
				let mut rows = self.rows();
				rows.tenant(tenant)?
					.require_workspace_deletion(person, id)?;
				rows.workspaces.remove(&id);
				Ok(())
			})
			.await
	}

	async fn delete_tenant(
		&self,
		outside: &mut OutsideTx,
		id: TenantId,
		person: IdentityId,
	) -> Result<()> {
		outside
			.exclusive(async move || {
				let mut rows = self.rows();
				rows.tenant(id)?.require_deletion(person)?;
				rows.tenants.remove(&id);
				rows.workspaces
					.retain(|_, state| state.workspace.tenant_id != id);
				rows.conversations
					.retain(|_, conversation| conversation.session.tenant_id != id);
				Ok(())
			})
			.await
	}
}

#[async_trait::async_trait]
impl WorkerScan for MemoryRepository {
	async fn demand(
		&self,
		outside: &mut OutsideTx,
	) -> Result<Vec<aidash_domain::scaling::ActionableUnits>> {
		outside
			.exclusive(async move || {
				let rows = self.rows();
				rows.workspaces
					.keys()
					.map(|id| rows.workspace(*id)?.actionable_units(rows.now))
					.collect()
			})
			.await
	}
}

pub fn tenant(id: TenantId, kind: TenantKind, owner: IdentityId, now: DateTime<Utc>) -> Tenant {
	let slug = TenantSlug::parse("example").unwrap();
	Tenant::new(id, kind, owner, slug, "Example", now).unwrap()
}

pub fn shared_tenant(id: TenantId, owner: IdentityId) -> Tenant {
	tenant(id, TenantKind::Shared, owner, Utc::now())
}

/// What the Owner of a Shared Tenant may do in it.
pub fn tenant_owner(id: TenantId) -> TenantAccess {
	let tenant = shared_tenant(id, Uuid::from_u128(100).into());
	TenantAccess::read(&tenant, Some(&tenant.owner_membership())).unwrap()
}

/// A Workspace that is open to everyone in `tenant`, made by its Owner.
pub fn open_workspace(tenant: &Tenant, slug: &str, now: DateTime<Utc>) -> Workspace {
	let by = TenantAccess::read(tenant, Some(&tenant.owner_membership())).unwrap();
	let slug = WorkspaceSlug::parse(slug).unwrap();
	Workspace::new(Uuid::new_v4().into(), by, slug, "Example", now).unwrap()
}

/// A model server that asks for no key.
pub fn keyless_model() -> ModelConfig {
	serde_json::from_value(json!({
		"model_id": "local",
		"provider": "openai_compatible",
		"endpoint": "http://127.0.0.1:11434/v1",
		"modalities": ["text"],
		"context_window": 128_000,
		"provider_max_output_tokens": 16_384,
		"cost": {},
	}))
	.unwrap()
}

fn tenant_of(state: &WorkspaceState) -> TenantState {
	TenantState {
		members: (*state.tenant_members).clone(),
		workspaces: BTreeMap::from([(state.workspace.id, state.workspace.clone())]),
		registry: (*state.registry).clone(),
		offering: state.offering,
		isolation: state.isolation,
		..TenantState::new((*state.tenant).clone())
	}
}

/// Change the Tenant around `state` and let the Workspace take it in, as
/// [`change_tenant`](crate::tenants::change_tenant) does it over a repository.
pub fn in_tenant<T>(
	state: &mut WorkspaceState,
	now: DateTime<Utc>,
	change: impl FnOnce(&mut TenantState) -> Result<T>,
) -> Result<T> {
	let mut tenant = tenant_of(state);
	let result = change(&mut tenant)?;
	state.tenant = Arc::new(tenant.tenant);
	state.tenant_members = Arc::new(tenant.members);
	state.registry = Arc::new(tenant.registry);
	let joined = tenant
		.joined
		.into_iter()
		.filter(|member| member.workspace_id == state.workspace.id)
		.map(|member| (member.identity_id, member));
	state.members.extend(joined);
	state.apply_tenant_changes(now)?;
	Ok(result)
}

/// Put `role` for a new person into the Tenant around `state`.
pub fn add_person(
	state: &mut WorkspaceState,
	role: aidash_domain::TenantRole,
	now: DateTime<Utc>,
) -> IdentityId {
	let person = IdentityId::from(Uuid::new_v4());
	Arc::make_mut(&mut state.tenant_members).insert(
		person,
		TenantMembership {
			tenant_id: state.tenant.id,
			identity_id: person,
			role,
			joined_at: now,
		},
	);
	person
}

/// Add a Connection that has its key, for all Workspaces.
pub fn connect(
	state: &mut WorkspaceState,
	provider: &str,
	destinations: &[&str],
	operations: &[&str],
	now: DateTime<Utc>,
) -> ConnectionId {
	let owner = state.tenant.owner_identity_id;
	let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
	in_tenant(state, now, |tenant| {
		let (id, _) = tenant.draft_connection(
			owner,
			crate::registry::ConnectionDraft {
				name: format!("{provider} {}", tenant.registry.connections.len() + 1),
				provider: provider.into(),
				destinations: Some(names(destinations)),
				operations: Some(names(operations)),
				workspace_scope: None,
			},
			now,
		)?;
		tenant.connect(owner, id, None, now)?;
		Ok(id)
	})
	.unwrap()
}

/// Add a Connection for model calls and a Model whose calls it pays.
pub fn connect_model(state: &mut WorkspaceState, now: DateTime<Utc>) -> (ConnectionId, Uuid) {
	let connection = connect(state, "openrouter", &["openrouter.ai"], &[INFERENCE], now);
	let owner = state.tenant.owner_identity_id;
	let model = in_tenant(state, now, |tenant| {
		let draft = crate::registry::ModelDraft {
			slug: "example/model".into(),
			label: format!("Paid {}", tenant.registry.models.len() + 1),
			source: crate::registry::ModelSource::Connection {
				connection_id: connection,
			},
		};
		tenant.save_model(owner, &draft, now)
	})
	.unwrap();
	(connection, model.id)
}

/// `count` Runs of the Agent `reader@1.0.0`, each held by the Worker `worker`. Their Model asks for
/// no key.
pub fn participants(count: u16, now: DateTime<Utc>) -> (WorkspaceState, Vec<RunAuthority>) {
	let requester = Uuid::new_v4().into();
	let tenant = tenant(Uuid::new_v4().into(), TenantKind::Shared, requester, now);
	let workspace = open_workspace(&tenant, "example", now);
	let workspace_id = workspace.id;
	let mut state = WorkspaceState::new(tenant, workspace);
	let agent = AgentRef {
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		let model = tenant.register_model(requester, "Local".into(), keyless_model(), None, now)?;
		let definition = NewSpecialist {
			agent: agent.clone(),
			name: "Reader".into(),
			instructions: "Check the pages.".into(),
			engine: AgentEngine::InternalModel { model_id: model.id },
			uses: Default::default(),
		};
		tenant.register_agent(requester, definition, now)
	})
	.unwrap();
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id,
		requester,
		title: "Read the report".into(),
		goal: GoalText::parse("List the missing pages").unwrap(),
		limits: TaskLimits {
			initial_participants: count,
			max_concurrency: count.max(8),
			..Default::default()
		},
		duty_event_id: None,
	};
	let id = state.start_task(task, &[agent], now).unwrap();
	let runs: Vec<_> = state.tasks[&id].runs.keys().copied().collect();
	let leases = runs
		.into_iter()
		.map(|run| {
			state
				.acquire(id, run, "worker", Duration::hours(1), now)
				.unwrap()
		})
		.collect();
	(state, leases)
}

/// The Connections that `state` could use for `operation` now.
pub fn usable_connections(state: &WorkspaceState) -> BTreeSet<ConnectionId> {
	state
		.registry
		.connections
		.keys()
		.copied()
		.filter(|id| state.connection(*id).is_ok())
		.collect()
}

/// An answer that the Configurator is making for `person`, in a session of its own.
pub async fn unfinished_answer(
	repository: &impl ConfiguratorRepository,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
) -> Result<ConfiguratorTurn> {
	let turn = ConfiguratorTurn {
		session: Uuid::new_v4(),
		message: Uuid::new_v4(),
	};
	repository
		.open_session(outside, tenant, move |_, now| {
			Ok(ConfiguratorSession {
				id: turn.session,
				tenant_id: tenant,
				title: String::new(),
				created_by: person,
				approved_payers: BTreeSet::new(),
				created_at: now,
				updated_at: now,
			})
		})
		.await?;
	repository
		.transact_session(
			outside,
			tenant,
			turn.session,
			move |_, conversation, now| {
				conversation.messages.push(Entry {
					message: ConfiguratorMessage {
						id: turn.message,
						session_id: turn.session,
						sequence: 0,
						author_kind: AuthorKind::Configurator,
						author_id: Some(person),
						engine: None,
						body: String::new(),
						tool_calls: Vec::new(),
						diffs: Vec::new(),
						action_cards: Vec::new(),
						created_at: now,
					},
					turn: Some(Turn::default()),
				});
				Ok(turn)
			},
		)
		.await
}
