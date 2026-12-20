//! Lifecycle decisions and retirement are shared by HTTP and recovery callers.
use crate::tenancy::TenancyScope;
use crate::{
	Error, Result,
	ports::generation::lifecycle::{GenerationControls, GenerationLifecycleScope},
};
use aidash_domain::{
	generation::requests::{Action, Control, Request},
	identity::Principal,
};
use serde_json::json;
use uuid::Uuid;

pub async fn control(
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
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	};
	if caller != tenant {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	// The Task's Read dependencies may need other Nodes, which cannot be asked
	// under the exclusive lock; a shared lease checks them first (#751).
	if !repository.visible_shared(tenant, id).await? {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let mut scope = repository.begin(&TenancyScope::tenant(tenant)?).await?;
	let result = async {
		let job = scope.load(tenant, id).await?;
		if !scope.visible_row(&job).await? {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if !scope.decide(&job, input.action.authorization()).await? {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if matches!(input.action, Action::Approve) && !scope.decide_catalog(&job).await? {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		control_in(scope.as_mut(), &job, input, actor).await
	}
	.await;
	let job = scope.finish(result).await?;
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
	status: &str,
	actor: &str,
	reason: &str,
) -> Result<Request> {
	let terminal = matches!(
		status,
		"COMPLETED" | "DENIED" | "STOPPED" | "EXPIRED" | "FAILED" | "DELETED"
	);
	if terminal && !job.quota_released {
		let unused_calls = scope.unused(job).await?;
		scope.release_policy(job, &unused_calls).await?;
		scope.mark_quota_released(job).await?;
	}
	if matches!(status, "STOPPED" | "EXPIRED" | "DELETED") {
		scope.cancel_runs(job).await?;
	}
	if terminal {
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
	if job.is_local() {
		scope
			.event(
				job.thread_id,
				"generation.changed",
				json!({"id":job.id,"task_id":job.task_id,"policy_id":job.policy_id,"status":status}),
			)
			.await?;
	}
	Ok(updated)
}
#[cfg(test)]
mod tests;
