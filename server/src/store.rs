mod configurator;
pub(crate) use configurator::lent_key_name;
pub(crate) mod demand;
mod directory;
pub(crate) mod execution_pods;
mod package_events;
pub(crate) mod registry;
mod retention;
pub(crate) mod tenants;
use crate::{
	Error, Result,
	database::{
		admission::StepAdmission,
		lock_order::{self, SortedIds, lock_rows},
		native::Pool,
		runtime::ProcessPools,
		scope::{self, DatabaseScope},
	},
	identity,
	models::*,
	resources, tasks_db,
	telemetry::{self, runs::Counted},
};
use aidash_application::{
	self as app, OutsideTx,
	coordination::WorkspaceState,
	ports::{WorkspaceRepository, blob_store::BlobStore},
};
use aidash_domain::{
	RunAuthority, RunId, RunPhase, TaskId, TenantId, Workspace, WorkspaceId, offering::Offering,
	task::Stall,
};
use chrono::{DateTime, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{AtomicTransaction as Tx, Model, execution::convert_values},
};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use std::{
	collections::HashMap,
	sync::{Arc, Mutex, PoisonError},
};
/// The distribution can restrict changes or reduce available execution capacity.
#[async_trait::async_trait]
pub trait WorkspaceLimits: Send + Sync {
	async fn admit(
		&self,
		tx: &mut Tx,
		before: &WorkspaceState,
		after: &WorkspaceState,
		now: DateTime<Utc>,
	) -> app::Result<()>;
	fn slots(&self) -> app::Result<u64>;
}
#[derive(Clone)]
pub struct Store {
	#[cfg(test)]
	pub(crate) test_root: Option<Arc<tempfile::TempDir>>,
	/// Where a Model without a key may be, in place of what the environment permits.
	#[cfg(test)]
	pub(crate) keyless: Option<aidash_application::provider_access::KeylessAccess>,
	#[cfg(test)]
	pub(crate) cimd_clients: Option<aidash_integrations::keyless::Clients>,
	/// Deployment images available when issuing a Run lease.
	pub(crate) runner: Option<crate::registry::Runner>,
	/// Optional out-of-process inspection client (`aidash-inspection/1`).
	pub(crate) inspector: Option<Arc<dyn app::ports::inspection::ImageInspector>>,
	/// Optional OCI custom image importer & stored registry client.
	pub(crate) image_registry: Option<Arc<dyn app::ports::inspection::ImageRegistry>>,
	/// How often the volume of a Run was checked, each time against its authority.
	#[cfg(test)]
	pub(crate) volume_checks: Arc<std::sync::atomic::AtomicUsize>,
	pub pool: Pool,
	// Gateways and single-pool fixtures have no dedicated connections.
	pools: Option<Arc<ProcessPools>>,
	pub(crate) admission: Arc<StepAdmission>,
	pub signals: Option<Arc<dyn app::ports::SignalPublisher>>,
	pub(crate) task_wakes: tokio::sync::broadcast::Sender<Option<WorkspaceId>>,
	pub connection_broker: Option<Arc<dyn crate::identity::ConnectionBroker>>,
	/// What the Tenant Configurator calls models with where a Credential Broker keeps the keys that
	/// a provider issued. The Worker has its own.
	pub configurator_broker: Option<Arc<app::provider_access::CredentialAccess>>,
	pub webhook_secrets: Option<Arc<dyn aidash_application::duties::ManagedWebhookSecrets>>,
	pub limits: Option<Arc<dyn WorkspaceLimits>>,
	/// Keeps the prompt caches of Workspaces apart, and the calls of a Run together. Only a process
	/// that calls models has them.
	pub(crate) cache_salt: Option<aidash_integrations::inference::CacheSaltKeys>,
	pub sign_in: Option<Arc<dyn aidash_application::sign_in::Verifier>>,
	pub(crate) revocations: aidash_integrations::egress::Revocations,
	pub blobs: Arc<dyn BlobStore>,
	/// Tenant-keyed object store for verified package cache entries (`package-cache/{sha256(tenant)}/{id}`).
	pub package_objects: Option<Arc<dyn app::packages::PackageObjects>>,
	/// Package content inspector; when `None` and `inspect_downloads` is true, inspection fails closed.
	pub package_inspector: Option<Arc<dyn app::packages::PackageInspector>>,
	/// Effective dependency policy provider per Tenant; defaults to `Policy::default()`.
	pub package_policy:
		Option<Arc<dyn Fn(TenantId) -> aidash_domain::dependency_policy::Policy + Send + Sync>>,
	pub(crate) identity: identity::Config,
	pub(crate) receipt_keys: crate::tasks::ReceiptKeys,
	/// A Workspace never moves to another Tenant, so an answer stays true.
	tenants: Arc<Mutex<HashMap<WorkspaceId, TenantId>>>,
	/// Wakes the server's Execution Pod release loop when a Pod enters `releasing` or pressure hits.
	pub(crate) pod_wakeup: Arc<tokio::sync::Notify>,
	/// Set when `ensure` sees `unschedulable` or `volume_unprovisionable`, prompting early idle release.
	pub(crate) pod_pressure: Arc<std::sync::atomic::AtomicBool>,
}
/// How this deployment is offered decides who may sign in to an External Agent.
pub(crate) fn offering() -> Offering {
	crate::bootstrap::build::current().extension.offering()
}

