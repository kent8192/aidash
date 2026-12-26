//! A Thread search the Home runs for a Run that a Remote Grant started (ADR 0139).
//!
//! The Run has no Run row, Working Area or Reference documents on the Home, so the query is
//! text only. The delegation chain must be allowed both to search and to have the results
//! disclosed, since the answer leaves the Home.
use crate::{Error, Result, store::Store};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) async fn thread_search(
	outside: &mut aidash_application::OutsideTx,
	saved: &crate::semantic::native_memory::SavedLease,
	store: &Store,
	thread: Uuid,
	input: &Value,
) -> Result<Value> {
	let (spec, enabled) = saved
		.scoped_boxed(outside, store, thread, move |lease, _| {
			Box::pin(async move {
				lease.durable();
				lease.lists();
				lease.thread(thread, "semantic.search").await?;
				lease.thread(thread, "semantic.disclose").await?;
				let index = crate::apps::knowledge::models::SemanticIndexe::locked_late(
					lease.tx(),
					thread,
					false,
				)
				.await?;
				let spec: Option<aidash_domain::semantic::indexing::IndexingSpec> = index
					.map(|index| serde_json::from_value(index.spec))
					.transpose()?;
				let limit = input["limit"].as_u64().map(|value| value as usize);
				let max_tokens = input["max_tokens"].as_u64().map(|value| value as usize);
				if limit.is_some_and(|value| value == 0 || value > 20)
					|| max_tokens.is_some_and(|value| value == 0 || value > 32768)
				{
					return Err(Error::Invalid("invalid semantic search limits".into()));
				}
				let enabled = spec.as_ref().is_some_and(|spec| spec.enabled);
				Ok((spec, enabled))
			})
		})
		.await?;
	let limit = input["limit"].as_u64().map(|value| value as usize);
	let max_tokens = input["max_tokens"].as_u64().map(|value| value as usize);
	let mut result = if enabled {
		let spec = spec
			.as_ref()
			.ok_or_else(|| Error::Internal("enabled memory has no index specification".into()))?;
		let search = crate::apps::knowledge::serializers::contracts::Search {
			query: input["query"].as_str().unwrap_or_default().to_owned(),

			attachment: None,
			agent: None,
			metadata: json!({}),
			limit: limit.map_or(spec.max_results.min(5), |value| value.min(spec.max_results)),
			max_tokens: max_tokens.map_or(spec.max_result_tokens, |value| {
				value.min(spec.max_result_tokens)
			}),
		};
		serde_json::to_value(
			crate::semantic::service::search_in(store, outside, saved, thread, search, None, None)
				.await?,
		)?
	} else {
		let mut result = json!({"thread_id":thread, "matches":[], "estimated_tokens":0,
			"truncated":false, "thread":{"status":"unavailable", "cause":if spec.is_some() {"disabled"} else {"missing"}}});
		result["estimated_tokens"] =
			json!(aidash_domain::context::estimated_tokens(&result.to_string()) + 16);
		result
	};
	aidash_domain::unconfirmed::for_tool(&mut result);
	Ok(result)
}
