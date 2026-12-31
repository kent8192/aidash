//! Workspace collections, and the executable content that the Tenant Registry pins (ADR 0289).
use crate::{
	Error, Result, Store,
	database::provider_io::try_isolated_root,
	http::{Actor as Caller, Reply, Request},
	models::TaskRuns,
	store::tenants,
};
use aidash_application::{
	self as app, OutsideTx,
	coordination::{Current, WorkspaceState},
	plugins::Caller as By,
	ports::WorkspaceRepository,
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TaskRun, TenantAccess, TenantId, WorkspaceId,
	identity::Principal, ids::IdentityId, task::Actor,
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
pub(crate) mod tests;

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

/// Who `by` is now, if they may take part in the work of `ws`: a person with access, or a Run that
/// is a participant. Whatever changes something, or is kept for participants, asks this.
///
/// Without the Workspace's lock it has to run in [`Store::look`].
async fn participant(
	tx: &mut Tx,
	ws: WorkspaceId,
	by: Principal,
	now: DateTime<Utc>,
) -> Result<Current> {
	current(tx, ws, by, now, WorkspaceState::participant).await
}

/// The same for whoever only reads. A Goal judge may do that as well.
async fn reader(
	tx: &mut Tx,
	ws: WorkspaceId,
	by: Principal,
	now: DateTime<Utc>,
) -> Result<Current> {
	current(tx, ws, by, now, WorkspaceState::reader).await
}

async fn current(
	tx: &mut Tx,
	ws: WorkspaceId,
	by: Principal,
	now: DateTime<Utc>,
	admit: for<'s> fn(&'s WorkspaceState, RunAuthority, DateTime<Utc>) -> app::Result<&'s TaskRun>,
) -> Result<Current> {
	Ok(match by {
		Principal::Person(person) => Current::Person(tenants::access(tx, ws, person).await?),
		// Use the same access, Task and lease checks as a directly executing Run. A live lease
		// alone is insufficient.
		Principal::Run(authority) => {
			let (state, _) = crate::store::load_unlocked(tx, ws).await?;
			Current::Run(Box::new(admit(&state, authority, now)?.clone()), authority)
		}
	})
}

/// The name under which a change by `who` is kept.
fn author(who: &Current) -> String {
	match who.actor() {
		Actor::Person(access) => access.identity_id().to_string(),
		Actor::Run(run, _) => run.agent_id.clone(),
	}
}

/// Who reads the Registry, without anything borrowed. The transaction decides again what they may.
#[derive(Clone, Copy)]
enum Reader {
	Tenant(TenantAccess),
	Workspace(WorkspaceId, Principal),
}

impl From<By> for Reader {
	fn from(by: By) -> Self {
		match by {
			By::Tenant(access) => Self::Tenant(access),
			By::Workspace(ws, by) => Self::Workspace(ws, by),
		}
	}
}

impl Reader {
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
			Self::Workspace(ws, by) => Ok(store
				.look(outside, ws, async move |tx, now| {
					reader(tx, ws, by, now).await?;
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
	let is_read = req.method == "GET";
	let admit = |state: &WorkspaceState, now| {
		state.access(caller.person)?;
		match caller.run {
			Some(run) if is_read => state.reader(run, now).map(drop),
			Some(run) => state.participant(run, now).map(drop),
			None => Ok(()),
		}
	};
	if is_read {
		store.read_workspace(outside, ws, admit).await?;
	} else {
		store
			.transact(outside, ws, |state, now| admit(state, now))
			.await?;
	}
	// Each route reads again what they may do, in the transaction that does it.
	let by = caller
		.run
		.map_or(Principal::Person(caller.person), Principal::Run);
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
