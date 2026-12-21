//! Execution planning shared by HTTP-started and background-worker runs.
use crate::{Error, Result};
use aidash_domain::{
	context::{self, Context, ContextEvent},
	entities::*,
	model::ModelConfig,
	tool::{Continuation, ResultFitting, ToolContract, ToolUseMode, builtin_contract},
	wait::{BoundedWaitSeconds, ToolContinuation, WaitReceipt},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;
pub const POST_TOOL_CONTEXT_RESERVE: usize = 4096;

pub const TOOL_EVENT_RESERVE: usize = 512;

#[derive(Clone, Copy)]
pub struct ThreadReadFitBudget {
	pub requested: usize,
	pub offset: usize,
	pub request_tokens: usize,
	pub request_window: usize,
	pub remaining_calls: usize,
}

#[derive(Clone, Copy)]
pub struct ThreadReadRange {
	pub offset: usize,
	pub requested: usize,
}

pub struct RunMessagePage {
	pub entries: Vec<(usize, bool)>,
	pub has_more: bool,
}

/// Render the input as it appears in context, including existing Thread
/// records that the model may read for attachments and other details.
pub fn run_message_value(input: &aidash_domain::run_input::RunInput, mut value: Value) -> Value {
	if input.is_thread_record()
		&& let Some(id) = input.message_id
	{
		value["record"] = json!({"kind":"message","id":id});
	}
	if input.is_data {
		serde_json::to_value(aidash_domain::projection::native::Envelope::subnode_result(
			&input.sender,
			input.seq,
			value,
		))
		.expect("serializable message envelope")
	} else {
		value
	}
}

pub fn run_message_page(
	inputs: &[aidash_domain::run_input::RunInput],
	after_seq: i64,
	limit: usize,
	references_only: bool,
) -> Result<RunMessagePage> {
	let mut entries = Vec::new();
	let mut encoded_size = 2_usize; // JSON array brackets.
	let mut content_size = 0_usize;
	let mut has_more = false;
	for (index, input) in inputs
		.iter()
		.enumerate()
		.filter(|(_, input)| input.seq > after_seq)
	{
		let id = input
			.message_id
			.ok_or_else(|| Error::Unavailable("run message home delivery is pending".into()))?;
		let full = run_message_value(
			input,
			json!({"seq":input.seq,"sender":input.sender,"content":input.content}),
		);
		let full_size = full.to_string().len();
		let reference = run_message_value(
			input,
			json!({"seq":input.seq,"sender":input.sender,"record":{"kind":"message","id":id},"requires_thread_read":true}),
		);
		let mut reference_only = references_only || input.reference_only;
		let mut entry = if reference_only {
			reference.clone()
		} else {
			full
		};
		let comma_size = usize::from(!entries.is_empty());
		let mut next_size = encoded_size
			.saturating_add(comma_size)
			.saturating_add(entry.to_string().len());
		let next_content_size = content_size.saturating_add(full_size);
		if next_size > limit && !reference_only {
			reference_only = true;
			entry = reference;
			next_size = encoded_size
				.saturating_add(comma_size)
				.saturating_add(entry.to_string().len());
		}
		if next_size > limit || (!entries.is_empty() && next_content_size > limit) {
			if entries.is_empty() {
				if next_size > limit {
					return Err(Error::Invalid(
						"run message reference exceeds the model context limit".into(),
					));
				}
			} else {
				has_more = true;
				break;
			}
		}
		encoded_size = next_size;
		content_size = next_content_size;
		entries.push((index, reference_only));
	}
	Ok(RunMessagePage { entries, has_more })
}

pub fn message_read_range(event: &ContextEvent) -> Option<(Uuid, usize, usize, usize)> {
	let ContextEvent::Tool { call, .. } = event else {
		return None;
	};
	let contract = builtin_contract(&call.name)?;
	message_read_range_for(&contract, event)
}

/// Message a thread-record read targets. Summary dependencies key on the
/// call because Jev truncation may replace the structured result with its
/// leading text, which still carries message content.
pub fn message_read_target(
	contract: &ToolContract,
	call: &aidash_domain::provider::ToolCall,
) -> Option<Uuid> {
	if contract.behavior.fitting != Some(ResultFitting::ThreadRecord)
		|| call.arguments["kind"] != "message"
	{
		return None;
	}
	call.arguments["id"].as_str()?.parse().ok()
}

pub fn message_read_range_for(
	contract: &ToolContract,
	event: &ContextEvent,
) -> Option<(Uuid, usize, usize, usize)> {
	let ContextEvent::Tool {
		call,
		result: output,
		..
	} = event
	else {
		return None;
	};
	if contract.behavior.fitting != Some(ResultFitting::ThreadRecord)
		|| call.arguments["kind"] != "message"
		|| output["kind"] != "message"
		|| output["encoding"] != "json"
		|| call.arguments["id"] != output["id"]
	{
		return None;
	}
	let id = output["id"].as_str()?.parse().ok()?;
	let start = output["offset"].as_u64()? as usize;
	let total = output["total_chars"].as_u64()? as usize;
	let content = output["content"].as_str()?;
	let end = start.checked_add(content.chars().count())?;
	let next = output["next_offset"].as_u64().map(|value| value as usize);
	(end <= total && end > start && next.unwrap_or(total) == end).then_some((id, start, end, total))
}

pub fn record_message_read_in(
	coverage_by_id: &mut BTreeMap<Uuid, context::MessageReadCoverage>,
	event: &ContextEvent,
) {
	let Some((id, start, end, total)) = message_read_range(event) else {
		return;
	};
	merge_message_read(coverage_by_id, id, start, end, total);
}

pub fn record_message_read_for(
	coverage: &mut BTreeMap<Uuid, context::MessageReadCoverage>,
	contract: &ToolContract,
	event: &ContextEvent,
) {
	if let Some((id, start, end, total)) = message_read_range_for(contract, event) {
		merge_message_read(coverage, id, start, end, total);
	}
}

fn merge_message_read(
	coverage_by_id: &mut BTreeMap<Uuid, context::MessageReadCoverage>,
	id: Uuid,
	start: usize,
	end: usize,
	total: usize,
) {
	let coverage = coverage_by_id.entry(id).or_default();
	if coverage.total_chars != total {
		coverage.total_chars = total;
		coverage.ranges.clear();
	}
	coverage.ranges.push([start, end]);
	coverage.ranges.sort_unstable_by_key(|range| range[0]);
	let mut merged: Vec<[usize; 2]> = Vec::with_capacity(coverage.ranges.len());
	for range in coverage.ranges.drain(..) {
		if let Some(last) = merged.last_mut()
			&& range[0] <= last[1]
		{
			last[1] = last[1].max(range[1]);
		} else {
			merged.push(range);
		}
	}
	coverage.ranges = merged;
}

pub fn record_message_read(context: &mut Context, event: &ContextEvent) {
	record_message_read_in(&mut context.message_read_coverage, event);
}

pub fn capture_message_read_coverage(context: &mut Context) {
	for entry in &context.history {
		record_message_read_in(&mut context.message_read_coverage, &entry.event);
	}
}

pub fn capture_message_inference_coverage(context: &mut Context) {
	for entry in &context.history {
		record_message_read_in(&mut context.message_inference_coverage, &entry.event);
	}
}

pub fn coverage_complete(
	coverage_by_id: &BTreeMap<Uuid, context::MessageReadCoverage>,
	id: Uuid,
) -> bool {
	coverage_by_id.get(&id).is_some_and(|coverage| {
		coverage.total_chars > 0
			&& coverage.ranges.len() == 1
			&& coverage.ranges[0] == [0, coverage.total_chars]
	})
}

pub fn referenced_message_read(context: &Context, id: Uuid) -> bool {
	coverage_complete(&context.message_read_coverage, id)
}

pub fn referenced_message_inferred(context: &Context, id: Uuid) -> bool {
	coverage_complete(&context.message_inference_coverage, id)
}

pub fn is_required_message_read(
	call: &aidash_domain::provider::ToolCall,
	required_reads: &[Uuid],
	context: &Context,
) -> bool {
	let Some(contract) = builtin_contract(&call.name) else {
		return false;
	};
	is_required_message_read_for(&contract, call, required_reads, context)
}
pub fn is_required_message_read_for(
	contract: &ToolContract,
	call: &aidash_domain::provider::ToolCall,
	required_reads: &[Uuid],
	context: &Context,
) -> bool {
	if contract.behavior.fitting != Some(ResultFitting::ThreadRecord)
		|| call.arguments["kind"] != "message"
	{
		return false;
	}
	let Some(id) = call.arguments["id"]
		.as_str()
		.and_then(|id| id.parse::<Uuid>().ok())
	else {
		return false;
	};
	if !required_reads.contains(&id) || referenced_message_read(context, id) {
		return false;
	}
	let next_offset = context
		.message_read_coverage
		.get(&id)
		.and_then(|coverage| {
			coverage
				.ranges
				.iter()
				.find(|range| range[0] == 0)
				.map(|range| range[1])
		})
		.unwrap_or(0);
	call.arguments["offset"].as_u64().unwrap_or(0) as usize == next_offset
}

pub fn thread_read_range(call: &aidash_domain::provider::ToolCall) -> Result<ThreadReadRange> {
	let offset = match call.arguments.get("offset") {
		None => 0,
		Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
			Error::Invalid("thread read offset must be a nonnegative integer".into())
		})?)
		.map_err(|_| Error::Invalid("thread read offset is too large".into()))?,
	};
	let requested = match call.arguments.get("max_chars") {
		None => 8000,
		Some(value) => {
			let requested = usize::try_from(value.as_u64().ok_or_else(|| {
				Error::Invalid("thread read max_chars must be a nonnegative integer".into())
			})?)
			.map_err(|_| Error::Invalid("thread read max_chars is too large".into()))?;
			if requested > 16_000 {
				return Err(Error::Invalid(
					"thread read max_chars must not exceed 16000".into(),
				));
			}
			requested
		}
	};
	Ok(ThreadReadRange { offset, requested })
}

