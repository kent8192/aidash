//! Lifecycle decisions and retirement are shared by HTTP and recovery callers.
use crate::tenancy::TenancyScope;
use crate::{
	Error, Result,
	ports::generation::lifecycle::{GenerationControls, GenerationLifecycleScope},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::requests::{Action, Control, Request},
	identity::Principal,
};
use serde_json::json;
use uuid::Uuid;

pub async fn control(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationControls,
	tenant: &str,
	id: Uuid,
	input: &Control,
) -> Result<Request> {
	// Generation requests are Tenant content: only a Subject of the Tenant
	// controls them (#484).
	let Principal::Subject {
		tenant: caller,
		subject: actor,
		..
	} = repository.principal()
	else {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	};
	if caller != tenant {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	// The Task's Read dependencies may need other Nodes, which cannot be asked
	// under the exclusive lock; a shared lease checks them first (#751).
	if !repository.visible_shared(outside, tenant, id).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	let scope = TenancyScope::tenant(tenant)?;
	let job = crate::ports::generation::lifecycle::in_scope(
		repository,
		outside,
		&scope,
		move |control, _| {
			Box::pin(async move {
				let job = control.load(tenant, id).await?;
				if !control.visible_row(&job).await? {
					return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
				}
				if !control.decide(&job, input.action.authorization()).await? {
					return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
				}
				if matches!(input.action, Action::Approve) && !control.decide_catalog(&job).await? {
					return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
				}
				control_in(control, &job, input, actor).await
			})
		},
	)
	.await?;
	repository.notify();
	Ok(job)
}
pub async fn control_in(
	scope: &mut dyn GenerationLifecycleScope,
	job: &Request,
	input: &Control,
	actor: &str,
) -> Result<Request> {
	aidash_domain::nonempty(&input.reason, "control reason")?;
	if input.reason.len() > 4096 {
		return Err(Error::Invalid("control reason exceeds 4096 bytes".into()));
	}
	let status = input.action.status();
	if scope.replay(job, status, actor, input).await? {
		return scope.load(&job.tenant, job.id).await;
	}
	if job.status == status {
		return Err(Error::Conflict(
			"generation decision already recorded".into(),
		));
	}
	if !input.action.accepts(job) {
		return Err(Error::Conflict(
			"invalid generation state transition".into(),
		));
	}
	if matches!(input.action, Action::Approve) && job.expires_at <= scope.now() {
		return Err(Error::Conflict("generation request expired".into()));
	}
	transition(scope, job, status, actor, &input.reason).await
}
pub async fn transition(
	scope: &mut dyn GenerationLifecycleScope,
	job: &Request,
	status: GenerationStatus,
	actor: &str,
	reason: &str,
) -> Result<Request> {
	let effects = job.phase().transition(status, job.quota_released)?;
	if effects.release_quota {
		let unused_calls = scope.unused(job).await?;
		scope.release_policy(job, &unused_calls).await?;
		scope.mark_quota_released(job).await?;
	}
	if effects.cancel_runs {
		scope.cancel_runs(job).await?;
	}
	if effects.retire_authority {
		let mut snapshot = scope.authority(&job.tenant).await?;
		let subject = job.executor_subject(scope.node_id());
		if let Some(subject) = snapshot.bundle.subjects.get_mut(&subject)
			&& subject.enabled
		{
			subject.enabled = false;
			snapshot.revision = snapshot
				.revision
				.checked_add(1)
				.ok_or_else(|| Error::Invalid("authorization revision exhausted".into()))?;
			scope.save_authority(job, &snapshot, actor).await?;
		}
		if let Some(revision) = scope.retire_catalog(job).await? {
			// The exact retirement revision is the historical-read proof; a
			// later catalog change supersedes it even in this transaction.
			scope.record_retirement(job, revision, actor).await?;
		}
	}
	let updated = scope.update_status(job, status).await?;
	scope.history(job, status, actor, reason).await?;
	announce(scope, job, status).await?;
	Ok(updated)
}

/// Makes a request `ACTIVE` without its event. The delegation of its Task needs
/// the new status and takes locks that precede those of an event (ADR 0256), so
/// the caller sends the event with [`announce`] once it has delegated.
pub async fn activate(
	scope: &mut dyn GenerationLifecycleScope,
	job: &Request,
	actor: &str,
	reason: &str,
) -> Result<()> {
	scope.update_status(job, GenerationStatus::Active).await?;
	scope
		.history(job, GenerationStatus::Active, actor, reason)
		.await
}

/// Sends the event of a status that a request has reached.
pub async fn announce(
	scope: &mut dyn GenerationLifecycleScope,
	job: &Request,
	status: GenerationStatus,
) -> Result<()> {
	if job.is_local() {
		scope
			.event(
				job.thread_id,
				"generation.changed",
				json!({"id":job.id,"task_id":job.task_id,"policy_id":job.policy_id,"status":status}),
			)
			.await?;
	}
	Ok(())
}
#[cfg(test)]
mod tests;
