//! Pinned embedding authority and durable ancestor accounting apply to every caller.
use crate::{
	Error, Result,
	authorization::catalog,
	ports::generation::embedding::{GenerationEmbeddingAuthority, GenerationEmbeddingRepository},
};
use aidash_domain::{
	generation::embedding::Attempt,
	registry::EntityRef,
	semantic::{EmbeddingConfig, EmbeddingInput},
};
use std::sync::Arc;
use uuid::Uuid;

pub use aidash_domain::generation::embedding::Origin;

pub struct Reservation {
	repository: Arc<dyn GenerationEmbeddingRepository>,
	requests: Vec<Uuid>,
	attempt: Uuid,
}

/// An authority-checked input to a single atomic reservation; callers cannot mint it.
pub struct Approved {
	node: String,
	provider: EntityRef,
	requests: Vec<Uuid>,
}

impl Reservation {
	/// Consuming a receipt prevents the same response from refunding twice.
	pub async fn settle(self, reported: Option<u64>) -> Result<()> {
		let reported = reported.and_then(|n| i64::try_from(n).ok());
		let mut transaction = self.repository.begin().await?;
		for request in self.requests {
			transaction.report(request, self.attempt, reported).await?;
		}
		transaction.commit().await?;
		Ok(())
	}
}

/// Validate inherited authority and all provider pins before charging any ancestor.
pub async fn reserve(
	scope: &mut dyn GenerationEmbeddingAuthority,
	repository: Arc<dyn GenerationEmbeddingRepository>,
	thread: Uuid,
	config: &EmbeddingConfig,
	text: &str,
	origin: Origin,
) -> Result<Option<Reservation>> {
	reserve_many(&mut [scope], repository, thread, config, text, origin).await
}

/// Reserve a validated text or image input under the current authority.
pub async fn reserve_input(
	scope: &mut dyn GenerationEmbeddingAuthority,
	repository: Arc<dyn GenerationEmbeddingRepository>,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Option<Reservation>> {
	input.validate(config)?;
	let approved = authorize(scope, repository.node_id(), config)
		.await?
		.into_iter()
		.collect();
	reserve_approved(approved, repository, thread, input, origin).await
}

/// Validate each contributing lease before atomically charging their ancestor union.
pub async fn reserve_many(
	scopes: &mut [&mut dyn GenerationEmbeddingAuthority],
	repository: Arc<dyn GenerationEmbeddingRepository>,
	thread: Uuid,
	config: &EmbeddingConfig,
	text: &str,
	origin: Origin,
) -> Result<Option<Reservation>> {
	let mut approved = vec![];
	for scope in scopes {
		if let Some(origin) = authorize(*scope, repository.node_id(), config).await? {
			approved.push(origin);
		}
	}
	reserve_approved(
		approved,
		repository,
		thread,
		EmbeddingInput::Text(text),
		origin,
	)
	.await
}

/// All checks precede this transaction, including when native callers suspend leases.
pub async fn reserve_approved(
	approved: Vec<Approved>,
	repository: Arc<dyn GenerationEmbeddingRepository>,
	thread: Uuid,
	input: EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Option<Reservation>> {
	let mut requests = std::collections::BTreeSet::new();
	let mut reference = None;
	for Approved {
		node,
		provider,
		requests: jobs,
	} in approved
	{
		if node != repository.node_id() {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if reference
			.as_ref()
			.is_some_and(|approved| approved != &provider)
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		reference = Some(provider);
		requests.extend(jobs);
	}
	let Some(reference) = reference else {
		return Ok(None);
	};
	let requests: Vec<_> = requests.into_iter().collect();
	let request_bytes = i64::try_from(input.byte_len())
		.map_err(|_| Error::Invalid("embedding input reservation overflow".into()))?;
	let attempt = Attempt {
		id: Uuid::new_v4(),
		thread,
		origin,
		provider: reference,
		request_bytes,
	};
	let mut transaction = repository.begin().await?;
	for request in &requests {
		transaction.charge(*request).await?;
		transaction.reserve(*request, &attempt).await?;
	}
	transaction.commit().await?;
	Ok(Some(Reservation {
		repository,
		requests,
		attempt: attempt.id,
	}))
}

pub async fn authorize(
	scope: &mut dyn GenerationEmbeddingAuthority,
	node: &str,
	config: &EmbeddingConfig,
) -> Result<Option<Approved>> {
	authorize_for_search(scope, node, config, false).await
}

/// Optional Thread-index recall can skip an embedding the generated chain did
/// not approve. Other authority failures still propagate.
pub async fn authorize_for_search(
	scope: &mut dyn GenerationEmbeddingAuthority,
	node: &str,
	config: &EmbeddingConfig,
	optional: bool,
) -> Result<Option<Approved>> {
	let refusal = |error| {
		if optional {
			Error::SemanticUnavailable
		} else {
			error
		}
	};
	let jobs = scope.requests(node).await?;
	let Some(first) = jobs.first() else {
		return Ok(None);
	};
	super::publication::require_live(
		scope.live(),
		node,
		first.task_id,
		&EntityRef {
			id: first.agent_id.clone(),
			version: first.agent_version.clone(),
		},
	)
	.await?;
	let mut reference = None;
	for job in &jobs {
		let approved = scope.pinned_policy(job).await?.embedding.ok_or_else(|| {
			refusal(Error::Invalid(
				"generated semantic memory requires an approved embedding provider".into(),
			))
		})?;
		if reference
			.as_ref()
			.is_some_and(|reference| reference != &approved.provider)
		{
			return Err(refusal(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			)));
		}
		reference = Some(approved.provider);
	}
	let reference = reference.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	catalog::entry(scope.catalog(), &reference, "registry.read").await?;
	let entry = catalog::entry(scope.catalog(), &reference, "embedding.invoke").await?;
	if entry.kind != "embedding"
		|| serde_json::from_value::<EmbeddingConfig>(entry.config)? != *config
	{
		return Err(refusal(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		)));
	}
	Ok(Some(Approved {
		node: node.to_owned(),
		provider: reference,
		requests: jobs.iter().map(|job| job.id).collect(),
	}))
}

/// A generated Agent may use its Reference Document embedding only when
/// every ancestor approved that exact Registry version in Generation Policy.
pub async fn require_reference_policy(
	scope: &mut dyn GenerationEmbeddingAuthority,
	node: &str,
	reference: &EntityRef,
) -> Result<()> {
	for job in scope.requests(node).await? {
		let approved = scope.pinned_policy(&job).await?.embedding;
		if approved
			.as_ref()
			.is_none_or(|policy| &policy.provider != reference)
		{
			return Err(Error::Invalid(
				"reference embedding must match every ancestor Generation Policy embedding".into(),
			));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