pub fn thread_read_plan_result(
	call: &aidash_domain::provider::ToolCall,
	step: i32,
	cursor: usize,
	pending: &ToolCallState,
) -> Result<(ThreadReadRange, Option<Value>)> {
	tool_result_plan(pending, ResultFitting::ThreadRecord, call, step, cursor)
}

pub fn fit_thread_read_chars(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	output: &Value,
	budget: ThreadReadFitBudget,
) -> Result<Option<usize>> {
	Ok(fit_tool_result(
		context,
		call,
		"max_chars",
		budget,
		0,
		|chars| thread_read_result(output, budget.requested, budget.offset, chars),
	))
}

/// Measure the complete call/result envelope, reserving space for remaining calls.
pub fn tool_result_fits(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	parameter: &str,
	size: usize,
	output: Value,
	budget: ThreadReadFitBudget,
) -> bool {
	let mut bounded = call.clone();
	bounded.arguments[parameter] = json!(size);
	tool_event_fits(context, &ContextEvent::tool(bounded, output), budget)
}

/// Whether one recorded tool event fits the request, reserving space for the
/// remaining calls of the response.
pub fn tool_event_fits(
	context: &Context,
	event: &ContextEvent,
	budget: ThreadReadFitBudget,
) -> bool {
	let maximum = budget
		.request_window
		.saturating_sub(budget.remaining_calls.saturating_mul(TOOL_EVENT_RESERVE));
	budget
		.request_tokens
		.saturating_add(context::tool_event_growth(context, event))
		<= maximum
}

