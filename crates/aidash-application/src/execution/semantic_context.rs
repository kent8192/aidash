//! Agent context retains input order, remote boundary refresh and durable local dependencies.
use crate::{
	Result, ports::semantic::run_context::RunSemanticRepository, semantic::retrieval::ThreadContext,
};
use aidash_domain::{
	Task,
	context::source::{MAX_SOURCE_BYTES, QueryMaterial},
	semantic::{
		InputRead,
		degraded::{marker, partial},
		remote::MAX_QUERY_BYTES,
	},
};
use serde_json::Value;
use uuid::Uuid;
/// `degrade`: a local thread outage yields the Degraded context marker
/// instead of an error (ADR 0059). A remote Run never degrades.
pub async fn retrieve(
	outside: &mut crate::OutsideTx,
	repository: &dyn RunSemanticRepository,
	task: &Task,
	inputs: &[(InputRead, String)],
	budget: usize,
	degrade: bool,
) -> Result<Option<Value>> {
	if repository.remote() {
		let query = QueryMaterial::for_task(task, inputs, MAX_QUERY_BYTES);
		let result = repository
			.remote_context(outside, task, inputs, &query.text, budget)
			.await?;
		repository.refresh_remote(outside).await?;
		// The receipt keeps its field; the model sees it only when something was
		// left out, with its note (#770).
		return Ok(result.map(|mut receipt| {
			if let Some(found) = receipt.get_mut("result") {
				aidash_domain::unconfirmed::for_tool(found);
			}
			receipt
		}));
	}
	let query = QueryMaterial::for_task(task, inputs, MAX_SOURCE_BYTES);
	let mut scope = repository.local_scope().await?;
	let (result, incomplete) = match scope
		.retrieve(outside, &query.text, budget, degrade)
		.await?
	{
		// A degraded slot read no entry, so it begins no dependency journal.
		ThreadContext::Unavailable(cause) if degrade => return Ok(Some(marker(cause))),
		// The READY part of an incomplete index still depends on what it read.
		ThreadContext::Partial(result) if degrade => (Some(result), true),
		thread => (thread.required()?, false),
	};
	if let Some(result) = &result {
		let entries: Vec<(Uuid, i64)> = result
			.matches
			.iter()
			.map(|matched| (matched.entry_id, matched.revision))
			.collect();
		scope.record_dependencies(outside, &entries).await?;
	}
	let value = result
		.map(|result| -> serde_json::Result<Value> {
			let mut value = serde_json::to_value(result)?;
			aidash_domain::unconfirmed::for_tool(&mut value);
			Ok(value)
		})
		.transpose()?;
	Ok(if incomplete {
		value.map(partial)
	} else {
		value
	})
}
#[cfg(test)]
mod tests;

/// The native combined provider's reusable read key. The Harness delegates
/// this material to the environment so other providers can use their own keys.
pub fn retrieval_key(
	run: &aidash_domain::Run,
	bindings: &str,
	frame: crate::ports::context_source::ContextSourceFrame<'_>,
	scope: aidash_domain::context::sources::RetrievalScope,
) -> Result<aidash_domain::context::sources::RetrievalKey> {
	Ok(aidash_domain::context::sources::RetrievalKey::new(
		run.id,
		&QueryMaterial::for_task(frame.task, frame.inputs, MAX_SOURCE_BYTES),
		frame.inputs.iter().map(|(read, _)| read.clone()).collect(),
		frame.budget,
		bindings.into(),
		scope,
	))
}
