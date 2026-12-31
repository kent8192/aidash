//! Task writers share the authority locks. Workspace changes and admission limits take stronger locks.
mod configurator;
pub(crate) use configurator::lent_key_name;
pub(crate) mod demand;
mod directory;
pub(crate) mod registry;
mod retention;
pub(crate) mod tenants;
use crate::{
	Error, Result,
	database::{
		lock_order::{self, SortedIds, lock_rows},
		native::Pool,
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
	/// The Runner of the External Agents, in place of the one that the environment names.
	#[cfg(test)]
	pub(crate) runner: Option<crate::registry::Runner>,
	/// How often the volume of a Run was checked, each time against its authority.
	#[cfg(test)]
	pub(crate) volume_checks: Arc<std::sync::atomic::AtomicUsize>,
	pub pool: Pool,
	pub signals: Option<Arc<dyn app::ports::SignalPublisher>>,
	pub connection_broker: Option<Arc<dyn crate::identity::ConnectionBroker>>,
	/// What the Tenant Configurator calls models with where a Credential Broker keeps the keys that
	/// a provider issued. The Worker has its own.
	pub configurator_broker: Option<Arc<app::provider_access::CredentialAccess>>,
	pub webhook_secrets: Option<Arc<dyn aidash_application::duties::ManagedWebhookSecrets>>,
	pub limits: Option<Arc<dyn WorkspaceLimits>>,
	pub sign_in: Option<Arc<dyn aidash_application::sign_in::Verifier>>,
	pub(crate) revocations: aidash_integrations::egress::Revocations,
	pub blobs: Arc<dyn BlobStore>,
	pub(crate) identity: identity::Config,
	pub(crate) receipt_keys: crate::tasks::ReceiptKeys,
	/// A Workspace never moves to another Tenant, so an answer stays true.
	tenants: Arc<Mutex<HashMap<WorkspaceId, TenantId>>>,
}
/// How this deployment is offered decides who may sign in to an External Agent.
pub(crate) fn offering() -> Offering {
	crate::bootstrap::build::current().extension.offering()
}
/// How often a read looks again without a lock before it waits for one.
const UNLOCKED_READS: usize = 3;
/// Enough for all Workspaces that one process works for at a time.
const KNOWN_TENANTS: usize = 10_000;
impl Store {
	pub fn new(pool: Pool, blobs: Arc<dyn BlobStore>) -> Self {
		Self {
			#[cfg(test)]
			test_root: None,
			#[cfg(test)]
			keyless: None,
			#[cfg(test)]
			runner: None,
			#[cfg(test)]
			volume_checks: Default::default(),
			webhook_secrets: None,
			signals: None,
			limits: None,
			connection_broker: None,
			configurator_broker: None,
			sign_in: None,
			revocations: Default::default(),
			pool,
			blobs,
			identity: Default::default(),
			receipt_keys: Default::default(),
			tenants: Default::default(),
		}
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
	/// Run `read`, which writes nothing, in the scope of one Workspace without a lock. It is for
	/// what a [`WorkspaceState`] does not have, and gets a time before everything that it reads.
	///
	/// A part that a commit tore has to fail with [`Error::Internal`], as [`load_unlocked`] does.
	/// Then `read` runs again, and in the end under the locks of the Tenant and the Workspace.
	/// Whatever else it refuses is its answer.
	pub(crate) async fn look<T>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		read: impl for<'t> AsyncFnOnce(&'t mut Tx, DateTime<Utc>) -> Result<T> + Clone,
	) -> Result<T> {
		for _ in 0..UNLOCKED_READS {
			// The compiler cannot show that a call through `AsyncFn` is `Send`.
			let read = read.clone();
			let seen = self
				.workspace_tx(outside, workspace, async move |tx| {
					let now = clock(tx).await?;
					read(tx, now).await
				})
				.await;
			match seen {
				Err(Error::Internal(error)) => {
					tracing::debug!(%workspace, %error, "a commit came between the parts of a read");
				}
				seen => return seen,
			}
		}
		self.workspace_tx(outside, workspace, async move |tx| {
			let tenant = tenants::workspace_tenant(tx, workspace).await?;
			tenants::lock_tenant(tx, tenant).await?;
			let now = lock_workspace(tx, workspace).await?;
			read(tx, now).await
		})
		.await
	}
	/// Look at a Workspace without a lock and without writing anything, so nobody who reads waits
	/// for the Runs at work.
	///
	/// The tables are read one after the other. A commit in between can leave a row without the
	/// one it belongs to, which `load` refuses. Then this looks again, and in the end under the
	/// locks of [`WorkspaceRepository::transact`].
	pub(crate) async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		read: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		self.read_scope(outside, workspace, None, read).await
	}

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

	async fn read_scope<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task: Option<TaskId>,
		read: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		for _ in 0..UNLOCKED_READS {
			let seen = self
				.workspace_tx(outside, workspace, async |tx| {
					let (state, _) = Box::pin(load_scope(tx, workspace, task)).await?;
					Ok((state, clock(tx).await?))
				})
				.await
				.map_err(app::Error::from);
			match seen {
				Ok((state, now)) => return read(&state, now),
				Err(error) if is_torn(&error) => {
					tracing::debug!(%workspace, %error, "a commit came between the parts of a read");
				}
				Err(error) => return Err(error),
			}
		}
		if let Some(id) = task {
			// The decision may retry. Run the one-shot inspector only on the final snapshot.
			let (state, now) = self
				.transact_task(outside, workspace, id, |s, now| Ok((s.clone(), now)))
				.await?;
			return read(&state, now);
		}
		self.transact(outside, workspace, |state, now| read(state, now))
			.await
	}
}
/// Whether `load` may have failed only because the rows changed while it read them.
fn is_torn(error: &app::Error) -> bool {
	match error {
		app::Error::NotFound(_) => true,
		app::Error::Port(source) => {
			matches!(source.downcast_ref(), Some(Error::Internal(_)))
		}
		_ => false,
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
	let members = if let Some(person) = requester {
		// A heartbeat authorizes only the Task requester. Other Task operations can also be
		// initiated by a Workspace member and need the full membership view.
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
	load_scope(tx, ws, None).await
}

async fn load_scope(
	tx: &mut Tx,
	ws: WorkspaceId,
	task: Option<TaskId>,
) -> Result<(WorkspaceState, Metadata)> {
	let mut state = access_state(tx, ws, None).await?;
	state.registry = Arc::new(registry::load(tx, &state.tenant).await?);
	let tasks = Box::pin(tasks_db::load(tx, &mut state, task)).await?;
	let mut resources = resources::Metadata::default();
	if task.is_none() {
		Box::pin(resources::load(tx, &mut state, &mut resources)).await?;
	}
	Ok((state, Metadata { tasks, resources }))
}
/// [`load`] for [`Store::look`]. A row that is missing there is one that a commit took between two
/// of the reads.
pub(crate) async fn load_unlocked(
	tx: &mut Tx,
	ws: WorkspaceId,
) -> Result<(WorkspaceState, Metadata)> {
	Box::pin(load(tx, ws)).await.map_err(|error| match error {
		Error::NotFound(what) => Error::Internal(format!("{what} is missing")),
		other => other,
	})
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
	if state.workspace != before.workspace {
		tenants::workspace_row(&state.workspace).put(tx).await?;
	}
	for (person, member) in &state.members {
		if !before.members.contains_key(person) {
			tenants::workspace_member_row(tenant, member)
				.add(tx)
				.await?;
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
		// A Workspace writer can admit Runs under shared Tenant limits, but
		// ordinary Workspace writes need only exclude changes of authority.
		protect_tenant(tx, tenant, limits).await?;
		lock_workspace(tx, ws).await?;
	}
	Ok(())
}

// A scoped callback cannot create another Task or change the Workspace's shared resources.
// Those operations need WorkspaceRepository::transact, with the full state under its writer lock.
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

// The distribution counts active leases in this Workspace plus a protected count in the
// Tenant's other Workspaces. Include only live siblings during that decision. They never reach
// the Task callback, the change detector, or the writer.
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
		let result = self
			.pool
			.atomic_with(outside, &scope, async move |tx| {
				protect_write(tx, tenant, workspace, write, self.limits.is_some()).await?;
				let (mut state, metadata) =
					Box::pin(load_scope(tx, workspace, write.task())).await?;
				let now = clock(tx).await?;
				let mut before = state.clone();
				let output = change(&mut state, now)?;
				if let Some(id) = write.task() {
					check_scope(&before, &state, id)?;
				}
				state.note_phase_changes(&before, now);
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
								// No writes yet. Restart under the Tenant lock before counting Slots.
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
				Ok(Some((output, Box::new((before, state)), now)))
			})
			.await?;
		let Some((output, committed, now)) = result else {
			return Ok(None);
		};
		// Derive hints only from the committed attempt and release both snapshots before I/O.
		let (before, state) = &*committed;
		let counted = telemetry::should_sample_metrics()
			.then(|| Counted::between(before, state, now))
			.transpose()
			.unwrap_or_else(|error| {
				tracing::warn!(%workspace,%error,"a change is missing in the metrics");
				None
			});
		let changes = tasks_db::signals::Changes::between(before, state, now);
		drop(committed);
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
		self.retry_task(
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
		let scope = self.scope(outside, ws).await?;
		let tenant = scope
			.tenant()
			.ok_or_else(|| Error::NotFound("Tenant".into()))?;
		let renewed = self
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
				if state.admit(auth, now)?.stall(now) != Stall::None {
					return Ok(false);
				}
				state.heartbeat(auth, lease, now)?;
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
				Ok(true)
			})
			.await?;
		if renewed {
			return Ok(Stall::None);
		}
		self.transact_task(outside, ws, auth.task_id, move |state, now| {
			state.heartbeat(auth, lease, now)
		})
		.await
	}
}

#[async_trait::async_trait]
impl WorkspaceRepository for Store {
	/// Only this Task, its attempts, current access and Registry are available.
	/// A storage conflict may repeat the decision against a newer snapshot.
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
}