/// Shared quota search preserves each adapter's minimum viable result size.
pub fn fit_tool_result(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	parameter: &str,
	budget: ThreadReadFitBudget,
	minimum: usize,
	result: impl Fn(usize) -> Value,
) -> Option<usize> {
	let fits = |size| tool_result_fits(context, call, parameter, size, result(size), budget);
	largest_fit(minimum.min(budget.requested), budget.requested, fits)
}

/// The largest size in `minimum..=requested` that fits, assuming smaller sizes
/// never grow the result. Below a viable `minimum`, only an empty result is tried.
fn largest_fit(minimum: usize, requested: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
	if !fits(minimum) {
		return (minimum > 0 && fits(0)).then_some(0);
	}
	let mut low = minimum;
	let mut high = requested;
	while low < high {
		let middle = low + (high - low).div_ceil(2);
		if fits(middle) {
			low = middle;
		} else {
			high = middle - 1;
		}
	}
	Some(low)
}

/// The first page offset of a `capability_search` call. An invalid cursor is
/// left to the tool, which reports it as a recoverable error.
pub fn capability_search_offset(call: &aidash_domain::provider::ToolCall) -> usize {
	call.arguments["cursor"]
		.as_str()
		.and_then(|cursor| cursor.parse().ok())
		.unwrap_or(0)
}

