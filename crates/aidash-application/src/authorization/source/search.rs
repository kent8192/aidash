//! Home retrieval retains dispatch fences, current source leases and post-result revocation checks.
use crate::{
	Error, Result,
	generation::dispatch,
	ports::authorization::source::search::{SemanticSearchRepository, SemanticSearchScope},
	semantic::remote_journal as journal,
};
use aidash_domain::{
	generation::{dispatch::Input, remote},
	registry::{AgentConfig, rules::digest},
	semantic::{
		Failure,
		indexing::content_digest,
		remote::{Binding, Operation, Receipt, bounded_query, journal::Claim},
		retrieval::Search,
	},
};
use serde_json::json;
pub fn failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		Error::Forbidden(_) | Error::Unauthorized => Failure::Authority,
		Error::Invalid(_)
		| Error::NotFound(_)
		| Error::Domain(aidash_domain::Error::Invalid(_)) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}
pub async fn search<R: SemanticSearchRepository + ?Sized>(
	repository: &R,
	node: &str,
	operation: Operation,
) -> Result<Receipt> {
	operation.validate()?;
	if operation.home_node != repository.home_address() {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let (mut access, description) = repository.description(node, operation.grant_id).await?;
	let result = Box::pin(async {
		if description.semantic.disabled() {
			return Err(Error::RemoteSemantic(Failure::Configuration));
		}
		let bound = access
			.admission_binding(operation.grant_id)
			.await?
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		if bound.admission_id != operation.admission_id {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		access.disclosure_mode(operation.grant_id)?;
		let task = access.disclosure_task(description.task.id).await?;
		let mut query = format!("{}\n{}", task.title, task.description);
		for input in &operation.inputs {
			let message = access.input_message(task.thread_id, input.id).await?;
			if content_digest(&message.content) != input.digest {
				return Err(Error::RemoteSemantic(Failure::Invalidated));
			}
			query.push('\n');
			query.push_str(&message.content);
		}
		if bounded_query(&query, 32768).0 != operation.query
			|| operation.boundary.inputs_digest != digest(&json!(operation.inputs))
			|| task.revision != operation.boundary.task_revision
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let receiver = repository.verify_operation(node, &operation).await?;
		if !receiver {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		journal::prepare(repository.journal(), &operation, &description.semantic).await?;
		let agent = AgentConfig::from_snapshot(&description.inspection.binding_snapshot)?;
		// Read the corpus before the candidates: a change in between leaves an
		// older digest on the operation, so reuse fails closed into a new
		// retrieval and never vouches for entries this search did not see. The
		// read uses the held lease, never a second pool connection.
		let corpus = access.corpus_digest(&description).await?;
		// The current index decides the embedding source. A Tenant-backed source
		// is embedded by this Home as its Tenant's memory-retrieval maintenance
		// (ADR 0006), so a missing or revoked Provider Credential Binding fails
		// at the embedding call, after the same authority checks as before.
		let spec = access.index_spec(task.thread_id).await?;
		let transport_truncated = query.len() > 32768;
		let (query, query_truncated) = bounded_query(&operation.query, spec.max_input_bytes);
		let max_tokens = operation.max_tokens.min(spec.max_result_tokens);
		let input = Search {
			query,

			attachment: None,
			agent: Some(aidash_domain::agent_subject(
				node,
				&description.inspection.agent.id,
				&description.inspection.agent.version,
			)),
			metadata: operation.metadata.clone(),
			limit: spec.max_results,
			max_tokens,
		};
		let prepared = access
			.prepare_search(task.thread_id, &input, &agent)
			.await?;
		let ordinary_digest = prepared.candidate_digest();
		let candidate_digest =
			if let Some(native) = access.native_stamp(&description.semantic).await? {
				digest(&json!({"thread":ordinary_digest,"memory":native}))
			} else {
				ordinary_digest
			};
		let claim = journal::claim(repository.journal(), operation.id).await?;
		let attempt = match claim {
			Claim::Ready(receipt) if receipt.candidate_digest == candidate_digest => {
				return Ok(*receipt);
			}
			Claim::Ready(_) => {
				repository.journal().expire_cached(operation.id).await?;
				match journal::claim(repository.journal(), operation.id).await? {
					Claim::Attempt(attempt) => attempt,
					Claim::Ready(_) => {
						return Err(Error::RemoteSemantic(Failure::Pending));
					}
				}
			}
			Claim::Attempt(attempt) => attempt,
		};
		let mut dispatch_input = None;
		let result: Result<Receipt> = async {
			let result = if prepared.allowed.is_empty() {
				prepared.result
			} else {
				prepared.check_points(repository.vector()).await?;
				let Binding::RequiredHome {
					embedding,
					execution_lineage,
					..
				} = &description.semantic
				else {
					return Err(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					));
				};
				let admission = Input {
					usage: remote::Usage {
						operation_id: operation.id,
						attempt_id: attempt.id,
						dispatcher_node: repository.home_node_id().to_owned(),
						grant_id: operation.grant_id,
						admission_id: operation.admission_id,
						purpose: remote::Purpose::Embedding,
						provider: (**embedding).clone(),
						input_digest: operation.digest()?,
					},
					boundary: json!(operation),
				};
				dispatch::prepare(repository.dispatch(), &admission, node).await?;
				dispatch_input = Some(admission.clone());
				let mut reservations = repository.receiver_reservations(node, &admission).await?;
				remote::verify_receipts(execution_lineage, &reservations, &admission.usage)?;
				reservations.extend(access.reserve_home(&admission.usage).await?);
				dispatch::admitted(repository.dispatch(), &admission, &reservations).await?;
				// Only a PREPARING attempt can be aborted.
				dispatch_input = None;
				journal::dispatched(repository.journal(), &attempt, &json!(reservations)).await?;
				// The query embedding runs with the description lease committed
				// (ADR 0224). Afterwards the candidates are read again; if they
				// changed, the search is retried rather than answered from a
				// candidate set it no longer holds.
				access.leave().await?;
				let embedding = repository
					.embedding(&description.source_tenant)
					.embed(
						&spec.embedding,
						aidash_domain::semantic::EmbeddingInput::Text(&input.query),
					)
					.await?;
				// A successful provider response is billable even if the
				// grant was revoked while the description lease was away.
				dispatch::finish(
					repository.dispatch(),
					repository.settlement(),
					&admission,
					remote::Finalization::Settled {
						reported: embedding.tokens.and_then(|n| i64::try_from(n).ok()),
					},
				)
				.await?;
				access.reenter().await?;
				// The grant's admission and Task are read again: the embedding
				// held neither, so a revocation or a new admission refuses here.
				let bound =
					access
						.admission_binding(operation.grant_id)
						.await?
						.ok_or(Error::Forbidden(
							aidash_domain::settlement::ForbiddenReason::Unspecified,
						))?;
				if bound.admission_id != operation.admission_id
					|| access.disclosure_task(description.task.id).await?.revision != task.revision
				{
					return Err(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					));
				}
				let current = access
					.prepare_search(task.thread_id, &input, &agent)
					.await?;
				if current.candidate_digest() != prepared.candidate_digest()
					|| current.index.revision != prepared.index.revision
					|| current.spec.embedding != prepared.spec.embedding
				{
					return Err(Error::RemoteSemantic(Failure::Unavailable));
				}
				access.finish_search(current, &embedding.vector).await?
			};
			let mut receipt = Receipt {
				memory: None,
				operation_id: operation.id,
				operation_digest: operation.digest()?,
				home_node: repository.home_address().to_owned(),
				tenant: description.source_tenant.clone(),
				thread_id: task.thread_id,
				grant_id: operation.grant_id,
				admission_id: operation.admission_id,
				executor: input.agent.clone().ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?,
				binding: description.semantic.clone(),
				retrieved_at: chrono::Utc::now(),
				query_truncated: query_truncated || transport_truncated,
				candidate_digest,
				sources: vec![],
				result,
				estimated_tokens: 0,
			};
			if description.semantic.native().is_some() {
				// Reserve every wrapper, exact binding and ordinary result before
				// retrieving native units. Native uses conservative UTF-8 byte caps.
				let overhead = serde_json::to_vec(&receipt)?.len() + 32;
				if overhead >= max_tokens {
					return Err(Error::RemoteSemantic(Failure::ContextBudget));
				}
				receipt.memory = access
					.native_context(
						node,
						&description.semantic,
						&operation,
						attempt.cycle,
						max_tokens - overhead,
					)
					.await?;
			}
			receipt.fit_budget(max_tokens)?;
			journal::complete(repository.journal(), &attempt, &receipt, &corpus).await?;
			Ok(receipt)
		}
		.await;
		match result {
			Ok(receipt) => Ok(receipt),
			Err(error) => {
				let reason =
					journal::failed(repository.journal(), &attempt, failure(&error)).await?;
				if let Some(input) = dispatch_input {
					let _ = dispatch::finish(
						repository.dispatch(),
						repository.settlement(),
						&input,
						remote::Finalization::Aborted {},
					)
					.await;
				}
				Err(Error::RemoteSemantic(reason))
			}
		}
	})
	.await;
	let receipt = access.finish(result).await?;
	// Release pre-dispatch leases and reacquire after the response. A queued
	// revocation must be observed before source text leaves the Home node.
	let (access, _) = repository.description(node, operation.grant_id).await?;
	access.finish(Ok(receipt)).await
}

#[cfg(test)]
mod tests;
