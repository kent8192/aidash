//! A real migrated clone and the same role and persistence adapter the server uses.
use crate::{
	Store,
	database::{
		lock_order::{self, SortedIds},
		native::Transaction,
		scope::DatabaseScope,
		test_database::{self, DatabaseFixture},
		test_root,
	},
};
use aidash_application::{
	self as app, OutsideTx,
	ports::TenantRepository,
	registry::{ConnectionState, TenantConnection},
	tenants::TenantState,
	test_support::keyless_model,
};
use aidash_domain::{
	AgentEngine, ConnectionScope, TenantId, WorkspaceId,
	ids::{ConnectionId, IdentityId},
	task::{
		AgentRef,
		specialist::{NewSpecialist, WorkingSet},
	},
};
use chrono::{DateTime, Utc};
use std::sync::Arc;

/// The Open Workspace `shared` of a Shared Tenant with one Owner.
pub(crate) async fn workspace() -> (DatabaseFixture, Store, WorkspaceId, IdentityId) {
	let db = test_database::database().await;
	let scope = db.workspace("shared").await;
	let ws = scope.workspace().unwrap();
	let pool = db.pool().await;
	let root = tokio::task::spawn_blocking(tempfile::tempdir)
		.await
		.unwrap()
		.unwrap();
	let blobs = aidash_integrations::blob_store::LocalBlobStore::new(root.path()).unwrap();
	let mut store = Store::new(pool, Arc::new(blobs));
	store.test_root = Some(Arc::new(root));
	let person = test_root(async |outside| {
		crate::identity::configure_test(&mut store, outside)
			.await
			.unwrap();
		in_tenant(&store, outside, ws.into(), |state, _| {
			Ok(state.tenant.owner_identity_id)
		})
		.await
	})
	.await;
	(db, store, ws.into(), person)
}

pub(crate) async fn tenant_of(store: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> TenantId {
	let scope: DatabaseScope = store.scope(outside, ws).await.unwrap();
	scope.tenant().unwrap().into()
}

/// A change of somebody else in `ws` that has its locks, of the Tenant and of the Workspace, until
/// it is rolled back.
#[cfg(test)] // The static checks read this file by itself.
pub(crate) async fn rival(store: &Store, ws: WorkspaceId) -> Transaction {
	let scope = test_root(async |outside| store.scope(outside, ws).await.unwrap()).await;
	let mut rival = store.pool.begin_elsewhere(&scope).await.unwrap();
	lock_order::lock_rows::<lock_order::Tenants, lock_order::Update>(
		&mut *rival,
		SortedIds::new([scope.tenant().unwrap()]),
	)
	.await
	.unwrap();
	lock_order::lock_rows::<lock_order::Workspaces, lock_order::Update>(
		&mut *rival,
		SortedIds::new([ws.get()]),
	)
	.await
	.unwrap();
	rival
}

/// What a reader may take while a [`rival`] holds its locks. One that waits for them never ends.
#[cfg(test)]
pub(crate) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

/// The only Run of a new Task that `person` asked for, held by a Worker.
#[cfg(test)]
pub(crate) async fn running(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
) -> aidash_domain::RunAuthority {
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::task::{GoalText, NewTask, TaskLimits};
	let agent = hire(store, outside, ws, "reader", "Read the report.").await;
	store
		.transact(outside, ws, |state, now| {
			let new = NewTask {
				id: uuid::Uuid::new_v4().into(),
				workspace_id: ws,
				requester: person,
				title: "Report".into(),
				goal: GoalText::parse("Read the report.")?,
				limits: TaskLimits {
					initial_participants: 1,
					..Default::default()
				},
				duty_event_id: None,
			};
			let task = state.start_task(new, &[agent], now)?;
			let run = *state.task(task)?.runs.keys().next().unwrap();
			state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
		})
		.await
		.unwrap()
}

/// Change the Tenant that `ws` belongs to.
pub(crate) async fn in_tenant<T: Send + 'static>(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	change: impl FnOnce(&mut TenantState, DateTime<Utc>) -> app::Result<T> + Send,
) -> T {
	let tenant = tenant_of(store, outside, ws).await;
	store
		.transact_tenant(outside, tenant, change)
		.await
		.unwrap()
}

/// Version 1.0.0 of an Agent on the Model `Local`, which asks for no key.
pub(crate) async fn hire(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: &str,
	instructions: &str,
) -> AgentRef {
	hire_with(store, outside, ws, id, instructions, Default::default()).await
}

/// The same with Skills, Plugins and Connections of its own.
pub(crate) async fn hire_with(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: &str,
	instructions: &str,
	uses: WorkingSet,
) -> AgentRef {
	in_tenant(store, outside, ws, |state, now| {
		let owner = state.tenant.owner_identity_id;
		let model = match state.registry.model_named("Local") {
			Some(model) => model.id,
			None => {
				state
					.register_model(owner, "Local".into(), keyless_model(), None, now)?
					.id
			}
		};
		let agent = NewSpecialist {
			agent: AgentRef {
				agent_id: id.into(),
				agent_version: "1.0.0".into(),
			},
			name: id.into(),
			instructions: instructions.into(),
			engine: AgentEngine::InternalModel { model_id: model },
			uses,
		};
		state.register_agent(owner, agent, now)
	})
	.await
}

/// A Connection for all Workspaces, which has its key. The key itself is not stored.
pub(crate) async fn connect(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	connection_id: ConnectionId,
	host: &str,
	operation: &str,
) {
	in_tenant(store, outside, ws, |state, now| {
		let owner = state.tenant.owner_identity_id;
		state.add_connection(
			owner,
			TenantConnection {
				scope: ConnectionScope {
					connection_id,
					tenant_id: state.tenant.id,
					workspace_scope: Default::default(),
					destinations: [host.into()].into(),
					operations: [operation.into()].into(),
					revoked_at: None,
				},
				name: format!("service {}", state.registry.connections.len() + 1),
				// Aidash calls the models of services that it knows, and only of those.
				provider: match host {
					"openrouter.ai" => "openrouter",
					"api.anthropic.com" => "anthropic",
					_ => "service",
				}
				.into(),
				account: None,
				state: ConnectionState::Active,
				created_by: Some(owner),
				created_at: now,
				updated_at: now,
			},
		)
	})
	.await;
}