/// A `capability_search` page that starts at `offset`, cut to its first `kept`
/// results. A cut page continues from the first dropped result.
pub fn capability_search_result(output: &Value, offset: usize, kept: usize) -> Value {
	let mut result = output.clone();
	let Some(results) = output["results"].as_array() else {
		return result;
	};
	if kept >= results.len() {
		return result;
	}
	result["results"] = json!(results[..kept]);
	result["next_cursor"] = json!(offset.saturating_add(kept).to_string());
	result["truncated"] = json!(true);
	result["budget_limited"] = json!(true);
	if kept == 0 {
		result["deferred"] = json!(true);
		result["message"] = json!(
			"No request budget remains for search results. Continue from next_cursor on a later turn; do not repeat this search now."
		);
	}
	result
}

/// The most leading results of a `capability_search` page the request carries,
/// with the recorded call unchanged; `None` when not even an empty page fits.
pub fn fit_capability_search(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	output: &Value,
	budget: ThreadReadFitBudget,
) -> Option<Value> {
	fit_capability_search_page(output, budget.offset, |page| {
		tool_event_fits(
			context,
			&ContextEvent::tool(call.clone(), page.clone()),
			budget,
		)
	})
}

/// The page with the most leading results that `fits` accepts; `None` when not
/// even the empty page does.
pub fn fit_capability_search_page(
	output: &Value,
	offset: usize,
	fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
	let returned = output["results"].as_array().map_or(0, Vec::len);
	let page = |kept| capability_search_result(output, offset, kept);
	largest_fit(returned.min(1), returned, |kept| fits(&page(kept))).map(page)
}

pub fn thread_read_result(output: &Value, requested: usize, offset: usize, chars: usize) -> Value {
	let mut result = output.clone();
	let content: String = output["content"]
		.as_str()
		.unwrap_or_default()
		.chars()
		.take(chars)
		.collect();
	let end = offset.saturating_add(content.chars().count());
	let total = output["total_chars"].as_u64().unwrap_or(0) as usize;
	let limited = chars < requested;
	result["content"] = json!(content);
	result["next_offset"] = (end < total).then_some(json!(end)).unwrap_or(Value::Null);
	result["budget_limited"] = json!(chars == 0 || limited);
	if chars == 0 && limited && offset < total {
		result["deferred"] = json!(true);
		result["message"] = json!(
			"No request budget remains for content. Continue on a later turn; do not repeat this read now."
		);
	} else {
		if let Some(object) = result.as_object_mut() {
			object.remove("deferred");
			object.remove("message");
		}
	}
	result
}

fn read_argument(
	call: &aidash_domain::provider::ToolCall,
	label: &str,
	name: &str,
) -> Result<Option<usize>> {
	call.arguments
		.get(name)
		.map(|value| {
			usize::try_from(value.as_u64().ok_or_else(|| {
				Error::Invalid(format!("{label} {name} must be a nonnegative integer"))
			})?)
			.map_err(|_| Error::Invalid(format!("{label} {name} is too large")))
		})
		.transpose()
}

pub fn skill_read_range(call: &aidash_domain::provider::ToolCall) -> Result<ThreadReadRange> {
	let offset = read_argument(call, "Skill read", "offset")?.unwrap_or(0);
	let requested = read_argument(call, "Skill read", "max_chars")?.unwrap_or(8000);
	if requested > 16_000 {
		return Err(Error::Invalid(
			"Skill read max_chars must not exceed 16000".into(),
		));
	}
	Ok(ThreadReadRange { offset, requested })
}

pub fn journal_read_range(call: &aidash_domain::provider::ToolCall) -> Result<ThreadReadRange> {
	let offset = read_argument(call, "Journal read", "offset")?.unwrap_or(0);
	let requested = read_argument(call, "Journal read", "max_chars")?.unwrap_or(4000);
	if requested > 4000 {
		return Err(Error::Invalid(
			"Journal read max_chars must not exceed 4000".into(),
		));
	}
	Ok(ThreadReadRange { offset, requested })
}

