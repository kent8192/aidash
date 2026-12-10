//! Capture local usage attribution or authorize a remote provider call.
use crate::{Result, ports::execution::admission::InferenceAdmissionRepository};
use aidash_domain::provider::ModelRequest;
use uuid::Uuid;
pub async fn admit<R: Send>(
	repository: &dyn InferenceAdmissionRepository<R>,
	attempt: Uuid,
	request: &ModelRequest,
) -> Result<Option<R>> {
	if repository.remote() {
		repository.suspend().await?;
		let reservation = repository
			.admit_remote(
				attempt,
				request.inference_digest(),
				request.response_format.as_ref()
					== Some(&aidash_domain::context::summary::SummaryContent::response_format()),
			)
			.await?;
		return Ok(Some(reservation));
	}
	repository.local_attribution(attempt).await
}
#[cfg(test)]
mod tests;