/// Enough for all Workspaces that one process works for at a time.
const KNOWN_TENANTS: usize = 10_000;
impl Store {
	pub fn new(pool: Pool, blobs: Arc<dyn BlobStore>) -> Self {
		let admission = StepAdmission::new(pool.usage().max as usize, 1);
		Self::with_admission(pool, blobs, admission)
	}
	pub(crate) fn from_pools(pools: ProcessPools, blobs: Arc<dyn BlobStore>) -> Result<Self> {
		use app::worker_budget::{WorkerSpool, WorkingMemoryBudget};
		// The Workspace harness dispatches one tool at a time.
		let admission = StepAdmission::with_budgets(
			pools.work.usage().max as usize,
			1,
			WorkingMemoryBudget::from_env()?,
			WorkerSpool::from_env()?,
		);
		let mut store = Self::with_admission(pools.work.clone(), blobs, admission);
		store.pools = Some(Arc::new(pools));
		Ok(store)
	}

	pub(crate) fn for_control(&self) -> Self {
		let mut store = self.clone();
		if let Some(pools) = &self.pools {
			store.pool = pools.control.clone();
		}
		store
	}

	pub(crate) fn for_recovery(&self) -> Self {
		let mut store = self.clone();
		if let Some(pools) = &self.pools {
			store.pool = pools.recovery.clone();
		}
		store
	}

	#[cfg(test)]
	pub(crate) fn isolated_replica(&self) -> Self {
		let mut store = self.clone();
		store.task_wakes = tokio::sync::broadcast::channel(256).0;
		store
	}

	pub(crate) fn notify_wake(&self, event: &aidash_integrations::nats::WakeEvent) {
		use aidash_integrations::nats::WakeEvent::*;
		let workspace = match event {
			RecheckPostgres => None,
			RunNews(s) => Some(s.workspace_id.into()),
			WorkReady(s) => Some(s.workspace_id.into()),
			DemandChanged(s) => Some(s.workspace_id.into()),
			Enforcement(s) => Some(s.workspace_id.into()),
		};
		let _ = self.task_wakes.send(workspace);
	}

	fn with_admission(pool: Pool, blobs: Arc<dyn BlobStore>, admission: StepAdmission) -> Self {
		Self {
			pools: None,
			admission: Arc::new(admission),
			#[cfg(test)]
			test_root: None,
			#[cfg(test)]
			keyless: None,
			#[cfg(test)]
			cimd_clients: None,
			runner: None,
			inspector: None,
			image_registry: None,
			#[cfg(test)]
			volume_checks: Default::default(),
			webhook_secrets: None,
			signals: None,
			task_wakes: tokio::sync::broadcast::channel(256).0,
			limits: None,
			cache_salt: None,
			connection_broker: None,
			configurator_broker: None,
			sign_in: None,
			revocations: Default::default(),
			pool,
			blobs,
			package_objects: None,
			package_inspector: None,
			package_policy: None,
			identity: Default::default(),
			receipt_keys: Default::default(),
			tenants: Default::default(),
			pod_wakeup: Arc::new(tokio::sync::Notify::new()),
			pod_pressure: Arc::new(std::sync::atomic::AtomicBool::new(false)),
		}
	}