/// Without `max_chars` the configured read limit bounds the page, so the fitted
/// size is clamped to the returned content instead.
pub fn skill_asset_range(call: &aidash_domain::provider::ToolCall) -> Result<ThreadReadRange> {
	Ok(ThreadReadRange {
		offset: read_argument(call, "Skill asset read", "offset")?.unwrap_or(0),
		requested: read_argument(call, "Skill asset read", "max_chars")?.unwrap_or(usize::MAX),
	})
}

/// A `skill_asset_read` page cut to `chars` scalar values; binary metadata and
/// pages that already fit are unchanged.
pub fn skill_asset_result(output: &Value, chars: usize) -> Value {
	let mut result = output.clone();
	let Some(original) = output["content"].as_str() else {
		return result;
	};
	let content: String = original.chars().take(chars).collect();
	let taken = content.chars().count();
	if taken == original.chars().count() {
		return result;
	}
	let offset = output["offset"].as_u64().unwrap_or(0) as usize;
	result["content"] = json!(content);
	result["next_offset"] = json!(offset.saturating_add(taken));
	result["truncated"] = json!(true);
	result["budget_limited"] = json!(true);
	if taken == 0 {
		result["deferred"] = json!(true);
		result["message"] = json!(
			"No request budget remains for this Skill asset. Continue on a later turn; do not repeat this read now."
		);
	}
	result
}

pub fn skill_read_result(output: &Value, chars: usize) -> Value {
	let mut result = output.clone();
	let original = output["text"].as_str().unwrap_or_default();
	let text: String = original.chars().take(chars).collect();
	let end = text.chars().count();
	let offset = output["offset"].as_u64().unwrap_or(0) as usize;
	let total = output["total_chars"].as_u64().unwrap_or(0) as usize;
	let next = offset.saturating_add(end);
	result["text"] = json!(text);
	result["next_offset"] = (next < total).then_some(json!(next)).unwrap_or(Value::Null);
	result["budget_limited"] = json!(end < original.chars().count());
	if end == 0 && !original.is_empty() {
		result["deferred"] = json!(true);
		result["message"] = json!(
			"No request budget remains for this Skill file. Continue on a later turn; do not repeat this read now."
		);
	}
	result
}

pub fn fit_skill_read_chars(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	output: &Value,
	budget: ThreadReadFitBudget,
) -> Option<usize> {
	fit_tool_result(context, call, "max_chars", budget, 1, |chars| {
		skill_read_result(output, chars)
	})
}

pub fn force_thread_read_compaction_window(window: usize, minimum_request: usize) -> usize {
	window
		.saturating_sub(POST_TOOL_CONTEXT_RESERVE)
		.max(minimum_request.min(window))
}

pub fn deferred_thread_read(call: &aidash_domain::provider::ToolCall) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: format!(
			"Retry this {} after reducing the retained context; its result envelope did not fit.",
			call.name
		),
		call: call.clone(),
	})
}

pub fn deferred_skill_read(call: &aidash_domain::provider::ToolCall) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: "Retry this skill_read after reducing the retained context; its result envelope did not fit.".into(),
		call: call.clone(),
	})
}

pub fn deferred_skill_asset_read(call: &aidash_domain::provider::ToolCall) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: "Retry this skill_asset_read after reducing the retained context; its result envelope did not fit.".into(),
		call: call.clone(),
	})
}

pub fn deferred_capability_description(
	call: &aidash_domain::provider::ToolCall,
) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: "Retry this capability_describe after reducing the retained context; its description did not fit.".into(),
		call: call.clone(),
	})
}

pub fn deferred_capability_search(call: &aidash_domain::provider::ToolCall) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: "Retry this capability_search after reducing the retained context; its result envelope did not fit.".into(),
		call: call.clone(),
	})
}

pub fn deferred_thread_observation(call: &aidash_domain::provider::ToolCall) -> Box<DeferredRead> {
	Box::new(DeferredRead {
		message: format!(
			"Retry this {} after reducing the retained context; its page did not fit.",
			call.name
		),
		call: call.clone(),
	})
}

