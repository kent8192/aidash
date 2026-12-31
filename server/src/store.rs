//! Transactions serialize on the Tenant's row, then on the Workspace, before they lock Tasks.
mod configurator;
pub(crate) use configurator::lent_key_name;
mod demand;
mod directory;
pub(crate) mod registry;
mod retention;
pub(crate) mod tenants;
use crate::{
	Error, Result,
	database::{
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
use aidash_domain::{TenantId, Workspace, WorkspaceId, offering::Offering};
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
	pub(crate) identity: identity::Config,
	pub(crate) receipt_keys: crate::tasks::ReceiptKeys,
	/// A Workspace never moves to another Tenant, so an answer stays true.
	tenants: Arc<Mutex<HashMap<WorkspaceId, TenantId>>>,
}
/// How this deployment is offered decides who may sign in to an External Agent.
pub(crate) fn offering() -> Offering {
	crate::bootstrap::build::current().extension.offering()
}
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
			limits: None,
			cache_salt: None,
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
	/// Look at a Workspace in the way of [`Self::look`]. The conversations of the Runs are not there
	/// ([`load_to_read`]).
	pub(crate) async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		read: impl FnOnce(&WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let (state, now) = self
			.look(outside, workspace, async |tx, _| {
				let (state, _) = load_to_read(tx, workspace).await?;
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
pub(crate) async fn load(tx: &mut Tx, ws: WorkspaceId) -> Result<(WorkspaceState, Metadata)> {
	load_with(tx, ws, tasks_db::Conversations::Loaded).await
}
/// [`load`] for whoever only looks. What the Runs said to their models stays in the database: it is
/// nearly all there is of a Workspace, and only a Worker's step needs it. Never [`save`] this.
pub(crate) async fn load_to_read(
	tx: &mut Tx,
	ws: WorkspaceId,
) -> Result<(WorkspaceState, Metadata)> {
	Box::pin(load_with(tx, ws, tasks_db::Conversations::LeftOut)).await
}
async fn load_with(
	tx: &mut Tx,
	ws: WorkspaceId,
	conversations: tasks_db::Conversations,
) -> Result<(WorkspaceState, Metadata)> {
	let workspace = tenants::read_workspace(tx, ws).await?;
	let tenant = tenants::read_tenant(tx, workspace.tenant_id).await?;
	let mut state = WorkspaceState::new(tenant, workspace);
	state.tenant_members = Arc::new(tenants::read_members(tx, state.tenant.id).await?);
	state.registry = Arc::new(registry::load(tx, &state.tenant).await?);
	state.offering = offering();
	for row in WorkspaceMembers::rows(tx, ws.get()).await? {
		let member = tenants::workspace_member(row);
		state.members.insert(member.identity_id, member);
	}
	let tasks = Box::pin(tasks_db::load(tx, &mut state, conversations)).await?;
	let mut resources = resources::Metadata::default();
	Box::pin(resources::load(tx, &mut state, &mut resources)).await?;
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
	Ok(())
}
#[async_trait::async_trait]
impl WorkspaceRepository for Store {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let scope = self.scope(outside, workspace).await?;
		let tenant = scope
			.tenant()
			.map(TenantId::from)
			.ok_or_else(|| Error::Internal("A Workspace scope without a Tenant".into()))?;
		let (output, revoked, counted) = self
			.pool
			.atomic_with(outside, &scope, async move |tx| {
				use crate::database::lock_order::{self, SortedIds};
				tenants::lock_tenant(tx, tenant).await?;
				lock_workspace(tx, workspace).await?;
				let task_ids = Tasks::objects()
					.filter(Tasks::field_workspace_id().eq(workspace.get()))
					.all_with_executor(tx)
					.await?
					.into_iter()
					.map(|row| row.id);
				lock_order::lock_rows::<lock_order::Tasks, lock_order::Update>(
					tx,
					SortedIds::new(task_ids),
				)
				.await?;
				let (mut state, metadata) = Box::pin(load(tx, workspace)).await?;
				let now = clock(tx).await?;
				let before = state.clone();
				let output = change(&mut state, now)?;
				state.note_phase_changes(&before, now);
				if let Some(limits) = &self.limits {
					limits.admit(tx, &before, &state, now).await?;
				}
				let counted = telemetry::should_sample_metrics()
					.then(|| Counted::between(&before, &state, now))
					.transpose()
					.unwrap_or_else(|error| {
						tracing::warn!(%workspace, %error, "a change is missing in the metrics");
						None
					});
				Box::pin(save(tx, &before, &state, metadata, now)).await?;
				let mut revoked = Vec::new();
				for (id, task) in &before.tasks {
					for (run_id, run) in &task.runs {
						let current = state.tasks.get(id).and_then(|t| t.runs.get(run_id));
						if current.is_none_or(|next| {
							next.execution_generation != run.execution_generation
								|| (run.phase.is_executing() && !next.phase.is_executing())
								|| (run.lease_holder_worker_id.is_some()
									&& run.lease_holder_worker_id != next.lease_holder_worker_id)
								|| (run.lease_expires_at.is_some_and(|end| end > now)
									&& next.lease_has_expired(now))
						}) {
							revoked.push((*run_id, run.execution_generation));
						}
					}
				}
				Ok((output, revoked, counted))
			})
			.await?;
		if let Some(counted) = counted {
			counted.record();
		}
		// A failed commit never tears down the current generation's connections.
		for (id, previous) in revoked {
			self.revocations.revoke(workspace, id, previous);
		}
		Ok(output)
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
