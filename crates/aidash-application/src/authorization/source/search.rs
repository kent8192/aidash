//! Home retrieval retains dispatch fences, current source leases and post-result revocation checks.
use crate::{
	Error, OutsideTx, Result,
	generation::dispatch,
	ports::authorization::source::search::{SemanticSearchRepository, SemanticSearchScope},
	semantic::{
		remote_journal as journal,
		retrieval::{PreparedSearch, query_points},
	},
};
use aidash_domain::{
	ForbiddenReason, Task,
	context::source::QueryMaterial,
	federation::execution::Description,
	generation::{dispatch::Input, remote},
	registry::{AgentConfig, rules::digest},
	semantic::{
		EmbeddingInput, Failure,
		indexing::{IndexingSpec, content_digest},
		remote::{
			Binding, MAX_QUERY_BYTES, Operation, Receipt, bounded_query,
			journal::{Attempt, Claim},
		},
		results::SearchResult,
		retrieval::Search,
	},
};
use serde_json::json;
use uuid::Uuid;

pub fn failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		Error::ForbiddenBecause(_) | Error::Unauthorized => Failure::Authority,
		Error::Invalid(_)
		| Error::NotFound(_)
		| Error::Domain(aidash_domain::Error::Invalid(_)) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}
/// What the first Read phase authorized and read. Nothing here is a lease:
/// later phases read the authority and the candidates again.
struct Reading {
	description: Description,
	task: Task,
	corpus: String,
	spec: IndexingSpec,
	input: Search,
	agent: AgentConfig,
	search: PreparedSearch,
	candidate_digest: String,
	query_truncated: bool,
	max_tokens: usize,
}