	pub(crate) fn effective_dependency_policy(
		&self,
		tenant: TenantId,
	) -> aidash_domain::dependency_policy::Policy {
		match &self.package_policy {
			Some(provider) => provider(tenant),
			None => aidash_domain::dependency_policy::Policy::default(),
		}
	}

	pub(crate) fn note_pod_pressure(&self) {
		self.pod_pressure
			.store(true, std::sync::atomic::Ordering::Release);
		self.pod_wakeup.notify_one();
	}

	pub(crate) fn take_pod_pressure(&self) -> bool {
		self.pod_pressure
			.swap(false, std::sync::atomic::Ordering::AcqRel)
	}
	/// The scope of a Workspace, for a caller that was given only its id. It says nothing about who
	/// may enter.
	pub async fn scope(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
	) -> Result<DatabaseScope> {
		let known = self
			.tenants
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(&workspace)
			.copied();
		let tenant = match known {
			Some(tenant) => tenant,
			None => {
				let tenant = self
					.pool
					.atomic_with(outside, &DatabaseScope::Global, async |tx| {
						scope::workspace_tenant(tx, workspace.get()).await
					})
					.await?
					.map(TenantId::from)
					.ok_or_else(|| Error::NotFound("Workspace".into()))?;
				let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
				if tenants.len() >= KNOWN_TENANTS {
					tenants.clear();
				}
				tenants.insert(workspace, tenant);
				tenant
			}
		};
		Ok(DatabaseScope::Workspace {
			tenant_id: tenant.get(),
			workspace_id: workspace.get(),
		})
	}
	/// Run `work` in the scope of one Workspace. It takes no lock by itself.
	pub(crate) async fn workspace_tx<T>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		work: impl for<'t> AsyncFnOnce(&'t mut Tx) -> Result<T>,
	) -> Result<T> {
		let scope = self.scope(outside, workspace).await?;
		self.pool.atomic_with(outside, &scope, work).await
	}
	/// Run `read` in the scope of one Workspace without a lock, so nobody who reads waits for the
	/// Runs at work. It is for what a [`WorkspaceState`] does not have, and gets a time before
	/// everything that it reads.
	///
	/// Everything in it is of one snapshot: no commit comes between two of its reads. It cannot
	/// write.
	pub(crate) async fn look<T>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		read: impl for<'t> AsyncFnOnce(&'t mut Tx, DateTime<Utc>) -> Result<T>,
	) -> Result<T> {
		let scope = self.scope(outside, workspace).await?;
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				let now = clock(tx).await?;
				read(tx, now).await
			})
			.await
	}
	/// Look at a Workspace in the way of [`Self::look`]. The conversations of the Runs are not there.
	pub(crate) async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		read: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		self.read_scope(outside, workspace, None, read).await
	}

	/// The same with one Task alone, and without Workspace files, Memory and Duties.
	pub async fn read_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		read: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		self.read_scope(outside, workspace, Some(task_id), read)
			.await
	}

	pub(crate) fn image_settings(&self) -> aidash_application::registry::ImageSettings {
		let has_inspector = self.inspector.is_some();
		self.runner
			.as_ref()
			.map(|r| r.image_settings_with_inspector(has_inspector))
			.unwrap_or_default()
	}

	pub(crate) fn isolation_for(
		&self,
		tenant: TenantId,
		workspace: Option<WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		crate::registry::Runner::isolation_for(self, tenant, workspace)
	}

	pub(crate) fn isolation_for_tenant_workspaces(
		&self,
		tenant: TenantId,
		workspaces: impl IntoIterator<Item = WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		crate::registry::Runner::isolation_for_tenant_workspaces(self, tenant, workspaces)
	}

	async fn read_scope<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task: Option<TaskId>,
		read: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let store = self.clone();
		let (state, now) = self
			.look(outside, workspace, async |tx, _| {
				let left_out = tasks_db::Conversations::LeftOut;
				let (mut state, _) = Box::pin(load_scope(tx, workspace, task, left_out)).await?;
				Arc::make_mut(&mut state.registry).image_settings = store.image_settings();
				state.isolation = store.isolation_for(state.tenant.id, Some(workspace));
				// Whoever held a lease until the Workspace was read may have lost it since.
				Ok((state, clock(tx).await?))
			})
			.await?;
		read(&state, now)
	}
}
pub(crate) struct Metadata {
	tasks: tasks_db::Metadata,
	pub(crate) resources: resources::Metadata,
}
/// The time of the database.
pub async fn clock(tx: &mut Tx) -> Result<DateTime<Utc>> {
	let (sql, args) = Query::select()
		.expr_as(Expr::cust("clock_timestamp()"), Alias::new("at"))
		.build(PostgresQueryBuilder);
	Ok(
		TransactionExecutor::fetch_one(tx, &sql, convert_values(args))
			.await?
			.get("at")?,
	)
}
pub async fn lock_workspace(tx: &mut Tx, ws: WorkspaceId) -> Result<DateTime<Utc>> {
	use crate::database::lock_order::{self, SortedIds};
	if lock_order::lock_rows::<lock_order::Workspaces, lock_order::Update>(
		tx,
		SortedIds::new([ws.get()]),
	)
	.await?
	.is_empty()
	{
		return Err(Error::NotFound("Workspace".into()));
	}
	clock(tx).await
}
async fn access_state(
	tx: &mut Tx,
	ws: WorkspaceId,
	requester: Option<uuid::Uuid>,
) -> Result<WorkspaceState> {
	let workspace = tenants::read_workspace(tx, ws).await?;
	let tenant = tenants::read_tenant(tx, workspace.tenant_id).await?;
	let mut state = WorkspaceState::new(tenant, workspace);
	state.offering = offering();
	state.isolation = crate::registry::Runner::configured_isolation_for(state.tenant.id, Some(ws));
	let members = if let Some(person) = requester {
		if let Some(row) = TenantMembers::objects()
			.filter(TenantMembers::field_tenant_id().eq(state.tenant.id.get()))
			.filter(TenantMembers::field_identity_id().eq(person))
			.all_with_executor(tx)
			.await?
			.pop()
		{
			let member = aidash_domain::TenantMembership {
				tenant_id: row.tenant_id.into(),
				identity_id: row.identity_id.into(),
				role: row.role.parse()?,
				joined_at: row.joined_at,
			};
			Arc::make_mut(&mut state.tenant_members).insert(member.identity_id, member);
		}
		WorkspaceMembers::objects()
			.filter(WorkspaceMembers::field_workspace_id().eq(ws.get()))
			.filter(WorkspaceMembers::field_identity_id().eq(person))
			.all_with_executor(tx)
			.await?
	} else {
		state.tenant_members = Arc::new(tenants::read_members(tx, state.tenant.id).await?);
		WorkspaceMembers::rows(tx, ws.get()).await?
	};
	for row in members {
		let member = tenants::workspace_member(row);
		state.members.insert(member.identity_id, member);
	}
	Ok(state)
}