/// Named durable slots are views of one prepared-result protocol.
pub fn tool_result_plan(
	pending: &ToolCallState,
	fitting: ResultFitting,
	call: &aidash_domain::provider::ToolCall,
	step: i32,
	cursor: usize,
) -> Result<(ThreadReadRange, Option<Value>)> {
	let range = match fitting {
		ResultFitting::ThreadRecord => thread_read_range(call)?,
		ResultFitting::SkillText => skill_read_range(call)?,
		ResultFitting::JournalText => journal_read_range(call)?,
		ResultFitting::SkillAsset => skill_asset_range(call)?,
		// A description is recorded whole, so it has no range to narrow.
		ResultFitting::CapabilityDescription => ThreadReadRange {
			offset: 0,
			requested: 0,
		},
		ResultFitting::CapabilitySearch | ResultFitting::JournalSearch => ThreadReadRange {
			offset: capability_search_offset(call),
			requested: aidash_domain::exposure::SEARCH_PAGE_SIZE,
		},
		ResultFitting::Observation => ThreadReadRange {
			offset: call.arguments["offset"].as_u64().unwrap_or(0) as usize,
			requested: call.arguments["limit"]
				.as_u64()
				.unwrap_or(context::observation::DEFAULT_LIMIT as u64) as usize,
		},
	};
	let saved = result_plan(pending, fitting)
		.as_ref()
		.filter(|plan| plan.step == step && plan.cursor == cursor && &plan.call == call)
		.map(|plan| plan.result.clone());
	Ok((range, saved))
}

pub fn result_plan(pending: &ToolCallState, fitting: ResultFitting) -> &Option<ReadPlan> {
	match fitting {
		ResultFitting::ThreadRecord => &pending.thread_read_plan,
		// Skill and capability reads share one prepared slot; a plan matches only its call.
		ResultFitting::SkillText
		| ResultFitting::JournalText
		| ResultFitting::JournalSearch
		| ResultFitting::SkillAsset
		| ResultFitting::CapabilityDescription
		| ResultFitting::CapabilitySearch => &pending.skill_read_plan,
		ResultFitting::Observation => &pending.workspace_observation_plan,
	}
}
pub fn result_plan_mut(
	pending: &mut ToolCallState,
	fitting: ResultFitting,
) -> &mut Option<ReadPlan> {
	match fitting {
		ResultFitting::ThreadRecord => &mut pending.thread_read_plan,
		ResultFitting::SkillText
		| ResultFitting::JournalText
		| ResultFitting::JournalSearch
		| ResultFitting::SkillAsset
		| ResultFitting::CapabilityDescription
		| ResultFitting::CapabilitySearch => &mut pending.skill_read_plan,
		ResultFitting::Observation => &mut pending.workspace_observation_plan,
	}
}
pub fn defer_result(
	fitting: ResultFitting,
	call: &aidash_domain::provider::ToolCall,
	selected_media: Vec<aidash_domain::media::ModelMedia>,
) -> (ThinkingState, aidash_domain::run_state::RunEventKind) {
	use aidash_domain::run_state::RunEventKind;
	let mut state = ThinkingState {
		force_thread_read_compaction: true,
		selected_media,
		..Default::default()
	};
	let event = match fitting {
		ResultFitting::ThreadRecord => {
			state.deferred_thread_read = Some(deferred_thread_read(call));
			RunEventKind::ReadDeferred
		}
		ResultFitting::SkillText => {
			state.deferred_skill_read = Some(deferred_skill_read(call));
			RunEventKind::SkillReadDeferred
		}
		ResultFitting::JournalText | ResultFitting::JournalSearch => {
			state.deferred_skill_read = Some(Box::new(DeferredRead {
				message: "Retry this Journal read after reducing the retained context; its result envelope did not fit.".into(),
				call: call.clone(),
			}));
			RunEventKind::JournalReadDeferred
		}
		ResultFitting::SkillAsset => {
			state.deferred_skill_read = Some(deferred_skill_asset_read(call));
			RunEventKind::SkillReadDeferred
		}
		ResultFitting::CapabilityDescription => {
			state.deferred_skill_read = Some(deferred_capability_description(call));
			RunEventKind::DescriptionDeferred
		}
		ResultFitting::CapabilitySearch => {
			state.deferred_skill_read = Some(deferred_capability_search(call));
			RunEventKind::SearchDeferred
		}
		ResultFitting::Observation => {
			state.deferred_thread_observation = Some(deferred_thread_observation(call));
			RunEventKind::ObservationDeferred
		}
	};
	(state, event)
}

