//! Worker entry prefers a scoped receiver and otherwise authorizes the current
//! local Run. A Run with neither belongs to no Tenant and never executes.
use crate::{
	Error, Result,
	authorization::{execution::guard::AuthorizedRunTarget, refusal_note},
	ports::authorization::worker_entry::WorkerEntryRepository,
};
use aidash_domain::{Run, RunControl, RunMetadata};

/// A Scratch Space authority denial is a named, fail-closed worker refusal.
pub fn scratch_refusal(error: Error) -> Error {
	match error {
		Error::ForbiddenBecause(_)
		| Error::Unauthorized
		| Error::NotFound(_)
		| Error::Domain(aidash_domain::Error::Invalid(_)) => {
			Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
				tool: "scratch_space".into(),
				check: aidash_domain::tool::RefusalCheck::Policy,
				action: Some("scratch.use".into()),
				subject: None,
				call: None,
			}))
		}
		other => other,
	}
}
/// The stage name a refusal in step admission carries.
const ADMISSION: &str = "step admission";

/// A refusal of `check` that a change of authority on the Run's own Node can lift. It pauses the
/// Run, and the pause names the check.
pub fn policy_refusal(check: &str) -> Error {
	Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
		tool: ADMISSION.into(),
		check: aidash_domain::tool::RefusalCheck::Policy,
		action: Some(check.into()),
		subject: None,
		call: None,
	}))
}

/// A refusal of `check` that no person can lift. It fails the Run, and the reason names the
/// check; pausing would leave the Run asleep for something no resume changes.
pub fn unliftable_refusal(check: &str, why: &str) -> Error {
	Error::Conflict(format!("{ADMISSION}: {check} refused: {why}"))
}

/// Name the check behind a bare refusal. An authority check that left a note keeps what it
/// says; any other bare refusal is named after `check`.
fn named(check: &str, error: Error) -> Error {
	match error {
		Error::ForbiddenBecause(_) | Error::Unauthorized => {
			let Some(note) = refusal_note::take() else {
				return policy_refusal(check);
			};
			Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
				tool: ADMISSION.into(),
				check: note.check,
				action: note.action.or_else(|| Some(check.into())),
				subject: note.subject,
				call: None,
			}))
		}
		other => other,
	}
}

/// The scope keeps the token it was opened with until its owner takes it out.
pub struct WorkerEntry<'o, S> {
	pub scope: crate::Held<'o, S>,
	pub agent: AuthorizedRunTarget,
	pub remote: bool,
	pub scratch_space_id: Option<uuid::Uuid>,
}
async fn acquire<'o, S: Send>(
	outside: &'o mut crate::OutsideTx,
	repository: &dyn WorkerEntryRepository<S>,
	run: &RunMetadata,
	read_context: bool,
) -> Result<WorkerEntry<'o, S>> {
	if let Some((scope, agent)) = repository.receiver_lease(outside, run).await? {
		return Ok(WorkerEntry {
			scope: outside.holding(scope),
			agent: AuthorizedRunTarget::Internal(Box::new(agent)),
			remote: true,
			scratch_space_id: None,
		});
	}
	let Some(scope) = repository
		.local_lease(outside, run, true)
		.await
		.map_err(|error| named("local_lease", error))?
	else {
		// A Run that failed cannot fail again while delivering that failure, so delivery keeps
		// pausing, now with the check named.
		return Err(if read_context {
			unliftable_refusal(
				"local_lease",
				"this Run no longer holds the lease of its Node",
			)
		} else {
			policy_refusal("local_lease")
		});
	};
	let mut scope = outside.holding(scope);
	let agent = repository
		.authorize(&mut scope, run, read_context)
		.await
		.map_err(|error| named("authorize", error))?;
	Ok(WorkerEntry {
		scope,
		agent,
		remote: false,
		scratch_space_id: None,
	})
}
pub async fn execution<'o, S: Send>(
	outside: &'o mut crate::OutsideTx,
	repository: &dyn WorkerEntryRepository<S>,
	run: &Run,
) -> Result<WorkerEntry<'o, S>> {
	let mut entry = acquire(outside, repository, &run.metadata(), true).await?;
	entry.scratch_space_id = Some(
		repository
			.scratch_space(&mut entry.scope, run)
			.await
			.map_err(scratch_refusal)?,
	);
	match &entry.agent {
		AuthorizedRunTarget::Internal(agent) => {
			if agent.core_capabilities.enabled() && run.control != RunControl::Cancelled {
				// Pin the Skills for execution on this Node.
				if entry.remote {
					repository
						.initialize_remote(&entry.scope, run, agent)
						.await?
				} else {
					repository
						.initialize(&entry.scope, run, agent)
						.await
						.map_err(|error| named("initialize", error))?
				};
			}
		}
		AuthorizedRunTarget::External(seat) => {
			if run.control != RunControl::Cancelled {
				repository
					.initialize_external(&entry.scope, run, seat)
					.await
					.map_err(|error| named("initialize_external", error))?;
			}
		}
	}
	Ok(entry)
}
pub async fn delivery<'o, S: Send>(
	outside: &'o mut crate::OutsideTx,
	repository: &dyn WorkerEntryRepository<S>,
	run: &RunMetadata,
) -> Result<WorkerEntry<'o, S>> {
	acquire(outside, repository, run, false).await
}
#[cfg(test)]
mod tests;