pub(crate) async fn load(tx: &mut Tx, ws: WorkspaceId) -> Result<(WorkspaceState, Metadata)> {
	load_scope(tx, ws, None, tasks_db::Conversations::Loaded).await
}

/// [`load`] for whoever only looks. What the Runs said to their models stays in the database: it is
/// nearly all there is of a Workspace, and only a Worker's step needs it. Never [`save`] this.
pub(crate) async fn load_to_read(
	tx: &mut Tx,
	ws: WorkspaceId,
) -> Result<(WorkspaceState, Metadata)> {
	Box::pin(load_scope(tx, ws, None, tasks_db::Conversations::LeftOut)).await
}

async fn load_scope(
	tx: &mut Tx,
	ws: WorkspaceId,
	task: Option<TaskId>,
	conversations: tasks_db::Conversations,
) -> Result<(WorkspaceState, Metadata)> {
	let mut state = access_state(tx, ws, None).await?;
	state.registry = Arc::new(registry::load(tx, &state.tenant).await?);
	for row in WorkspaceImageApprovals::rows(tx, ws.get()).await? {
		let approval = aidash_domain::custom_image::ImageApproval {
			workspace_id: row.workspace_id.into(),
			tenant_id: row.tenant_id.into(),
			image_id: row.image_id,
			digest: row.digest,
			approved_by: row.approved_by.into(),
			acknowledged: serde_json::from_value(row.acknowledged)?,
			approved_at: row.approved_at,
			withdrawn_at: row.withdrawn_at,
		};
		state.image_approvals.insert(approval.image_id, approval);
	}
	let tasks = Box::pin(tasks_db::load(tx, &mut state, task, conversations)).await?;
	let mut resources = resources::Metadata::default();
	if task.is_none() {
		state.discovery_policy = serde_json::from_value(
			Workspaces::rows(tx, ws.get())
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("Workspace".into()))?
				.discovery_policy,
		)?;
		Box::pin(resources::load(tx, &mut state, &mut resources)).await?;
	}
	Ok((state, Metadata { tasks, resources }))
}
/// The Tenant, its people and its Registry are read here and never written.
pub(crate) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	mut metadata: Metadata,
	now: DateTime<Utc>,
) -> Result<()> {
	let tenant = before.workspace.tenant_id;
	if before.workspace.id != state.workspace.id || tenant != state.workspace.tenant_id {
		return Err(Error::Invalid("Workspace identity is immutable".into()));
	}
	if state.workspace != before.workspace || state.discovery_policy != before.discovery_policy {
		let mut row = tenants::workspace_row(&state.workspace);
		row.discovery_policy = serde_json::to_value(&state.discovery_policy)?;
		row.put(tx).await?;
	}
	for (person, member) in &state.members {
		if !before.members.contains_key(person) {
			tenants::workspace_member_row(tenant, member)
				.add(tx)
				.await?;
		}
	}
	for (image_id, approval) in &state.image_approvals {
		let row = WorkspaceImageApprovals {
			workspace_id: approval.workspace_id.get(),
			tenant_id: approval.tenant_id.get(),
			image_id: approval.image_id,
			digest: approval.digest.clone(),
			approved_by: approval.approved_by.get(),
			acknowledged: serde_json::to_value(&approval.acknowledged)?,
			approved_at: approval.approved_at,
			withdrawn_at: approval.withdrawn_at,
		};
		match before.image_approvals.get(image_id) {
			None => row.add(tx).await?,
			Some(old) if old != approval => row.put(tx).await?,
			_ => {}
		}
	}
	Box::pin(resources::save(tx, before, state, &metadata.resources, now)).await?;
	metadata.tasks.concurrency = resources::started_limits(before, state, &metadata.resources);
	Box::pin(tasks_db::save(tx, before, state, metadata.tasks, now)).await?;
	for (person, member) in &before.members {
		// Whoever left the Tenant has lost the row with that.
		if !state.members.contains_key(person) {
			tenants::workspace_member_row(tenant, member)
				.remove(tx)
				.await?;
		}
	}
	if state.audit.len() > before.audit.len() {
		registry::write_audit_events(tx, tenant, &state.audit[before.audit.len()..]).await?;
	}
	tasks_db::stream::publish(tx, before, state, now).await
}