pub async fn search<R: SemanticSearchRepository + ?Sized>(
	outside: &mut OutsideTx,
	repository: &R,
	node: &str,
	operation: Operation,
) -> Result<Receipt> {
	operation.validate()?;
	if operation.home_node != repository.home_address() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	// Read: every authority and input check precedes the journal, and the lease
	// is committed before it. The journal, the provider and native memory each
	// need the token this lease holds (ADR 0234).
	let (mut access, description) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let admitted = admitted_query(&mut access, &operation, &description)
		.await
		.map(drop);
	access.finish_phase(admitted).await?;
	// The Receiver answers over the network, so no lease is held meanwhile. The
	// next one checks the authority and the inputs again.
	if !repository
		.verify_operation(outside, node, &operation)
		.await?
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let (mut access, description) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let reading = Box::pin(read(&mut access, node, &operation, description)).await;
	let reading = access.finish_phase(reading).await?;
	journal::prepare(
		repository.journal(),
		outside,
		&operation,
		&reading.description.semantic,
	)
	.await?;
	let receipt = match Box::pin(claim(repository, outside, node, &operation, &reading)).await? {
		Claim::Ready { receipt, .. } => *receipt,
		Claim::Attempt(attempt) => {
			let mut preparing = None;
			let answered = Box::pin(answer(
				repository,
				outside,
				node,
				&operation,
				reading,
				&attempt,
				&mut preparing,
			))
			.await;
			match answered {
				Ok(receipt) => receipt,
				Err(error) => {
					let reason =
						journal::failed(repository.journal(), outside, &attempt, failure(&error))
							.await?;
					if let Some(input) = preparing {
						let _ = dispatch::finish(
							outside,
							repository.dispatch(),
							repository.settlement(),
							&input,
							remote::Finalization::Aborted {},
						)
						.await;
					}
					return Err(Error::RemoteSemantic(reason));
				}
			}
		}
	};
	// Reacquire after the response. A queued revocation must be observed before
	// source text leaves the Home node.
	let (access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	access.finish(Ok(receipt)).await
}

/// The Task and the query that the caller's authority and inputs admit now.
async fn admitted_query<S: SemanticSearchScope>(
	access: &mut S,
	operation: &Operation,
	description: &Description,
) -> Result<(Task, QueryMaterial)> {
	if description.semantic.disabled() {
		return Err(Error::RemoteSemantic(Failure::Configuration));
	}
	let task = admitted_task(access, operation, description.task.id).await?;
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
	Ok((task, authorized))
}

/// Check the caller's authority and inputs, then read what the search may use.
async fn read<S: SemanticSearchScope>(
	access: &mut S,
	node: &str,
	operation: &Operation,
	description: Description,
) -> Result<Reading> {
	let (task, authorized) = admitted_query(access, operation, &description).await?;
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
	let search = access
		.prepare_search(task.thread_id, &input, &agent)
		.await?;
	let candidate_digest = candidate_digest(access, &search, &description.semantic).await?;
	Ok(Reading {
		description,
		task,
		corpus,
		spec,
		input,
		agent,
		search,
		candidate_digest,
		query_truncated: query_truncated || authorized.truncated,
		max_tokens,
	})
}

/// The identity of everything a receipt answers from, native memory included.
async fn candidate_digest<S: SemanticSearchScope>(
	access: &mut S,
	search: &PreparedSearch,
	semantic: &Binding,
) -> Result<String> {
	let ordinary = search.candidate_digest();
	Ok(match access.native_stamp(semantic).await? {
		Some(native) => digest(&json!({"thread":ordinary,"memory":native})),
		None => ordinary,
	})
}

/// The grant's admission and Task as they are now. Every lease that reads
/// sources or spends allowance starts here.
async fn admitted_task<S: SemanticSearchScope>(
	access: &mut S,
	operation: &Operation,
	task: Uuid,
) -> Result<Task> {
	let bound = access
		.admission_binding(operation.grant_id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if bound.admission_id != operation.admission_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	access.disclosure_mode(operation.grant_id)?;
	access.disclosure_task(task).await
}

/// Read the authority and the candidates again after a gap without a lease. If
/// they changed, the search is retried rather than answered from a candidate
/// set it no longer holds.
async fn recheck<S: SemanticSearchScope>(
	access: &mut S,
	operation: &Operation,
	reading: &Reading,
) -> Result<PreparedSearch> {
	let task = admitted_task(access, operation, reading.task.id).await?;
	if task.revision != reading.task.revision {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed));
	}
	let current = access
		.prepare_search(task.thread_id, &reading.input, &reading.agent)
		.await?;
	if current.candidate_digest() != reading.search.candidate_digest()
		|| current.index.revision != reading.search.index.revision
		|| current.spec.embedding != reading.search.spec.embedding
	{
		return Err(Error::RemoteSemantic(Failure::Unavailable));
	}
	Ok(current)
}

