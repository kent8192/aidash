//! Deterministic Tool Batch planning. A batch is the longest contiguous run of
//! calls, in the model's order, whose providers declare Concurrency safety and
//! derive non-conflicting Resource Claims with bounded output.
use super::TOOL_EVENT_RESERVE;
use crate::ports::execution::Tools;
use aidash_domain::{
	context::{self, Context, ContextEvent},
	provider::ToolCall,
	tool::concurrency::{ConcurrentCall, OutputKind, RESULT_ENVELOPE_BYTES, batchable},
};
use serde_json::json;
use std::collections::BTreeSet;

/// The request budget a batch's worst-case results must fit, as in result fitting.
#[derive(Clone, Copy)]
pub struct BatchBudget {
	pub request_tokens: usize,
	pub request_window: usize,
}

/// Exclusive end of the Tool Batch that starts at `cursor`. A batch shorter
/// than two calls is not a batch: its first call takes the sequential path.
/// `exposed` is the Exposure set of the request that produced `calls` under
/// `deferred@1`; a call outside it ends the batch, so the sequential path
/// records its Exposure denial.
pub fn plan_tool_batch(
	context: &Context,
	calls: &[ToolCall],
	cursor: usize,
	tools: &Tools,
	exposed: Option<&BTreeSet<String>>,
	ceiling: usize,
	budget: BatchBudget,
) -> usize {
	let mut admitted: Vec<ConcurrentCall> = Vec::new();
	let mut batch_kind = None;
	let mut probe = context.clone();
	let mut tokens = budget.request_tokens;
	for (index, call) in calls.iter().enumerate().skip(cursor) {
		if admitted.len() >= ceiling {
			break;
		}
		if exposed.is_some_and(|exposed| !exposed.contains(&call.name)) {
			break;
		}
		// A call whose arguments did not parse runs alone, so it is rejected
		// before any tool sees the marker object.
		if call.unparsed_arguments().is_some() {
			break;
		}
		let Some(tool) = tools.get(&call.name) else {
			break;
		};
		// Finish reads and commit their provenance before any edit can publish.
		let behavior = tool.contract().behavior;
		if !batchable(&behavior) || batch_kind.is_some_and(|kind| kind != behavior.concurrency) {
			break;
		}
		batch_kind = Some(behavior.concurrency);
		let Some(concurrent) = tool.concurrent_call(&call.arguments) else {
			break;
		};
		if admitted.iter().any(|held| held.conflicts(&concurrent)) {
			break;
		}
		// Measure the bounded result in the request estimator. Free text reserves
		// the worst encoding, every byte a control character escaped at each
		// level. A structured result's bound is already the encoded page (a
		// search page is JSON). Reserve up to two provider bytes per JSON
		// byte for quotes and backslashes when the page enters a string.
		let bytes = concurrent
			.output_bytes
			.saturating_add(RESULT_ENVELOPE_BYTES);
		let filler = match concurrent.output {
			OutputKind::Json => "a".repeat(bytes.saturating_mul(2)),
			OutputKind::Text => "\u{1}".repeat(bytes),
		};
		let event = ContextEvent::tool(call.clone(), json!({"bound": filler}));
		let growth = context::tool_event_growth(&probe, &event);
		let remaining = calls.len() - (index + 1);
		let maximum = budget
			.request_window
			.saturating_sub(remaining.saturating_mul(TOOL_EVENT_RESERVE));
		if tokens.saturating_add(growth) > maximum {
			break;
		}
		tokens = tokens.saturating_add(growth);
		probe.push(event);
		admitted.push(concurrent);
	}
	if admitted.len() < 2 {
		cursor
	} else {
		cursor + admitted.len()
	}
}

#[cfg(test)]
mod tests;