#[derive(Clone, Copy)]
enum Write {
	Workspace,
	Task(TaskId),
	Admission(TaskId),
}

impl Write {
	fn task(self) -> Option<TaskId> {
		match self {
			Self::Workspace => None,
			Self::Task(id) | Self::Admission(id) => Some(id),
		}
	}
}

async fn protect_tenant(tx: &mut Tx, tenant: TenantId, admission: bool) -> Result<()> {
	if admission {
		tenants::lock_tenant(tx, tenant).await?;
	} else if lock_rows::<lock_order::Tenants, lock_order::KeyShare>(
		tx,
		SortedIds::new([tenant.get()]),
	)
	.await?
	.is_empty()
	{
		return Err(Error::NotFound("Tenant".into()));
	}
	Ok(())
}

async fn protect_authority(
	tx: &mut Tx,
	tenant: TenantId,
	ws: WorkspaceId,
	admission: bool,
) -> Result<()> {
	protect_tenant(tx, tenant, admission).await?;
	if lock_rows::<lock_order::Workspaces, lock_order::KeyShare>(tx, SortedIds::new([ws.get()]))
		.await?
		.is_empty()
	{
		return Err(Error::NotFound("Workspace".into()));
	}
	Ok(())
}

async fn protect_write(
	tx: &mut Tx,
	tenant: TenantId,
	ws: WorkspaceId,
	write: Write,
	limits: bool,
) -> Result<()> {
	if let Some(id) = write.task() {
		protect_authority(tx, tenant, ws, matches!(write, Write::Admission(_))).await?;
		if lock_rows::<lock_order::Tasks, lock_order::Update>(tx, SortedIds::new([id.get()]))
			.await?
			.is_empty()
		{
			return Err(Error::NotFound("Task".into()));
		}
	} else {
		protect_tenant(tx, tenant, limits).await?;
		lock_workspace(tx, ws).await?;
	}
	Ok(())
}

