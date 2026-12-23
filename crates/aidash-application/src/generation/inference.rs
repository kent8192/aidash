//! Attribute completed provider calls to the originating generated agents.
use crate::{
	Result,
	ports::generation::inference::{GenerationInferenceAuthority, GenerationInferenceRepository},
};
use aidash_domain::provider::ModelResponse;
use std::sync::Arc;
use uuid::Uuid;

pub struct Attribution {
	repository: Arc<dyn GenerationInferenceRepository>,
	requests: Vec<Uuid>,
	run: Uuid,
	attempt: Uuid,
}

impl Attribution {
	pub async fn capture(
		scope: &mut dyn GenerationInferenceAuthority,
		repository: Arc<dyn GenerationInferenceRepository>,
		run: Uuid,
		attempt: Uuid,
	) -> Result<Option<Self>> {
		let requests = scope.requests(repository.node_id()).await?;
		Ok((!requests.is_empty()).then_some(Self {
			repository,
			requests,
			run,
			attempt,
		}))
	}
	pub async fn settle(
		self,
		outside: &mut crate::OutsideTx,
		response: &ModelResponse,
	) -> Result<()> {
		let reported = aidash_domain::generation::inference::complete_reported_usage(response);
		self.repository
			.record(outside, &self.requests, self.run, self.attempt, reported)
			.await
	}
}