pub fn workspace_observation_event_fits(
	context: &Context,
	call: &aidash_domain::provider::ToolCall,
	limit: usize,
	output: &Value,
	request_tokens: usize,
	request_window: usize,
	remaining_calls: usize,
) -> bool {
	tool_result_fits(
		context,
		call,
		"limit",
		limit,
		output.clone(),
		ThreadReadFitBudget {
			requested: limit,
			offset: 0,
			request_tokens,
			request_window,
			remaining_calls,
		},
	)
}

pub fn choose_inference_media(
	selected_parts: Vec<aidash_domain::provider::ContentPart>,
	human_parts: Vec<aidash_domain::provider::ContentPart>,
	headroom: usize,
	human_batch_present: bool,
	model: &ModelConfig,
) -> (Vec<aidash_domain::provider::ContentPart>, bool) {
	let mut combined = selected_parts;
	let selected_count = combined.len();
	combined.extend(human_parts);
	let defer_selected = human_batch_present
		&& (media_request_headroom(headroom, &combined, model).is_err()
			|| !model.has_current_media_route_for_parts(&combined));
	(
		if defer_selected {
			combined.split_off(selected_count)
		} else {
			combined
		},
		defer_selected,
	)
}

pub fn media_request_headroom(
	headroom: usize,
	parts: &[aidash_domain::provider::ContentPart],
	model: &ModelConfig,
) -> Result<()> {
	media::check_limits(model, parts)?;
	let request = media::run_media_budget_request(model, Vec::new());
	request
		.ensure_fits_with_parts(headroom, parts)
		.map_err(Into::into)
}

pub fn encoded_run_message_reservation(messages: &[Value]) -> usize {
	if messages.is_empty() {
		return 0;
	}
	let estimate = |current: Value| {
		aidash_domain::provider::ModelRequest {
			provider_tools: vec![],
			instructions: String::new(),
			context: json!({
				"current":current,
				"summary":"",
				"run_message_summary":"",
				"history":[]
			})
			.into(),
			tools: Vec::new(),
			max_output_tokens: 0,
			response_format: None,
			media_anchors: Default::default(),
			content_parts: Vec::new(),
			cache_scope: None,
			cache_breakpoints: false,
			tool_choice_none: false,
			in_history_exposure: false,
			routing_run: None,
			disable_provider_transforms: false,
			input_format: Default::default(),
			estimate: Default::default(),
		}
		.estimated_total_tokens()
	};
	estimate(json!({"run_messages":messages})).saturating_sub(estimate(json!({})))
}

pub fn read_only_after_model_media_selection(name: &str) -> bool {
	builtin_contract(name)
		.is_some_and(|contract| contract.behavior.permits(ToolUseMode::MediaPending))
}

pub fn pending_selected_media(pending: &ToolCallState) -> Vec<aidash_domain::media::ModelMedia> {
	pending.selected_media()
}

pub fn check_model_media_headroom(
	headroom: usize,
	parts: Vec<aidash_domain::provider::ContentPart>,
	model: &ModelConfig,
) -> Result<()> {
	let request = media::run_media_budget_request(model, parts);
	request.validate()?;
	media::check_limits(model, &request.content_parts)?;
	if !model.has_current_media_route_for_parts(&request.content_parts) {
		return Err(Error::Invalid(format!(
			"recipient model {} has no current media route for every selected format",
			model.model_id
		)));
	}
	request.ensure_fits(headroom).map_err(Into::into)
}

pub fn media_observation_budget(pending: &ToolCallState) -> usize {
	(pending.request_window / 16).clamp(256, 4096)
}

pub fn record_media_observation(
	context: &mut Context,
	text: &str,
	through_seq: Option<i64>,
	budget: usize,
) {
	let source = text.trim();
	let mut end = source.len().min(1024);
	while !source.is_char_boundary(end) {
		end -= 1;
	}
	loop {
		let event = ContextEvent::ModelMediaObservation {
			text: source[..end].into(),
			through_seq,
			truncated: end < source.len(),
		};
		if event.encoded_len() <= budget {
			context.push(event);
			break;
		}
		end -= 1;
		while !source.is_char_boundary(end) {
			end -= 1;
		}
	}
	let mut used = 0_usize;
	let mut remove = Vec::new();
	for index in (0..context.history.len()).rev() {
		let event = &context.history[index].event;
		if matches!(event, ContextEvent::ModelMediaObservation { .. }) {
			let bytes = event.to_string().len();
			if used.saturating_add(bytes) > budget {
				remove.push(index);
			} else {
				used += bytes;
			}
		}
	}
	for index in remove {
		context.history.remove(index);
	}
}

