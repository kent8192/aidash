//! Workspace collections, and the executable content that the Tenant Registry pins (ADR 0289).
use crate::{
	Error, Result, Store,
	database::provider_io::try_isolated_root,
	http::{Actor as Caller, Reply, Request},
	models::TaskRuns,
	store::tenants,
};
use aidash_application::{
	self as app, OutsideTx, coordination::WorkspaceState, plugins::Caller as By,
	ports::WorkspaceRepository,
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TenantAccess, TenantId, WorkspaceId, ids::IdentityId,
	task::Actor,
};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use reinhardt::db::orm::AtomicTransaction as Tx;
use uuid::Uuid;

mod collections;
mod gateway;
mod plugins;
mod runner;
mod scripts;
mod sdk;
mod trial;
pub(crate) use gateway::serve_gateway;
pub(crate) use runner::{Runner, lease as pod_lease, lease_at as pod_lease_at, retire_run_pods};
pub(crate) use scripts::script_version;
pub(crate) use sdk::{script_scope, sdk_identity};
pub(crate) use trial::host as plugin_trial_host;

#[cfg(test)]
mod tests;

fn denied() -> Error {
	aidash_domain::Error::ForbiddenBecause(ForbiddenReason::WrongScope).into()
}

fn invalid(reason: &str) -> Error {
	Error::Invalid(reason.into())
}

fn absent(item: &str) -> Error {
	Error::NotFound(item.into())
}

fn id(text: &str) -> Result<Uuid> {
	Uuid::parse_str(text).map_err(|_| invalid("invalid id"))
}

/// Ports that cannot borrow their caller's OutsideTx get a separate task and
/// disposal fence. The Workspace lock orders all changes with revocation.
async fn independent<T: Send + 'static>(
	store: &Store,
	ws: WorkspaceId,
	work: impl for<'a> FnOnce(&'a mut Tx, DateTime<Utc>) -> BoxFuture<'a, Result<T>> + Send + 'static,
) -> app::Result<T> {
	let store = store.clone();
	try_isolated_root(move |outside| {
		Box::pin(async move {
			store
				.workspace_tx(outside, ws, async move |tx| {
					let now = crate::lock_workspace(tx, ws).await?;
					work(tx, now).await
				})
				.await
		})
	})
	.await
	.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	.map_err(Into::into)
}

#[derive(Clone, Copy)]
enum Principal {
	Person(IdentityId),
	Run(RunAuthority),
}

impl Principal {
	fn of(by: Actor<'_>, ws: WorkspaceId) -> app::Result<Self> {
		by.within(ws, Utc::now())?;
		Ok(match by {
			Actor::Person(access) => Self::Person(access.identity_id()),
			Actor::Run(_, authority) => Self::Run(*authority),
		})
	}

	/// Without the Workspace's lock it has to run in [`Store::look`].
	async fn check(self, tx: &mut Tx, ws: WorkspaceId, now: DateTime<Utc>) -> Result<String> {
		match self {
			Self::Person(person) => {
				tenants::access(tx, ws, person).await?;
				Ok(person.to_string())
			}
			Self::Run(auth) => {
				// Use the same access, Task and lease checks as a
				// directly executing participant. A live lease alone is insufficient.
				let (state, _) = crate::store::load_unlocked(tx, ws).await?;
				Ok(state.participant(auth, now)?.agent_id.clone())
			}
		}
	}
}

/// Who reads the Registry, without anything borrowed. The transaction decides again what they may.
#[derive(Clone, Copy)]
enum Reader {
	Tenant(TenantAccess),
	Workspace(WorkspaceId, Principal),
}

impl Reader {
	fn of(by: By<'_>) -> app::Result<Self> {
		Ok(match by {
			By::Tenant(access) => Self::Tenant(access),
			By::Workspace(ws, actor) => Self::Workspace(ws, Principal::of(actor, ws)?),
		})
	}

	/// Run `work`, which writes nothing, in the scope that this reader has, with the Tenant whose
	/// Registry it is. It takes no lock, and may run more than once.
	async fn read<T>(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		work: impl for<'t> AsyncFnOnce(&'t mut Tx, TenantId) -> Result<T> + Clone,
	) -> app::Result<T> {
		match self {
			Self::Tenant(access) => {
				let tenant = access.tenant_id();
				store
					.tenant_tx(outside, tenant, async move |tx| {
						tenants::tenant_access(tx, tenant, access.identity_id()).await?;
						work(tx, tenant).await
					})
					.await
			}
			Self::Workspace(ws, principal) => Ok(store
				.look(outside, ws, async move |tx, now| {
					principal.check(tx, ws, now).await?;
					let tenant = tenants::workspace_tenant(tx, ws).await?;
					work(tx, tenant).await
				})
				.await?),
		}
	}
}

/// Change the Registry as somebody who administrates the Tenant now.
async fn administrate<T>(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	work: impl for<'t> AsyncFnOnce(&'t mut Tx, DateTime<Utc>) -> Result<T>,
) -> app::Result<T> {
	let tenant = by.tenant_id();
	store
		.in_tenant(outside, tenant, async |tx| {
			tenants::tenant_access(tx, tenant, by.identity_id())
				.await?
				.require_administrator(tenant)?;
			let now = crate::store::clock(tx).await?;
			work(tx, now).await
		})
		.await
}

/// A wrong definition is one that the caller can correct, so it is no malformed request.
fn unprocessable(error: Error) -> Error {
	match error {
		Error::Invalid(reason) => Error::Unprocessable(reason),
		Error::Json(error) if error.is_data() => Error::Unprocessable(error.to_string()),
		other => other,
	}
}

/// `plugins` and `scripts` of the Tenant Registry.
pub(crate) async fn tenant(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let access = async |tx: &mut Tx| tenants::tenant_access(tx, tenant, person).await;
	let by = if req.method == "GET" {
		store.tenant_tx(outside, tenant, access).await?
	} else {
		let by = store.in_tenant(outside, tenant, access).await?;
		by.require_administrator(tenant)?;
		by
	};
	match path.first().copied() {
		Some("scripts") => scripts::registry(store, outside, by, path, req).await,
		Some("plugins") => plugins::registry(store, outside, by, path, req).await,
		_ => Err(absent("route")),
	}
	.map_err(unprocessable)
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	caller: &Caller,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let admit = |state: &WorkspaceState, now| {
		let access = state.access(caller.person)?;
		let run = if let Some(authority) = caller.run {
			let task = state.task(authority.task_id)?;
			let run = task.run(authority.run_id)?;
			run.admits_work_on(ws, authority.task_id, &authority, now)
				.map_err(aidash_domain::Error::from)?;
			Some(run.clone())
		} else {
			None
		};
		Ok::<_, app::Error>((access, run))
	};
	let (person, run) = if req.method == "GET" {
		store.read_workspace(outside, ws, admit).await?
	} else {
		store
			.transact(outside, ws, |state, now| admit(state, now))
			.await?
	};
	let by = match (&run, &caller.run) {
		(Some(run), Some(auth)) => Actor::Run(run, auth),
		_ => Actor::Person(person),
	};
	let value = match path.first().copied() {
		Some("collections") => {
			collections::route(store, outside, ws, by, caller.script, path, req).await
		}
		Some("scripts") => scripts::route(store, outside, ws, by, caller.script, path, req).await,
		Some("plugins" | "plugin-data") if caller.script.is_none() => {
			plugins::route(store, ws, by, path, req).await
		}
		_ => return Err(absent("route")),
	};
	Reply::json(value.map_err(unprocessable)?)
}
