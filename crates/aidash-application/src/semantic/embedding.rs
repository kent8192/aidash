//! Reserve, invoke, and settle embedding usage under one current authority scope.
use crate::{
	Error, Result,
	ports::{
		EmbeddingProvider,
		semantic::embedding::{EmbeddingAllowance, SemanticEmbeddingScope},
	},
};
use aidash_domain::{
	generation::embedding::Origin,
	semantic::{EmbeddingConfig, Failure},
};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
impl EmbeddingAllowance for crate::generation::embedding::Reservation {
	async fn settle(
		self: Box<Self>,
		outside: &mut crate::OutsideTx,
		reported: Option<u64>,
	) -> Result<()> {
		Self::settle(*self, outside, reported).await
	}
}
/// Provider failure keeps the committed reservation conservatively charged.
pub async fn invoke(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn SemanticEmbeddingScope,
	provider: &dyn EmbeddingProvider,
	thread: Uuid,
	config: &EmbeddingConfig,
	text: &str,
	origin: Origin,
) -> Result<Vec<f32>> {
	invoke_input(
		outside,
		scope,
		provider,
		thread,
		config,
		aidash_domain::semantic::EmbeddingInput::Text(text),
		origin,
	)
	.await
}

pub async fn invoke_input(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn SemanticEmbeddingScope,
	provider: &dyn EmbeddingProvider,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Vec<f32>> {
	let reservation = reserve_input(scope, thread, config, input, origin).await?;
	call_input(outside, provider, config, input, reservation).await
}

/// Validate the input and reserve its allowance under the caller's
/// authority, in the caller's transaction.
pub async fn reserve_input(
	scope: &mut dyn SemanticEmbeddingScope,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Option<Box<dyn EmbeddingAllowance>>> {
	input.validate(config)?;
	scope.reserve(thread, config, input, origin).await
}

/// Send a reserved embedding and settle its allowance. It takes no scope:
/// the caller holds no transaction while it waits (ADR 0224, ADR 0234).
pub async fn call_input(
	outside: &mut crate::OutsideTx,
	provider: &dyn EmbeddingProvider,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	reservation: Option<Box<dyn EmbeddingAllowance>>,
) -> Result<Vec<f32>> {
	let output = provider
		.embed(outside, config, input)
		.await
		.map_err(|error| match error {
			// Pure destination-policy refusals occur before I/O and retain the
			// Tenant's precise reason, including for Keyless embeddings.
			Error::Domain(_) => error,
			// A rejected key (401–403) or a broken response contract is not an
			// outage: keep its typed reason so the Run pauses instead of retrying.
			Error::RemoteSemantic(reason) if !reason.transient() => error,
			// A Keyless endpoint the Deployment does not permit (ADR 0036) is
			// refused, not unavailable.
			Error::Forbidden | Error::ForbiddenBecause(_) => error,
			// The Run holds no pin for this provider (#1476): a missing binding,
			// not an outage, so callers can fall back without retrying.
			Error::ProviderUnbound { .. } => error,
			// Tenant access failures are admission/state failures, never a retryable
			// provider outage. Preserve them without changing self-hosted diagnostics.
			Error::Invalid(_) | Error::NotFound(_) | Error::Conflict(_)
				if config.provider_credential.is_some() =>
			{
				error
			}
			// Transport failures, timeouts and 408/429/5xx are a transient outage,
			// typed so a Run retries them; nothing else is (#233).
			Error::RemoteSemantic(_)
			| Error::Upstream(_)
			| Error::Internal(_)
			| Error::Unavailable(_) => Error::RemoteSemantic(Failure::Unavailable),
			_ => Error::SemanticUnavailable,
		})?;
	if let Some(reservation) = reservation {
		reservation.settle(outside, output.tokens).await?;
	}
	Ok(output.vector)
}
#[cfg(test)]
mod tests;