fn check_scope(before: &WorkspaceState, after: &WorkspaceState, id: TaskId) -> Result<()> {
	if before.workspace != after.workspace
		|| before.members != after.members
		|| after.tasks.len() != 1
		|| after.task(id)?.task.id != id
		|| after.task(id)?.task.workspace_id != before.workspace.id
		|| !after.files.uploads.is_empty()
		|| !after.files.versions.is_empty()
		|| !after.memory.is_empty()
		|| !after.duties.duties.is_empty()
		|| !after.duties.events.is_empty()
		|| !after.duties.advance_consents.is_empty()
		|| !after.duties.cursors.is_empty()
		|| !after.duties.webhook_versions.is_empty()
		|| after.reservations.values().any(|r| r.task_id != id)
	{
		return Err(Error::Invalid("Change outside the locked Task".into()));
	}
	Ok(())
}

async fn admit_scoped(
	limits: &dyn WorkspaceLimits,
	tx: &mut Tx,
	before: &mut WorkspaceState,
	after: &mut WorkspaceState,
	task: TaskId,
	now: DateTime<Utc>,
) -> Result<()> {
	let ws = after.workspace.id.get();
	let live = TaskRuns::objects()
		.defer(&["context_state"])
		.filter(TaskRuns::field_workspace_id().eq(ws))
		.filter(TaskRuns::field_phase().eq("running".to_owned()))
		.filter(TaskRuns::field_lease_expires_at().gt(Some(now)))
		.filter(TaskRuns::field_task_id().ne(task.get()))
		.all_with_executor(tx)
		.await?;
	if !live.is_empty() {
		let ids = live.iter().map(|r| r.task_id);
		let parents = Tasks::objects()
			.filter(Tasks::field_workspace_id().eq(ws))
			.filter(Tasks::field_id().is_in(ids))
			.all_with_executor(tx)
			.await?;
		for row in parents {
			tasks_db::insert_task(before, row)?;
		}
		for row in live {
			let run = tasks_db::run_from_row(&row)?;
			before.task_mut(run.task_id)?.runs.insert(run.id, run);
		}
		for (&id, sibling) in &before.tasks {
			if id != task {
				after.tasks.insert(id, sibling.clone());
			}
		}
	}
	limits.admit(tx, before, after, now).await?;
	before.tasks.retain(|id, _| *id == task);
	after.tasks.retain(|id, _| *id == task);
	Ok(())
}