pub fn stale_media_pending(
	context: &mut Context,
	pending: &ToolCallState,
	observed_input_seq: &mut i64,
) -> ThinkingState {
	pending.stale(context, observed_input_seq)
}

pub fn response_epoch(revision: i64, step: i32) -> i64 {
	revision.saturating_add(i64::from(step)).saturating_add(1)
}

/// Read what a tool result directs the Run to do next (ADR 0240 §4).
///
/// An approval the call raised always wins. Otherwise the contract's declared
/// continuation decides; a `Continuation::Wait` result is read under the
/// `receipt` contract of the call, so a team receipt can never become a Task
/// Wait and no receipt without a positive wait length suspends the Run.
pub fn decode_continuation(
	contract: &ToolContract,
	output: &Value,
	input: &Value,
	receipt: WaitReceipt,
) -> Result<ToolContinuation> {
	#[derive(serde::Deserialize)]
	struct ApprovalView {
		approval_id: Uuid,
	}
	#[derive(serde::Deserialize)]
	struct HumanView {
		human_request_id: Option<Uuid>,
	}
	#[derive(serde::Deserialize)]
	#[serde(rename_all = "snake_case")]
	enum FrameworkStatus {
		ApprovalRequired,
		#[serde(other)]
		Other,
	}
	let status = output
		.get("status")
		.cloned()
		.and_then(|value| serde_json::from_value::<FrameworkStatus>(value).ok());
	if matches!(status, Some(FrameworkStatus::ApprovalRequired)) {
		let view: ApprovalView = serde_json::from_value(output.clone())
			.map_err(|_| Error::Invalid("approval result is missing a valid ID".into()))?;
		return Ok(ToolContinuation::AwaitApproval {
			approval_id: view.approval_id,
		});
	}
	match contract.behavior.continuation {
		Continuation::Human => {
			let view: HumanView = serde_json::from_value(output.clone())?;
			Ok(view
				.human_request_id
				.map_or(ToolContinuation::Continue, |request_id| {
					ToolContinuation::AwaitHuman { request_id }
				}))
		}
		Continuation::Wait => ToolContinuation::decode_wait_receipt(receipt, output)
			.map_err(|error| Error::Invalid(error.to_string())),
		Continuation::Operation => {
			let active = matches!(
				output["status"].as_str(),
				Some("prepared" | "submitted" | "running" | "cancelling")
			);
			let default_wait =
				if contract.authorization.requirements.contains(
					&aidash_domain::tool::AuthorizationRequirement::ExternalAgentDirection,
				) {
					5
				} else if input["background"] == true {
					0
				} else {
					300
				};
			let seconds = input["wait_seconds"]
				.as_u64()
				.unwrap_or(default_wait)
				.min(3600);
			match BoundedWaitSeconds::try_new(seconds) {
				// Zero seconds asks not to wait for the command at all.
				Ok(poll_after) if active => {
					let operation_id = serde_json::from_value(output["operation_id"].clone())
						.map_err(|_| {
							Error::Invalid("operation result is missing a valid ID".into())
						})?;
					Ok(ToolContinuation::AwaitOperation {
						operation_id,
						poll_after,
					})
				}
				_ => Ok(ToolContinuation::Continue),
			}
		}
		_ => Ok(ToolContinuation::Continue),
	}
}
/// Return a complete UTF-8 prefix, including one character when the byte quota is tiny.
pub fn bounded_utf8_end(text: &str, start: usize, max_bytes: usize) -> usize {
	let mut end = start.saturating_add(max_bytes).min(text.len());
	while !text.is_char_boundary(end) {
		end -= 1;
	}
	if max_bytes > 0 && end == start && start < text.len() {
		return start + text[start..].chars().next().unwrap().len_utf8();
	}
	end
}

#[cfg(test)]
mod tests;

pub mod media;

pub mod semantic_context;

pub mod cancellation;

pub mod admission;

pub mod headroom;

pub mod batch;
