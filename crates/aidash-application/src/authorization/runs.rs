//! Resuming a Run retains the current subject scope and commits before waking workers.
//! Pausing and cancelling never depend on what the Run has read, so they have
//! their own check where a Subject's content-free management route answers them.
use crate::{
	Error, OutsideTx, Result,
	ports::authorization::runs::{ControlPurpose, RunControlRepository, RunControlScope},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{RunInspection, run_state::RunReadsBlock};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

async fn with_run_control(
	repository: &dyn RunControlRepository,
	outside: &mut OutsideTx,
	purpose: ControlPurpose,
	work: impl for<'s> FnOnce(
		&'s mut dyn RunControlScope,
	) -> futures_util::future::BoxFuture<'s, Result<RunInspection>>
	+ Send
	+ '_,
) -> Result<RunInspection> {
	let slot = Arc::new(Mutex::new(None::<RunInspection>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			purpose,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					let run = work(scope).await?;
					*slot_for_work.lock().expect("run control slot") = Some(run);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("run control slot")
		.take()
		.ok_or_else(|| Error::Internal("run control scope lost its run".into()))
}

pub async fn resume(
	repository: &dyn RunControlRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<RunInspection> {
	let run = with_run_control(
		repository,
		outside,
		ControlPurpose::MayRenew,
		move |scope| Box::pin(resume_in(scope, id)),
	)
	.await?;
	repository.committed(&run);
	repository.notify();
	Ok(run)
}
pub async fn recompact(
	repository: &dyn RunControlRepository,
	outside: &mut OutsideTx,
	id: Uuid,
	pause_id: Uuid,
) -> Result<RunInspection> {
	let run = with_run_control(
		repository,
		outside,
		ControlPurpose::MayRenew,
		move |scope| Box::pin(recompact_in(scope, id, pause_id)),
	)
	.await?;
	repository.committed(&run);
	repository.notify();
	Ok(run)
}
/// Whether the caller may control `id`, committing the authority read.
pub async fn authorize_run(
	repository: &dyn RunControlRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<RunInspection> {
	with_run_control(repository, outside, ControlPurpose::Inspect, move |scope| {
		Box::pin(authorize(scope, id))
	})
	.await
}

/// The current authority to control `id`: the Run is visible and `run.control`
/// is allowed. A caller that may stop its Live preview without controlling the
/// Run checks its own requester relation instead (ADR 0070).
pub async fn authorize(scope: &mut dyn RunControlScope, id: Uuid) -> Result<RunInspection> {
	let run = in_thread(scope, id).await?;
	if !scope.run_visible(&run).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	require_control(scope, id).await?;
	Ok(run)
}

async fn in_thread(scope: &mut dyn RunControlScope, id: Uuid) -> Result<RunInspection> {
	let raw = scope
		.run(id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let run = raw.inspect();
	let thread = scope.thread(run.thread_id).await?;
	scope.set_context(thread.attributes.clone());
	scope.require(&thread, "thread.read").await?;
	Ok(run)
}

async fn require_control(scope: &mut dyn RunControlScope, id: Uuid) -> Result<()> {
	let resource = scope.resource("run", &id.to_string(), json!({}));
	scope.require(&resource, "run.control").await
}

/// Whether the caller is the subject the Run acts for.
async fn is_own_grant(scope: &mut dyn RunControlScope, id: Uuid) -> Result<bool> {
	let grant = scope
		.lock_execution_grant(id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let identity = scope.identity();
	Ok(grant.tenant == identity.tenant && grant.root_subject == identity.subject)
}

/// Only the subject the Run acts for may resume it.
async fn require_own_grant(scope: &mut dyn RunControlScope, id: Uuid) -> Result<()> {
	if is_own_grant(scope, id).await? {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	}
}

/// What the Run's reads say about letting it go on, for a caller who is not yet known to be
/// allowed to learn it. `None` when the Run is visible to the caller's policy.
async fn reads_block(
	scope: &mut dyn RunControlScope,
	run: &RunInspection,
) -> Result<Option<RunReadsBlock>> {
	if scope.run_visible(run).await? {
		return Ok(None);
	}
	scope
		.run_reads_block(run)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		.map(Some)
}

/// A Run whose Binding names a definition that may no longer be used would be refused at its
/// next worker boundary: say so now instead of waking it (#769). A Run that has ended, or whose
/// cancellation is requested, is not woken whatever it uses, and the control itself answers that.
/// Resuming and declining both let the Run go on, so both ask it (#763).
async fn use_block(
	scope: &mut dyn RunControlScope,
	run: &RunInspection,
) -> Result<Option<RunReadsBlock>> {
	let open = !run.phase.is_terminal() && run.control != aidash_domain::RunControl::Cancelled;
	if !open {
		return Ok(None);
	}
	scope.use_block(run).await
}

/// A paused Run that stopped because something it read changed (`invalidated`). Its context
/// already holds the obsolete text, so no resume can let it go on: only a Follow-up Task can
/// (#127). Its disclosure is withheld for the same reason, so this is asked before the read walk.
fn invalidated(run: &RunInspection) -> bool {
	run.control == aidash_domain::RunControl::Paused
		&& !run.phase.is_terminal()
		&& run.recovery.as_ref().and_then(|r| r.semantic_reason)
			== Some(aidash_domain::semantic::Failure::Invalidated)
}

pub async fn resume_in(scope: &mut dyn RunControlScope, id: Uuid) -> Result<RunInspection> {
	authorize_resume(scope, id).await?;
	let credential = scope.identity().credential_id;
	scope.update_credential(id, credential).await?;
	scope.resume_run(id).await
}

pub async fn recompact_in(
	scope: &mut dyn RunControlScope,
	id: Uuid,
	pause_id: Uuid,
) -> Result<RunInspection> {
	if !scope.is_human() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	}
	authorize_resume(scope, id).await?;
	let credential = scope.identity().credential_id;
	scope.update_credential(id, credential).await?;
	scope.recompact_run(id, pause_id).await
}

/// The local permissions a resume of `id` needs: the Thread, `run.control`, being the
/// subject the Run acts for, and what the Run read and uses. A manual resume and the automatic
/// resume after a lifted suspension (#876 decision 16) both ask it.
pub async fn authorize_resume(scope: &mut dyn RunControlScope, id: Uuid) -> Result<RunInspection> {
	scope.hold_own_grant(id).await?;
	let run = in_thread(scope, id).await?;
	let invalidated = invalidated(&run);
	let block = if invalidated {
		None
	} else {
		reads_block(scope, &run).await?
	};
	// Only someone who could otherwise resume the Run learns what blocks it.
	require_control(scope, id).await?;
	require_own_grant(scope, id).await?;
	if invalidated {
		return Err(Error::ResumeBlocked(RunReadsBlock::SourceChanged));
	}
	if let Some(block) = block {
		return Err(Error::ResumeBlocked(block));
	}
	if let Some(block) = use_block(scope, &run).await? {
		return Err(Error::ResumeBlocked(block));
	}
	Ok(run)
}

/// The longest key a person can name a call by; invocation keys are far shorter.
const CALL_KEY_LIMIT: usize = 256;

/// A person answers the call a Run is paused on, so the Run goes on without it (#763).
pub async fn decline_call(
	repository: &dyn RunControlRepository,
	outside: &mut OutsideTx,
	id: Uuid,
	call: &str,
	rest_of_run: bool,
) -> Result<RunInspection> {
	let call = call.to_owned();
	let run = with_run_control(
		repository,
		outside,
		ControlPurpose::MayRenew,
		move |scope| Box::pin(async move { decline_call_in(scope, id, &call, rest_of_run).await }),
	)
	.await?;
	repository.committed(&run);
	repository.notify();
	Ok(run)
}

/// The Run's person (under the same check as resuming) or a holder of `run.decline_call` may
/// decline. Declining lets the Run go on, so it checks what the Run read, as resuming does. The
/// Run's person also has to be able to read the Run; someone else does not.
pub async fn decline_call_in(
	scope: &mut dyn RunControlScope,
	id: Uuid,
	call: &str,
	rest_of_run: bool,
) -> Result<RunInspection> {
	if call.is_empty() || call.len() > CALL_KEY_LIMIT {
		return Err(Error::Invalid("call key is empty or too long".into()));
	}
	scope.hold_own_grant(id).await?;
	let run = in_thread(scope, id).await?;
	// A Run another Node executes is declined from its Home, never by this Node's people.
	if !run.is_local(scope.node_id()) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let own = is_own_grant(scope, id).await?;
	let block = if own {
		require_control(scope, id).await?;
		// The Run's person is held to what resuming checks, including reading the Run.
		reads_block(scope, &run).await?
	} else {
		let resource = scope.resource("run", &id.to_string(), json!({}));
		scope.require(&resource, "run.decline_call").await?;
		// Anyone else needs the Thread and the action, not the Run's content (a Working Area
		// is private to its owner): only what the Run read has to be readable (#763).
		scope.run_reads_stop(&run).await?
	};
	if let Some(block) = block {
		return Err(Error::ResumeBlocked(block));
	}
	if let Some(block) = use_block(scope, &run).await? {
		return Err(Error::ResumeBlocked(block));
	}
	// Only the Run's person takes the Run over; anyone else's decline leaves its credential.
	if own {
		let credential = scope.identity().credential_id;
		scope.update_credential(id, credential).await?;
	}
	scope.decline_call(id, call, rest_of_run).await
}
#[cfg(test)]
mod tests;