/// Check in a lease of its own that `reading` still names the current candidates.
/// Only then may it replace a receipt, or be saved as an empty answer.
async fn confirm<R: SemanticSearchRepository + ?Sized>(
	repository: &R,
	outside: &mut OutsideTx,
	node: &str,
	operation: &Operation,
	reading: &Reading,
) -> Result<()> {
	let (mut access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let confirmed = async {
		let current = recheck(&mut access, operation, reading).await?;
		let semantic = &reading.description.semantic;
		if candidate_digest(&mut access, &current, semantic).await? != reading.candidate_digest {
			return Err(Error::RemoteSemantic(Failure::Unavailable));
		}
		Ok(())
	}
	.await;
	access.finish_phase(confirmed).await
}

/// A cached receipt is `Ready` only while it names the current candidates. An
/// older reading never expires a receipt that a newer one stored.
async fn claim<R: SemanticSearchRepository + ?Sized>(
	repository: &R,
	outside: &mut OutsideTx,
	node: &str,
	operation: &Operation,
	reading: &Reading,
) -> Result<Claim> {
	let mut expired = false;
	loop {
		match journal::claim(repository.journal(), outside, operation.id).await? {
			Claim::Ready { receipt, fence }
				if receipt.candidate_digest != reading.candidate_digest =>
			{
				if expired {
					return Err(Error::RemoteSemantic(Failure::Pending));
				}
				confirm(repository, outside, node, operation, reading).await?;
				repository
					.journal()
					.expire_cached(outside, operation.id, fence)
					.await?;
				expired = true;
			}
			claim => return Ok(claim),
		}
	}
}

/// Answer one claimed attempt. The caller records every error on the attempt
/// and aborts the provider admission left in `preparing`.
async fn answer<R: SemanticSearchRepository + ?Sized>(
	repository: &R,
	outside: &mut OutsideTx,
	node: &str,
	operation: &Operation,
	reading: Reading,
	attempt: &Attempt,
	preparing: &mut Option<Input>,
) -> Result<Receipt> {
	let result = if reading.search.allowed.is_empty() {
		confirm(repository, outside, node, operation, &reading).await?;
		reading.search.result
	} else {
		retrieve(
			repository, outside, node, operation, &reading, attempt, preparing,
		)
		.await?
	};
	let mut receipt = Receipt {
		operation_id: operation.id,
		operation_digest: operation.digest()?,
		home_node: repository.home_address().to_owned(),
		tenant: reading.description.source_tenant,
		thread_id: reading.task.thread_id,
		grant_id: operation.grant_id,
		admission_id: operation.admission_id,
		executor: reading
			.input
			.agent
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?,
		binding: reading.description.semantic,
		retrieved_at: chrono::Utc::now(),
		query_truncated: reading.query_truncated,
		candidate_digest: reading.candidate_digest,
		sources: vec![],
		result,
		estimated_tokens: 0,
	};
	receipt.fit_budget(reading.max_tokens)?;
	repository
		.journal()
		.save(outside, attempt, &receipt, &reading.corpus)
		.await?;
	Ok(receipt)
}

/// Embed the query between two leases: one spends the Home's allowance, the
/// other scores the candidates it still holds.
async fn retrieve<R: SemanticSearchRepository + ?Sized>(
	repository: &R,
	outside: &mut OutsideTx,
	node: &str,
	operation: &Operation,
	reading: &Reading,
	attempt: &Attempt,
	preparing: &mut Option<Input>,
) -> Result<SearchResult> {
	reading
		.search
		.check_points(outside, repository.vector())
		.await?;
	let Binding::RequiredHome {
		embedding,
		execution_lineage,
		..
	} = &reading.description.semantic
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
	*preparing = Some(admission.clone());
	let mut reservations = repository
		.receiver_reservations(outside, node, &admission)
		.await?;
	remote::verify_receipts(execution_lineage, &reservations, &admission.usage)?;
	let (mut access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let reserved = async {
		recheck(&mut access, operation, reading).await?;
		access.reserve_home(&admission.usage).await
	}
	.await;
	// Commit the Home's reservation before the admission names it. Until
	// `admitted`, aborting the attempt refunds both owners.
	reservations.extend(access.finish_phase(reserved).await?);
	dispatch::admitted(outside, repository.dispatch(), &admission, &reservations).await?;
	// Only a PREPARING attempt can be aborted.
	*preparing = None;
	journal::dispatched(repository.journal(), outside, attempt, &json!(reservations)).await?;
	let embedding = repository
		.embedding(&reading.description.source_tenant)
		.embed(
			outside,
			&reading.spec.embedding,
			EmbeddingInput::Text(&reading.input.query),
		)
		.await?;
	// A successful provider response is billable even if the grant was revoked
	// while no lease was held.
	dispatch::finish(
		outside,
		repository.dispatch(),
		repository.settlement(),
		&admission,
		remote::Finalization::Settled {
			reported: embedding.tokens.and_then(|n| i64::try_from(n).ok()),
		},
	)
	.await?;
	// The candidates were read under the grant. The lease below refuses the
	// points if any candidate has changed since.
	let points = query_points(
		outside,
		repository.vector(),
		&reading.search,
		&embedding.vector,
		true,
	)
	.await?;
	let (mut access, _) = repository
		.description(outside, node, operation.grant_id)
		.await?;
	let result = async {
		let current = recheck(&mut access, operation, reading).await?;
		access.finish_search(current, points).await
	}
	.await;
	access.finish_phase(result).await
}

#[cfg(test)]
mod tests;
