//! Transactions serialize on the Workspace spending row before locking Tasks.
mod definitions;
mod demand;
mod directory;
use crate::{
	Error, Result,
	database::{native::Pool, scope::DatabaseScope},
	identity,
	models::*,
	resources, tasks_db,
};
use aidash_application::{
	self as app, OutsideTx,
	coordination::WorkspaceState,
	ports::{WorkspaceRepository, blob_store::BlobStore},
};
use aidash_domain::{Workspace, WorkspaceId};
use chrono::{DateTime, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{AtomicTransaction as Tx, Model, execution::convert_values},
};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use std::sync::Arc;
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
	pub pool: Pool,
	pub connection_broker: Option<Arc<dyn crate::identity::ConnectionBroker>>,
	pub webhook_secrets: Option<Arc<dyn aidash_application::duties::ManagedWebhookSecrets>>,
	pub limits: Option<Arc<dyn WorkspaceLimits>>,
	pub sign_in: Option<Arc<dyn aidash_application::sign_in::Verifier>>,
	pub(crate) revocations: aidash_integrations::egress::Revocations,
	pub blobs: Arc<dyn BlobStore>,
	pub(crate) identity: identity::Config,
	pub(crate) receipt_keys: crate::tasks::ReceiptKeys,
}
impl Store {
	pub fn new(pool: Pool, blobs: Arc<dyn BlobStore>) -> Self {
		Self {
			#[cfg(test)]
			test_root: None,
			webhook_secrets: None,
			limits: None,
			connection_broker: None,
			sign_in: None,
			revocations: Default::default(),
			pool,
			blobs,
			identity: Default::default(),
			receipt_keys: Default::default(),
		}
	}
}
pub(crate) struct Metadata {
	pub(crate) agent: Option<(uuid::Uuid, serde_json::Value)>,
	tasks: tasks_db::Metadata,
	resources: resources::Metadata,
}
pub(crate) async fn clock(tx: &mut Tx) -> Result<DateTime<Utc>> {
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
	let row = Workspaces::rows(tx, ws.get())
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Workspace".into()))?;
	let workspace: Workspace = serde_json::from_value(serde_json::to_value(row)?)?;
	let mut state = WorkspaceState::new(workspace);
	directory::load(tx, &mut state).await?;
	identity::load(tx, &mut state).await?;
	definitions::load(tx, &mut state).await?;
	let tasks = Box::pin(tasks_db::load(tx, &mut state)).await?;
	let mut resources = resources::Metadata::default();
	Box::pin(resources::load(tx, &mut state, &mut resources)).await?;
	Ok((
		state,
		Metadata {
			tasks,
			resources,
			agent: None,
		},
	))
}
pub(crate) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	metadata: Metadata,
	now: DateTime<Utc>,
) -> Result<()> {
	if before.workspace.id != state.workspace.id || before.workspace.kind != state.workspace.kind {
		return Err(Error::Invalid("Workspace identity is immutable".into()));
	}
	directory::save(tx, before, state, now).await?;
	identity::save(tx, before, state).await?;
	definitions::save(tx, before, state, metadata.agent).await?;
	Box::pin(resources::save(tx, before, state, &metadata.resources, now)).await?;
	Box::pin(tasks_db::save(tx, before, state, metadata.tasks, now)).await?;
	directory::remove_members(tx, before, state).await
}
#[async_trait::async_trait]
impl WorkspaceRepository for Store {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let scope = DatabaseScope::of(workspace);
		let (output, revoked) = self
			.pool
			.atomic_with(outside, &scope, async move |tx| {
				use crate::database::lock_order::{self, SortedIds};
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
				let before = state.clone();
				let now = clock(tx).await?;
				let output = change(&mut state, now)?;
				if let Some(limits) = &self.limits {
					limits.admit(tx, &before, &state, now).await?;
				}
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
				Ok((output, revoked))
			})
			.await?;
		// A failed commit never tears down the current generation's connections.
		for (id, previous) in revoked {
			self.revocations.revoke(workspace, id, previous);
		}
		Ok(output)
	}
}
