//! Member resources in the Workspace transaction. File I/O and Script execution
//! happen between transactions and are fenced again when they return.
use crate::{
	Error, Result, Store,
	http::{Actor, Reply, Request},
};
use aidash_application::{OutsideTx, coordination::WorkspaceState, ports::WorkspaceRepository};
use aidash_domain::{
	WorkspaceId,
	identity::Principal,
	ids::{ConsentId, DutyId, IdentityId, NoteId},
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::AtomicTransaction;
use std::collections::BTreeMap;
use uuid::Uuid;

mod duties;
mod files;
mod memory;
mod scheduler;
mod signing;
#[cfg(test)]
mod tests;
mod webhook;

pub(crate) use duties::{remove_requester, started_limits};
pub(crate) use scheduler::advance;
pub(crate) use webhook::webhook;

type Tx = AtomicTransaction;
type Time = DateTime<Utc>;

#[derive(Default)]
pub(crate) struct Metadata {
	note_created: BTreeMap<NoteId, Time>,
	consent_created: BTreeMap<ConsentId, Time>,
	expected_digests: BTreeMap<Uuid, String>,
	/// Where the Requester of a Duty set how many Runs of one Task may work at once.
	duty_concurrency: BTreeMap<DutyId, u16>,
}

pub(crate) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	meta: &mut Metadata,
) -> Result<()> {
	files::load(tx, state, meta).await?;
	memory::load(tx, state, meta).await?;
	duties::load(tx, state, meta).await
}

pub(crate) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	meta: &Metadata,
	now: Time,
) -> Result<()> {
	files::save(tx, before, state, meta).await?;
	memory::save(tx, before, state, meta).await?;
	duties::save(tx, before, state, meta, now).await
}

fn person(actor: &Actor) -> Result<IdentityId> {
	if actor.run.is_some() || actor.script.is_some() {
		return Err(aidash_domain::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)
		.into());
	}
	Ok(actor.person)
}

/// A missing URL target is 404. A valid request naming an absent dependency
/// cannot be processed in this Workspace, including under forced RLS.
fn reference(error: aidash_application::Error) -> Error {
	match error {
		aidash_application::Error::NotFound(item) => {
			Error::Unprocessable(format!("Unknown {item}"))
		}
		other => other.into(),
	}
}

fn semantic(error: Error) -> Error {
	use aidash_domain::{
		duties::DutyRefusal, memory::NoteRefusal, refusal::WorkRefusal, tool::ReceiptRefusal,
	};
	match error {
		Error::Application(e)
			if let aidash_application::Error::ToolRefused(refusal) = e.as_ref()
				&& matches!(
					refusal.as_ref(),
					ReceiptRefusal::Work(
						WorkRefusal::Note(NoteRefusal::Moved { .. })
							| WorkRefusal::Duty(
								DutyRefusal::ReviewChanged | DutyRefusal::NoRequester
							)
					)
				) =>
		{
			Error::Conflict(e.to_string())
		}
		Error::Invalid(reason) => Error::Unprocessable(reason),
		Error::Json(e) if e.is_data() => Error::Unprocessable(e.to_string()),
		e if e.has_database_code("23503") => {
			Error::Unprocessable("Unknown Workspace reference".into())
		}
		e => e,
	}
}

/// Whoever asks is in the Workspace. A Script reads the lists and no more.
fn admit(
	state: &WorkspaceState,
	actor: &Actor,
	path: &[&str],
	req: &Request,
	now: Time,
) -> aidash_application::Result<()> {
	state.access(actor.person)?;
	if let Some(auth) = actor.run {
		state.participant(auth, now)?;
	}
	if actor.script.is_some() && !(req.method == "GET" && matches!(path, ["files"] | ["duties"])) {
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	Ok(())
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match path {
		["uploads", ..] => Ok(files::upload(store, outside, person(actor)?, ws, path, req)
			.await
			.unwrap_or_else(files::failure)),
		["files", file, "versions", version, "content"] if req.method == "GET" => {
			let version = version
				.parse()
				.map_err(|_| Error::Invalid("Invalid file version".into()))?;
			files::download(store, outside, person(actor)?, ws, file.parse()?, version).await
		}
		["duties", id, "enable"] if req.method == "POST" => webhook::enable(
			store,
			outside,
			person(actor)?,
			ws,
			id.parse()?,
			duties::Reviewed::read(req.json()?).map_err(semantic)?,
		)
		.await
		.map_err(semantic),
		["duties", ..] => Reply::json(
			duties::respond(store, outside, actor, ws, path, req)
				.await
				.map_err(semantic)?,
		),
		_ => {
			let by = actor
				.run
				.map_or(Principal::Person(actor.person), Principal::Run);
			let absent = || Error::NotFound("Workspace resource".into());
			let result = if req.method == "GET" {
				store
					.read_workspace(outside, ws, |state, now| {
						admit(state, actor, path, req, now)?;
						match path {
							["files", ..] => files::show(state, path),
							["memory", ..] => memory::show(state, actor, by, path, req, now),
							_ => Err(absent()),
						}
						.map_err(Into::into)
					})
					.await
			} else {
				store
					.transact(outside, ws, |state, now| {
						admit(state, actor, path, req, now)?;
						match path {
							["files", ..] => files::handle(state, actor, path, req, now),
							["memory", ..] => memory::handle(state, actor, by, path, req, now),
							_ => Err(absent()),
						}
						.map_err(Into::into)
					})
					.await
			};
			let result = result.map_err(|error| semantic(error.into()))?;
			if result.is_null() {
				return Ok(Reply::empty(http::StatusCode::NO_CONTENT));
			}
			Reply::json(result)
		}
	}
}
