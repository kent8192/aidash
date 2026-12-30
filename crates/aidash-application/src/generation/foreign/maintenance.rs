//! Foreign cancellation remains durable across lost RPCs and worker restarts.
use crate::{Error, Result, ports::generation::foreign::maintenance::ForeignGenerationMaintenance};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::generation::{intent::Intent, requests::Request};
use uuid::Uuid;

pub async fn deliver_cancel(
	outside: &mut crate::OutsideTx,
	repository: &dyn ForeignGenerationMaintenance,
	id: Uuid,
	target: &str,
) -> Result<()> {
	let visibility = repository.begin_visibility(outside).await?;
	let reserved = repository.reserve_retry(outside, id).await?;
	drop(visibility);
	if reserved == 0 {
		return Ok(());
	}
	if !repository.send_cancel(outside, target, id).await? {
		return Err(Error::Conflict(
			"remote generation cancellation was not acknowledged".into(),
		));
	}
	repository.mark_delivered(outside, id).await
}

pub async fn terminate(
	outside: &mut crate::OutsideTx,
	repository: &dyn ForeignGenerationMaintenance,
	requested: &Request,
	status: GenerationStatus,
) -> Result<()> {
	repository
		.with_terminal(
			outside,
			requested,
			Box::new(move |scope, _| {
				Box::pin(async move {
					let job = scope.load(&requested.tenant, requested.id).await?;
					if job.active() {
						scope
							.transition(
								&job,
								status,
								"generation-service",
								"foreign generation lifecycle reconciled",
							)
							.await?;
					}
					Ok(())
				})
			}),
		)
		.await?;
	repository.notify();
	Ok(())
}

pub async fn cancel_at(
	outside: &mut crate::OutsideTx,
	repository: &dyn ForeignGenerationMaintenance,
	source: &str,
	id: Uuid,
) -> Result<bool> {
	if let Some(job) = repository.cancel_job(outside, source, id).await? {
		terminate(outside, repository, &job, GenerationStatus::Stopped).await?;
	}
	Ok(true)
}

pub async fn reconcile(
	outside: &mut crate::OutsideTx,
	repository: &dyn ForeignGenerationMaintenance,
) -> Result<()> {
	let visibility = repository.begin_visibility(outside).await?;
	let pending = repository.pending(outside).await?;
	drop(visibility);
	for (id, binding) in pending {
		let intent: Intent = serde_json::from_value(binding)?;
		if let Err(error) = deliver_cancel(outside, repository, id, &intent.target_node).await {
			repository.warn_cancel(id, &error, true);
		}
	}
	// Start a new Visibility Epoch for the local job scan.
	let _visibility = repository.begin_visibility(outside).await?;
	for job in repository.jobs(outside).await? {
		let status = if job.expires_at <= repository.now() {
			GenerationStatus::Expired
		} else if let Some(id) = job.admission_id {
			match repository.run_phase(outside, id).await?.as_str() {
				"COMPLETED" => GenerationStatus::Completed,
				"CANCELLED" => GenerationStatus::Stopped,
				_ => GenerationStatus::Failed,
			}
		} else {
			GenerationStatus::Expired
		};
		// A busy Tenant waits for the next pass, without holding up other Tenants' jobs.
		match terminate(outside, repository, &job, status).await {
			Err(Error::PolicyBusy { .. }) => {}
			result => result?,
		}
	}
	Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