impl Store {
	async fn write<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		write: Write,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> Result<Option<T>> {
		let scope = self.scope(outside, workspace).await?;
		let tenant = scope
			.tenant()
			.map(TenantId::from)
			.ok_or_else(|| Error::Internal("A Workspace scope without a Tenant".into()))?;
		let isolation = self.isolation_for(tenant, Some(workspace));
		let result = self
			.pool
			.atomic_with(outside, &scope, async move |tx| {
				protect_write(tx, tenant, workspace, write, self.limits.is_some()).await?;
				let loaded = tasks_db::Conversations::Loaded;
				let (mut state, mut metadata) =
					Box::pin(load_scope(tx, workspace, write.task(), loaded)).await?;
				Arc::make_mut(&mut state.registry).image_settings = self.image_settings();
				state.isolation = isolation;
				let now = clock(tx).await?;
				let mut before = state.clone();
				let output = change(&mut state, now)?;
				if let Some(id) = write.task() {
					check_scope(&before, &state, id)?;
				}
				if let Some(runner) = &self.runner {
					runner.pin_images(&before, &mut state, now)?;
				} else {
					state.pin_images(&before, now)?;
				}
				state.note_phase_changes(&before, now);
				let pod_leave = crate::store::execution_pods::prepare_pod_leaves(
					tx,
					&mut state,
					&mut metadata.tasks,
					now,
				)
				.await?;
				if let Some(limits) = &self.limits {
					if let Some(id) = write.task() {
						let acquired = state.task(id)?.runs.values().any(|r| {
							r.phase == RunPhase::Running
								&& before.tasks[&id].runs.get(&r.id).is_none_or(|old| {
									old.execution_generation != r.execution_generation
								})
						});
						if acquired {
							if matches!(write, Write::Task(_)) {
								return Ok(None);
							}
							admit_scoped(&**limits, tx, &mut before, &mut state, id, now).await?;
						}
					} else {
						limits.admit(tx, &before, &state, now).await?;
					}
				}
				if write.task().is_some() {
					Box::pin(tasks_db::save(tx, &before, &state, metadata.tasks, now)).await?;
					tasks_db::stream::publish(tx, &before, &state, now).await?;
				} else {
					Box::pin(save(tx, &before, &state, metadata, now)).await?;
				}
				Ok(Some((output, Box::new((before, state)), now, pod_leave)))
			})
			.await?;
		let Some((output, committed, now, pod_leave)) = result else {
			return Ok(None);
		};
		for (run_id, exec_gen, pod_gen) in pod_leave.released_merged_runs {
			crate::worker::scratch::clear_released_merged_pod(run_id, exec_gen, pod_gen);
		}
		let (before, state) = &*committed;
		let counted = telemetry::should_sample_metrics()
			.then(|| Counted::between(before, state, now))
			.transpose()
			.unwrap_or_else(|error| {
				tracing::warn!(%workspace,%error,"a change is missing in the metrics");
				None
			});
		let changes = tasks_db::signals::Changes::between(before, state, now);
		let wake_pods = pod_leave.wake_pods
			|| state.tasks.iter().any(|(task_id, task)| {
				let old_task = before.tasks.get(task_id);
				task.runs.iter().any(|(run_id, run)| {
					let old_run = old_task.and_then(|t| t.runs.get(run_id));
					(run.phase.has_ended() && old_run.is_some_and(|p| !p.phase.has_ended()))
						|| old_run.is_some_and(|p| p.paused_at != run.paused_at)
				})
			});
		drop(committed);
		if wake_pods {
			self.pod_wakeup.notify_one();
		}
		if let Some(counted) = counted {
			counted.record();
		}
		for (id, previous) in changes.revoked {
			self.revocations.revoke(workspace, id, previous);
		}
		if let Some(publisher) = &self.signals {
			for signal in changes.signals {
				if let Err(error) = publisher.publish(outside, signal).await {
					metrics::counter!("aidash_core_nats_publish_failures_total").increment(1);
					tracing::warn!(%error,"failed to publish a committed change");
				}
			}
		}
		let _ = self.task_wakes.send(Some(workspace));
		Ok(Some(output))
	}

