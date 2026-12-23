//! Home retrieval retains dispatch fences, current source leases and post-result revocation checks.
use crate::{
	Error, Result,
	generation::dispatch,
	ports::authorization::source::search::{SemanticSearchRepository, SemanticSearchScope},
	semantic::remote_journal as journal,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	context::source::QueryMaterial,
	generation::{dispatch::Input, remote},
	registry::{AgentConfig, rules::digest},
	semantic::{
		Failure,
		indexing::content_digest,
		remote::{Binding, MAX_QUERY_BYTES, Operation, Receipt, bounded_query, journal::Claim},
		retrieval::Search,
	},
};
use serde_json::json;
pub fn failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		Error::Forbidden | Error::ForbiddenBecause(_) | Error::Unauthorized => Failure::Authority,
		Error::Invalid(_)
		| Error::NotFound(_)
		| Error::Domain(aidash_domain::Error::Invalid(_)) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}
pub async fn search<R: SemanticSearchRepository + ?Sized>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	node: &str,
	operation: Operation,
) -> Result<Receipt> {
	operation.validate()?;
	if operation.home_node != repository.home_address() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	enum Phase1 {
		Done(Receipt),
		NativeContext {
			description: aidash_domain::federation::execution::Description,
			receipt: Receipt,
			corpus: String,
			max_tokens: usize,
			remaining: usize,
			attempt: aidash_domain::semantic::remote::journal::Attempt,
		},
		Dispatch {
			description: aidash_domain::federation::execution::Description,
			task_id: uuid::Uuid,
			thread_id: uuid::Uuid,
			task_revision: i64,
			corpus: String,
			spec: aidash_domain::semantic::indexing::IndexingSpec,
			input: Search,
			agent: AgentConfig,
			prepared_digest: String,
			prepared_index_revision: i64,
			prepared_embedding: aidash_domain::semantic::EmbeddingConfig,
			candidate_digest: String,
			query_truncated: bool,
			transport_truncated: bool,
			max_tokens: usize,
			attempt: aidash_domain::semantic::remote::journal::Attempt,
			admission: Input,
		},
	}
	let (mut access, description) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let phase1: Result<Phase1> = Box::pin(async {
		if description.semantic.disabled() {
			return Err(Error::RemoteSemantic(Failure::Configuration));
		}
		let bound = access
			.admission_binding(operation.grant_id)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		if bound.admission_id != operation.admission_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		access.disclosure_mode(operation.grant_id)?;
		let task = access.disclosure_task(description.task.id).await?;
		let mut inputs = Vec::with_capacity(operation.inputs.len());
		for input in &operation.inputs {
			let message = access.input_message(task.thread_id, input.id).await?;
			if content_digest(&message.content) != input.digest {
				return Err(Error::RemoteSemantic(Failure::Invalidated));
			}
			inputs.push((input.clone(), message.content));
		}
		// The Home derives the query from its own texts; the Receiver's is only
		// compared with it.
		let authorized = QueryMaterial::for_task(&task, &inputs, MAX_QUERY_BYTES);
		if authorized.text != operation.query
			|| operation.boundary.inputs_digest != digest(&json!(operation.inputs))
			|| task.revision != operation.boundary.task_revision
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		let receiver = repository.verify_operation(node, &operation).await?;
		if !receiver {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		journal::prepare(
			repository.journal(),
			outside,
			&operation,
			&description.semantic,
		)
		.await?;
		let agent = AgentConfig::from_snapshot(&description.inspection.binding_snapshot)?;
		// Read the corpus before the candidates: a change in between leaves an
		// older digest on the operation, so reuse fails closed into a new
		// retrieval and never vouches for entries this search did not see. The
		// read uses the held lease, never a second pool connection.
		let corpus = access.corpus_digest(&description).await?;
		let spec = access.index_spec(task.thread_id).await?;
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
		let mut expired = false;
		let attempt = loop {
			match journal::claim(repository.journal(), outside, operation.id).await? {
				Claim::Attempt(attempt) => break attempt,
				Claim::Ready { receipt, .. } if receipt.candidate_digest == candidate_digest => {
					return Ok(Phase1::Done(*receipt));
				}
				Claim::Ready { .. } if expired => {
					return Err(Error::RemoteSemantic(Failure::Pending));
				}
				Claim::Ready { fence, .. } => {
					repository
						.journal()
						.expire_cached(operation.id, fence)
						.await?;
					expired = true;
				}
			}
		};
		let mut dispatch_input = None;
		let outcome: Result<Phase1> = async {
			if prepared.allowed.is_empty() {
				let mut receipt = Receipt {
					memory: None,
					operation_id: operation.id,
					operation_digest: operation.digest()?,
					home_node: repository.home_address().to_owned(),
					tenant: description.source_tenant.clone(),
					thread_id: task.thread_id,
					grant_id: operation.grant_id,
					admission_id: operation.admission_id,
					executor: input
						.agent
						.clone()
						.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?,
					binding: description.semantic.clone(),
					retrieved_at: chrono::Utc::now(),
					query_truncated: query_truncated || transport_truncated,
					candidate_digest,
					sources: vec![],
					result: prepared.result,
					estimated_tokens: 0,
				};
				if description.semantic.native().is_some() {
					let overhead = serde_json::to_vec(&receipt)?.len() + 32;
					if overhead >= max_tokens {
						return Err(Error::RemoteSemantic(Failure::ContextBudget));
					}
					return Ok(Phase1::NativeContext {
						description: description.clone(),
						receipt,
						corpus,
						max_tokens,
						remaining: max_tokens - overhead,
						attempt: attempt.clone(),
					});
				}
				receipt.fit_budget(max_tokens)?;
				repository
					.journal()
					.save(outside, &attempt, &receipt, &corpus)
					.await?;
				return Ok(Phase1::Done(receipt));
			}
			prepared.check_points(repository.vector()).await?;
			let Binding::RequiredHome {
				embedding,
				execution_lineage,
				..
			} = &description.semantic
			else {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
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
			journal::dispatched(
				repository.journal(),
				outside,
				&attempt,
				&json!(reservations),
			)
			.await?;
			Ok(Phase1::Dispatch {
				description: description.clone(),
				task_id: description.task.id,
				thread_id: task.thread_id,
				task_revision: task.revision,
				corpus,
				spec,
				input,
				agent,
				prepared_digest: prepared.candidate_digest(),
				prepared_index_revision: prepared.index.revision,
				prepared_embedding: prepared.spec.embedding,
				candidate_digest,
				query_truncated,
				transport_truncated,
				max_tokens,
				attempt: attempt.clone(),
				admission,
			})
		}
		.await;
		match outcome {
			Ok(next) => Ok(next),
			Err(error) => {
				let reason =
					journal::failed(repository.journal(), outside, &attempt, failure(&error))
						.await?;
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
	let dispatch = match access.finish_phase(phase1).await? {
		Phase1::Done(receipt) => {
			let (access, _) = repository
				.description(outside, node, operation.grant_id)
				.await?;
			return access.finish(Ok(receipt)).await;
		}
		Phase1::NativeContext {
			description,
			mut receipt,
			corpus,
			max_tokens,
			remaining,
			attempt,
		} => {
			let memory = repository
				.native_context(
					outside,
					node,
					operation.grant_id,
					&description.semantic,
					&operation,
					attempt.cycle,
					remaining,
				)
				.await;
			let (access, _) = repository
				.description(outside, node, operation.grant_id)
				.await?;
			let result: Result<Receipt> = async {
				receipt.memory = memory?;
				receipt.fit_budget(max_tokens)?;
				repository
					.journal()
					.save(outside, &attempt, &receipt, &corpus)
					.await?;
				Ok(receipt)
			}
			.await;
			let result = match result {
				Ok(receipt) => Ok(receipt),
				Err(error) => {
					let reason =
						journal::failed(repository.journal(), outside, &attempt, failure(&error))
							.await?;
					Err(Error::RemoteSemantic(reason))
				}
			};
			let receipt = access.finish(result).await?;
			let (access, _) = repository
				.description(outside, node, operation.grant_id)
				.await?;
			return access.finish(Ok(receipt)).await;
		}
		Phase1::Dispatch {
			description,
			task_id,
			thread_id,
			task_revision,
			corpus,
			spec,
			input,
			agent,
			prepared_digest,
			prepared_index_revision,
			prepared_embedding,
			candidate_digest,
			query_truncated,
			transport_truncated,
			max_tokens,
			attempt,
			admission,
		} => (
			description,
			task_id,
			thread_id,
			task_revision,
			corpus,
			spec,
			input,
			agent,
			prepared_digest,
			prepared_index_revision,
			prepared_embedding,
			candidate_digest,
			query_truncated,
			transport_truncated,
			max_tokens,
			attempt,
			admission,
		),
	};
	let (
		description,
		task_id,
		thread_id,
		task_revision,
		corpus,
		spec,
		input,
		agent,
		prepared_digest,
		prepared_index_revision,
		prepared_embedding,
		candidate_digest,
		query_truncated,
		transport_truncated,
		max_tokens,
		attempt,
		admission,
	) = dispatch;
	// Phase 2: query embedding runs outside both database transactions (ADR 0234).
	let embedding = match repository
		.embedding(&description.source_tenant)
		.embed(
			outside,
			&spec.embedding,
			aidash_domain::semantic::EmbeddingInput::Text(&input.query),
		)
		.await
	{
		Ok(embedding) => embedding,
		Err(error) => {
			let reason =
				journal::failed(repository.journal(), outside, &attempt, failure(&error)).await?;
			return Err(Error::RemoteSemantic(reason));
		}
	};
	// A successful provider response is billable even if the grant was revoked
	// while the description lease was closed.
	if let Err(error) = dispatch::finish(
		repository.dispatch(),
		repository.settlement(),
		&admission,
		remote::Finalization::Settled {
			reported: embedding.tokens.and_then(|n| i64::try_from(n).ok()),
		},
	)
	.await
	{
		let reason =
			journal::failed(repository.journal(), outside, &attempt, failure(&error)).await?;
		return Err(Error::RemoteSemantic(reason));
	}
	// Phase 3: reopen a fresh scope to verify grant, admission, task and candidates.
	let (mut access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	enum Phase2 {
		Done(Receipt),
		NativeContext { receipt: Receipt, remaining: usize },
	}
	let result: Result<Phase2> = async {
		let bound = access
			.admission_binding(operation.grant_id)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		if bound.admission_id != operation.admission_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		access.disclosure_mode(operation.grant_id)?;
		if access.disclosure_task(task_id).await?.revision != task_revision {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		let current = access.prepare_search(thread_id, &input, &agent).await?;
		if current.candidate_digest() != prepared_digest
			|| current.index.revision != prepared_index_revision
			|| current.spec.embedding != prepared_embedding
		{
			return Err(Error::RemoteSemantic(Failure::Unavailable));
		}
		let result = access.finish_search(current, &embedding.vector).await?;
		let mut receipt = Receipt {
			memory: None,
			operation_id: operation.id,
			operation_digest: operation.digest()?,
			home_node: repository.home_address().to_owned(),
			tenant: description.source_tenant.clone(),
			thread_id,
			grant_id: operation.grant_id,
			admission_id: operation.admission_id,
			executor: input
				.agent
				.clone()
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?,
			binding: description.semantic.clone(),
			retrieved_at: chrono::Utc::now(),
			query_truncated: query_truncated || authorized.truncated,
			candidate_digest,
			sources: vec![],
			result,
			estimated_tokens: 0,
		};
		if description.semantic.native().is_some() {
			let overhead = serde_json::to_vec(&receipt)?.len() + 32;
			if overhead >= max_tokens {
				return Err(Error::RemoteSemantic(Failure::ContextBudget));
			}
			return Ok(Phase2::NativeContext {
				receipt,
				remaining: max_tokens - overhead,
			});
		}
		receipt.fit_budget(max_tokens)?;
		repository
			.journal()
			.save(outside, &attempt, &receipt, &corpus)
			.await?;
		Ok(Phase2::Done(receipt))
	}
	.await;
	let receipt = match result {
		Ok(Phase2::Done(receipt)) => access.finish(Ok(receipt)).await?,
		Ok(Phase2::NativeContext {
			mut receipt,
			remaining,
		}) => {
			access.finish_phase(Ok(())).await?;
			let memory = repository
				.native_context(
					outside,
					node,
					operation.grant_id,
					&description.semantic,
					&operation,
					attempt.cycle,
					remaining,
				)
				.await;
			let (access, _) = repository
				.description(outside, node, operation.grant_id)
				.await?;
			let settled = async {
				receipt.memory = memory?;
				receipt.fit_budget(max_tokens)?;
				repository
					.journal()
					.save(outside, &attempt, &receipt, &corpus)
					.await?;
				Ok(receipt)
			}
			.await;
			let settled = match settled {
				Ok(receipt) => Ok(receipt),
				Err(error) => {
					let reason =
						journal::failed(repository.journal(), outside, &attempt, failure(&error))
							.await?;
					Err(Error::RemoteSemantic(reason))
				}
			};
			access.finish(settled).await?
		}
		Err(error) => {
			let reason =
				journal::failed(repository.journal(), outside, &attempt, failure(&error)).await?;
			access.finish(Err(Error::RemoteSemantic(reason))).await?
		}
	};
	// Release pre-dispatch leases and reacquire after the response. A queued
	// revocation must be observed before source text leaves the Home node.
	let (access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	access.finish(Ok(receipt)).await
}

#[cfg(test)]
mod tests;
