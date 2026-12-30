//! Workspace collections and pinned executable content (ADR 0286).
use crate::{
	Error, Result, Store,
	database::{provider_io::try_isolated_root, scope::DatabaseScope},
	http::{Actor as Caller, Reply, Request},
	models::{TaskRuns, WorkspaceMembers},
};
use aidash_application::{self as app, OutsideTx, ports::WorkspaceRepository};
use aidash_domain::{ForbiddenReason, RunAuthority, WorkspaceId, ids::IdentityId, task::Actor};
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
	let pool = store.pool.clone();
	try_isolated_root(move |outside| {
		Box::pin(async move {
			pool.atomic_with(outside, &DatabaseScope::of(ws), async move |tx| {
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

	async fn check(self, tx: &mut Tx, ws: WorkspaceId, now: DateTime<Utc>) -> Result<String> {
		match self {
			Self::Person(person) => {
				if !WorkspaceMembers::rows(tx, ws.get())
					.await?
					.iter()
					.any(|m| m.identity_id == person.get())
				{
					return Err(denied());
				}
				Ok(person.to_string())
			}
			Self::Run(auth) => {
				// Use the same access, Task, lease and budget checks as a
				// directly executing participant. A live lease alone is insufficient.
				let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
				Ok(state.participant(auth, now)?.agent_id.clone())
			}
		}
	}
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	caller: &Caller,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let (person, run) = store
		.transact(outside, ws, |state, now| {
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
			Ok((access, run))
		})
		.await?;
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
			plugins::route(store, outside, ws, by, path, req).await
		}
		_ => return Err(absent("route")),
	};
	Reply::json(value.map_err(|error| match error {
		Error::Invalid(reason) => Error::Unprocessable(reason),
		Error::Json(error) if error.is_data() => Error::Unprocessable(error.to_string()),
		other => other,
	})?)
}