	/// Run a repeatable decision against one Task, its attempts and its current access and
	/// Registry. The callback must not need Workspace files, Memory, Duties or other Tasks.
	pub async fn transact_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T>
		+ Send
		+ Clone,
	) -> app::Result<T> {
		self.retry_task(outside, workspace, task_id, false, change)
			.await
	}

	async fn retry_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		admission: bool,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T>
		+ Send
		+ Clone,
	) -> app::Result<T> {
		let mut mode = if admission {
			Write::Admission(task_id)
		} else {
			Write::Task(task_id)
		};
		let mut waits = crate::database::retry::Waits::begin("Task publication");
		loop {
			match self.write(outside, workspace, mode, change.clone()).await {
				Ok(Some(output)) => return Ok(output),
				Ok(None) => mode = Write::Admission(task_id),
				Err(error)
					if ["55P03", "40001", "40P01"]
						.iter()
						.any(|code| error.has_database_code(code)) =>
				{
					waits.refused(&error).await;
				}
				Err(error) => return Err(error.into()),
			}
		}
	}

	/// Recheck eligibility and issue a generation for exactly the selected Run.
	pub async fn acquire_task_run(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		worker: &str,
		lease: chrono::Duration,
	) -> app::Result<RunAuthority> {
		self.for_control()
			.retry_task(
				outside,
				workspace,
				task_id,
				self.limits.is_some(),
				move |state, now| state.acquire(task_id, run_id, worker, lease, now),
			)
			.await
	}

	/// Renew one lease. A warning or reclaim needs a Task decision, so it restarts there
	/// with fresh access, generation and time checks instead of upgrading a late lock.
	pub async fn heartbeat_run(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		lease: chrono::Duration,
	) -> app::Result<Stall> {
		let ws = auth.workspace_id;
		let control = self.for_control();
		let scope = control.scope(outside, ws).await?;
		let tenant = scope
			.tenant()
			.ok_or_else(|| Error::NotFound("Tenant".into()))?;
		let renewed = control
			.pool
			.atomic_with(outside, &scope, async |tx| {
				protect_authority(tx, tenant.into(), ws, false).await?;
				if lock_rows::<lock_order::Tasks, lock_order::KeyShare>(
					tx,
					SortedIds::new([auth.task_id.get()]),
				)
				.await?
				.is_empty()
				{
					return Err(Error::NotFound("Task".into()));
				}
				if lock_rows::<lock_order::TaskRuns, lock_order::Update>(
					tx,
					SortedIds::new([auth.run_id.get()]),
				)
				.await?
				.is_empty()
				{
					return Err(Error::NotFound("Run".into()));
				}
				let task = Tasks::objects()
					.filter(Tasks::field_workspace_id().eq(ws.get()))
					.filter(Tasks::field_id().eq(auth.task_id.get()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(|| Error::NotFound("Task".into()))?;
				let mut state = access_state(tx, ws, Some(task.requester_identity_id)).await?;
				tasks_db::insert_task(&mut state, task)?;
				let row = TaskRuns::objects()
					.defer(&["context_state"])
					.filter(TaskRuns::field_workspace_id().eq(ws.get()))
					.filter(TaskRuns::field_task_id().eq(auth.task_id.get()))
					.filter(TaskRuns::field_id().eq(auth.run_id.get()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(|| Error::NotFound("Run".into()))?;
				let run = tasks_db::run_from_row(&row)?;
				state.task_mut(auth.task_id)?.runs.insert(run.id, run);
				let now = clock(tx).await?;
				let admitted = match state.admit(auth, now) {
					Ok(run) => run,
					Err(_)
						if state.task(auth.task_id)?.run(auth.run_id)?.phase
							== aidash_domain::RunPhase::Stopped
							&& state
								.task(auth.task_id)?
								.run(auth.run_id)?
								.execution_generation == auth.generation =>
					{
						// Explicit stop may hold bounded `scratch_settling` inside deferred
						// `context_state`; fall through to the full task transaction.
						return Ok(None);
					}
					Err(error) => return Err(error.into()),
				};
				let paused = admitted.paused_at.is_some();
				if !paused && admitted.stall(now) != Stall::None {
					return Ok(None);
				}
				let outcome = state.heartbeat(auth, lease, now)?;
				let end = state.task(auth.task_id)?.run(auth.run_id)?.lease_expires_at;
				let changed = TaskRuns::objects()
					.filter(TaskRuns::field_workspace_id().eq(ws.get()))
					.filter(TaskRuns::field_task_id().eq(auth.task_id.get()))
					.filter(TaskRuns::field_id().eq(auth.run_id.get()))
					.filter(TaskRuns::field_execution_generation().eq(auth.generation.get()))
					.update_fields_with_conn(tx, [TaskRuns::field_lease_expires_at().assign(end)])
					.await?;
				if changed != 1 {
					return Err(Error::Conflict("Run lease changed".into()));
				}
				Ok(Some(outcome))
			})
			.await?;
		if let Some(outcome) = renewed {
			return Ok(outcome);
		}
		control
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.heartbeat(auth, lease, now)
			})
			.await
	}
}

#[async_trait::async_trait]
impl WorkspaceRepository for Store {
	async fn transact_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T>
		+ Send
		+ Clone,
	) -> app::Result<T> {
		Store::transact_task(self, outside, workspace, task_id, change).await
	}

	async fn read_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		Store::read_task(self, outside, workspace, task_id, inspect).await
	}

	async fn acquire_task_run(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		worker: &str,
		lease: chrono::Duration,
	) -> app::Result<RunAuthority> {
		Store::acquire_task_run(self, outside, workspace, task_id, run_id, worker, lease).await
	}

	async fn heartbeat_run(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		lease: chrono::Duration,
	) -> app::Result<Stall> {
		Store::heartbeat_run(self, outside, auth, lease).await
	}
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		self.write(outside, workspace, Write::Workspace, change)
			.await?
			.ok_or_else(|| app::Error::Invalid("Missing Workspace decision".into()))
	}

	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		Store::read_workspace(self, outside, workspace, inspect).await
	}

	async fn package_history(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		limit: usize,
	) -> app::Result<(Vec<aidash_domain::OsPackageChange>, u32)> {
		self.list_package_events(outside, auth, limit).await
	}

	async fn execution_pod(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> app::Result<Option<aidash_domain::RunPod>> {
		self.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await
			.map_err(Into::into)
	}
}
