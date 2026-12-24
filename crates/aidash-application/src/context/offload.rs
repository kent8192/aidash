//! Offloaded Result planning and Context Journal range notifications.
//!
//! A caller must journal original entries before adopting a returned projection.
//! `OffloadBatch::ranges` is the stable hand-off for Journal Query and memory
//! extraction; callers may pass it to their post-offload hook after persistence.

use aidash_domain::agent_result::replace_content;
pub use aidash_domain::context::offload::{
	MARKER_READ, grouped_marker, headless_marker, is_grouped_marker, is_marker,
	is_offloaded_result, marker,
};
use aidash_domain::context::{Context, ContextEvent, HistoryEntry};
use serde_json::Value;

/// An inclusive Context Journal range whose original remains retrievable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalRange {
	pub from_seq: u64,
	pub through_seq: u64,
}

/// Ranges newly offloaded by one projection update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffloadBatch {
	pub ranges: Vec<JournalRange>,
}

impl OffloadBatch {
	/// A recovery pass can collect both old and brand new results. Never
	/// exempt submitted history merely because it shares a batch with intake.
	pub fn record_compaction(&self, context: &mut Context, changed_older_history: bool) {
		context.compactions = context.compactions.saturating_add(1);
		if !changed_older_history
			&& !self.ranges.is_empty()
			&& self
				.ranges
				.iter()
				.all(|range| range.from_seq > context.journal.inferred_through)
		{
			context.intake_compactions = context.intake_compactions.saturating_add(1);
		}
	}
}

/// Register a delivered Journal Query or fallback result on the Run's durable
/// context. The caller persists the updated context with the delivered result;
/// repeated reads set `summary_pending` and make the next request carry a notice.
pub fn note_journal_read(
	context: &mut Context,
	range: JournalRange,
	result_seq: u64,
	step: u32,
	policy: &aidash_domain::context::policy::Effective,
) -> bool {
	context.offload_reads.record(
		range.from_seq,
		range.through_seq,
		result_seq,
		step,
		policy.reread_immunity_steps,
		policy.reread_summary_threshold,
	)
}

/// Track a delivered Journal tool result, given as the Run records it. Only a pinned
/// Journal builtin or descriptor may register a read; model aliases and other tools
/// cannot spoof it.
#[allow(clippy::too_many_arguments)] // The read is recorded with the call, its result position and the policy it ran under.
pub fn note_journal_result(
	context: &mut Context,
	reader_run: uuid::Uuid,
	contract: &aidash_domain::tool::ToolContract,
	input: &Value,
	recorded: &Value,
	result_seq: u64,
	step: u32,
	policy: &aidash_domain::context::policy::Effective,
) {
	use aidash_domain::tool::{ToolIdentity, providers::ToolDescriptor};
	// A success keeps the tool's fields in `data`; an error is read as it is.
	let result = aidash_domain::agent_result::payload(recorded);
	let operation = match &contract.identity {
		ToolIdentity::Builtin(id) => id.strip_prefix("builtin:").map(str::to_owned),
		ToolIdentity::Descriptor(id) => context.binding_snapshot.as_ref().and_then(|snapshot| {
			snapshot
				.bindings
				.iter()
				.find(|binding| &binding.identity == id)
				.and_then(|binding| {
					serde_json::from_value::<ToolDescriptor>(binding.definition.config.clone()).ok()
				})
				.filter(|descriptor| descriptor.provider == "core.journal@1")
				.map(|descriptor| descriptor.operation)
		}),
		_ => None,
	};
	let range = match operation.as_deref() {
		Some("journal_query")
			if (result["contract"] == "aidash.journal.query/1" && result["stdout"].is_string())
				|| aidash_domain::tool::failed_cell_printed(result) =>
		{
			input.get("journal_range").unwrap_or(&Value::Null)
		}
		Some("journal_read") if result["text"].is_string() => input,
		Some("journal_search") if result["results"].is_array() => input,
		_ => return,
	};
	let target_run = match input.get("run_id") {
		None | Some(Value::Null) => None,
		Some(value) => match value.as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()) {
			Some(id) if id == reader_run => None,
			Some(id) => Some(id),
			None => return,
		},
	};
	// A read without a range, such as a search or query of the whole
	// Journal, only protects its result: it never counts as reading one range
	// again (Decision 7).
	if range.get("from_seq").is_none() && range.get("through_seq").is_none() {
		context
			.offload_reads
			.protect(target_run, result_seq, step, policy.reread_immunity_steps);
		return;
	}
	let from_seq = range
		.get("from_seq")
		.and_then(Value::as_u64)
		.unwrap_or(0)
		.max(1);
	let through_seq = range
		.get("through_seq")
		.and_then(Value::as_u64)
		.unwrap_or(i64::MAX as u64);
	// Paging through one range delivers new text: only a page already
	// delivered counts as reading it again. A search pages by its cursor.
	let offset = match operation.as_deref() {
		Some("journal_read") => result.get("offset").and_then(Value::as_u64),
		Some("journal_search") => input
			.get("cursor")
			.and_then(Value::as_str)
			.and_then(|cursor| cursor.parse().ok()),
		_ => None,
	}
	.unwrap_or(0);
	if from_seq <= through_seq && through_seq <= i64::MAX as u64 {
		context.offload_reads.record_for(
			target_run,
			aidash_domain::context::offload::Page {
				from_seq,
				through_seq,
				offset,
			},
			result_seq,
			step,
			policy.reread_immunity_steps,
			policy.reread_summary_threshold,
		);
	}
}

fn entry_has_offloaded_marker(event: &ContextEvent) -> bool {
	match event {
		ContextEvent::StepState { state, harness } => {
			is_marker(state) || harness.as_ref().is_some_and(is_marker)
		}
		ContextEvent::Evidence { items } => items.iter().any(|item| {
			item.digest
				!= aidash_domain::context::EvidenceItem::digest(
					&item.key,
					item.field.as_deref(),
					&item.content,
				)
		}),
		ContextEvent::Tool { result, .. } => is_offloaded_result(result),
		_ => false,
	}
}

/// Offload one journaled result. Its Tool Call and position are retained.
/// Native evidence offloads item by item and keeps each item's digest, so a
/// later step never appends it again (#942). A step state other than the
/// latest one, which says what holds now, offloads whole.
fn replace(context: &mut Context, index: usize, batch: &mut OffloadBatch) -> bool {
	let latest_state = context
		.history
		.iter()
		.rposition(|entry| matches!(entry.event, ContextEvent::StepState { .. }));
	replace_at(context, index, latest_state, batch)
}

fn replace_at(
	context: &mut Context,
	index: usize,
	latest_state: Option<usize>,
	batch: &mut OffloadBatch,
) -> bool {
	let compact_results = context.cache_features().tool_results;
	let entry = &mut context.history[index];
	// A marker removes the media anchor. Wait until delivery or explicit
	// omission has been decided before replacing a media-bearing result.
	if matches!(
		entry.event,
		ContextEvent::Evidence { .. }
			| ContextEvent::StepState { .. }
			| ContextEvent::Tool { media: Some(_), .. }
	) && entry.seq > context.journal.inferred_through
	{
		return false;
	}
	let was_offloaded = entry_has_offloaded_marker(&entry.event);
	let seq = entry.seq;
	let mut shrink = |value: &mut Value| {
		if is_marker(value) {
			return false;
		}
		let replacement = marker(seq, value);
		if replacement.to_string().len() >= value.to_string().len() {
			return false;
		}
		*value = replacement;
		true
	};
	let replaced = match &mut entry.event {
		ContextEvent::Evidence { items } => {
			let mut replaced = false;
			for item in items {
				let seq = item.run_message_seq();
				if shrink(&mut item.content) {
					if !item.media.is_empty() {
						item.media_message_seq = seq;
					}
					replaced = true;
				}
			}
			replaced
		}
		ContextEvent::StepState { state, harness } if latest_state != Some(index) => {
			let shrunk = shrink(state);
			shrunk | harness.as_mut().is_some_and(&mut shrink)
		}
		_ => false,
	};
	if !matches!(entry.event, ContextEvent::Tool { .. }) {
		if replaced {
			context.offloaded.get_or_insert_default();
			if !was_offloaded {
				batch.ranges.push(JournalRange {
					from_seq: seq,
					through_seq: seq,
				});
			}
		}
		return replaced;
	}
	let ContextEvent::Tool { call, result, .. } = &mut entry.event else {
		return false;
	};
	if is_marker(result)
		|| ContextEvent::is_revoked_result(result)
		|| ContextEvent::is_expired_result(result)
	{
		return false;
	}
	let replaced = replace_content(result, entry.seq, |data| {
		if compact_results {
			aidash_domain::projection::tool_results::compact_marker(entry.seq, &call.name, data)
		} else {
			marker(entry.seq, data)
		}
	});
	if !replaced {
		return false;
	}
	context.offloaded.get_or_insert_default();
	batch.ranges.push(JournalRange {
		from_seq: entry.seq,
		through_seq: entry.seq,
	});
	true
}

fn shorten_entry_preview(entry: &mut HistoryEntry) -> bool {
	let seq = entry.seq;
	let shorten = |value: &mut Value| -> bool {
		if !is_marker(value) || is_grouped_marker(value) {
			return false;
		}
		let Some(head) = value.get("head").and_then(Value::as_str) else {
			return false;
		};
		let limit = aidash_domain::context::offload::SHORT_MARKER_HEAD_CHARS;
		if head.chars().count() <= limit {
			return false;
		}
		let short: String = head.chars().take(limit).collect();
		*value =
			aidash_domain::context::offload::marker_with_head(seq, &Value::String(short), limit);
		true
	};
	match &mut entry.event {
		ContextEvent::StepState { state, harness } => {
			let shrunk = shorten(state);
			shrunk | harness.as_mut().is_some_and(shorten)
		}
		ContextEvent::Evidence { items } => items
			.iter_mut()
			.map(|item| shorten(&mut item.content))
			.collect::<Vec<_>>()
			.contains(&true),
		_ => false,
	}
}

fn omit_entry_preview(context: &mut Context, index: usize, batch: &mut OffloadBatch) -> bool {
	let was_offloaded = entry_has_offloaded_marker(&context.history[index].event);
	let entry = &mut context.history[index];
	let seq = entry.seq;
	let omit = |value: &mut Value| -> bool {
		if is_grouped_marker(value) {
			return false;
		}
		if is_marker(value) {
			if value.get("head").is_none() {
				return false;
			}
			*value = headless_marker(seq);
			return true;
		}
		let replacement = headless_marker(seq);
		if replacement.to_string().len() >= value.to_string().len() {
			return false;
		}
		*value = replacement;
		true
	};
	let omitted = match &mut entry.event {
		ContextEvent::StepState { state, harness } => {
			let shrunk = omit(state);
			shrunk | harness.as_mut().is_some_and(omit)
		}
		ContextEvent::Evidence { items } => items
			.iter_mut()
			.map(|item| omit(&mut item.content))
			.collect::<Vec<_>>()
			.contains(&true),
		_ => false,
	};
	if omitted {
		context.offloaded.get_or_insert_default();
		if !was_offloaded {
			batch.ranges.push(JournalRange {
				from_seq: seq,
				through_seq: seq,
			});
		}
	}
	omitted
}

fn group_entry(context: &mut Context, index: usize, batch: &mut OffloadBatch) -> bool {
	let was_offloaded = entry_has_offloaded_marker(&context.history[index].event);
	let entry = &mut context.history[index];
	let seq = entry.seq;
	let grouped = grouped_marker(seq);
	let mark = |value: &mut Value| -> bool {
		if is_grouped_marker(value) {
			return false;
		}
		*value = grouped.clone();
		true
	};
	let updated = match &mut entry.event {
		ContextEvent::StepState { state, harness } => {
			let marked = mark(state);
			marked | harness.as_mut().is_some_and(mark)
		}
		ContextEvent::Evidence { items } => items
			.iter_mut()
			.map(|item| mark(&mut item.content))
			.collect::<Vec<_>>()
			.contains(&true),
		_ => false,
	};
	if updated {
		context.offloaded.get_or_insert_default();
		if !was_offloaded {
			batch.ranges.push(JournalRange {
				from_seq: seq,
				through_seq: seq,
			});
		}
	}
	updated
}

/// Offload newly received results exceeding their share of the window,
/// including results in an unfinished or protected Model Turn. The results of
/// one Model Turn, such as parallel calls (#613), share one share: its largest
/// results are offloaded until the rest fit in it. A result outside a turn
/// has the share to itself.
pub fn intake(context: &mut Context, window: usize, first_seq: u64, step: u32) -> OffloadBatch {
	let mut batch = OffloadBatch::default();
	// Older saved Tool Call states may lack a request window; the complete
	// fitting pass rechecks intake once the model window is known.
	if window == 0 {
		return batch;
	}
	let share = window / 4;

	let turns = aidash_domain::projection::native::model_turns(&context.history);
	let mut groups =
		std::collections::BTreeMap::<(Option<usize>, usize), Vec<(usize, usize)>>::new();
	for (index, entry) in context.history.iter().enumerate() {
		if entry.seq < first_seq || context.offload_reads.protects(entry.seq, step) {
			continue;
		}
		if let ContextEvent::Tool { result, .. } = &entry.event
			&& !is_offloaded_result(result)
		{
			let key = match turns[index] {
				Some(turn) => (Some(turn), 0),
				None => (None, index),
			};
			let tokens = result.to_string().len();
			groups.entry(key).or_default().push((tokens, index));
		}
	}
	for mut results in groups.into_values() {
		let mut total: usize = results.iter().map(|(tokens, _)| *tokens).sum();
		results.sort_by(|a, b| b.cmp(a));
		for (tokens, index) in results {
			if total <= share {
				break;
			}
			if replace(context, index, &mut batch) {
				total = total.saturating_sub(tokens);
			}
		}
	}
	batch.ranges.sort_by_key(|range| range.from_seq);
	batch
}

/// Replace oldest results until the full request reaches the target. The
/// protected recent tail has both count and size limits; the newest Native
/// Model Turn always stays protected. `size` estimates the complete request.
pub fn batch(
	context: &mut Context,
	window: usize,
	target_permille: u16,
	protected_tail_permille: u16,
	preserve_recent: usize,
	step: u32,
	size: impl FnMut(&Context) -> usize,
) -> OffloadBatch {
	batch_with_changes(
		context,
		window,
		target_permille,
		protected_tail_permille,
		preserve_recent,
		step,
		size,
	)
	.0
}

pub(super) fn batch_with_changes(
	context: &mut Context,
	window: usize,
	target_permille: u16,
	protected_tail_permille: u16,
	preserve_recent: usize,
	step: u32,
	mut size: impl FnMut(&Context) -> usize,
) -> (OffloadBatch, bool) {
	let mut result = OffloadBatch::default();
	let mut changed = false;
	let target = window.saturating_mul(usize::from(target_permille)) / 1000;
	let mut current_size = size(context);
	if current_size <= target {
		return (result, false);
	}
	let turns = aidash_domain::projection::native::model_turns(&context.history);
	let newest = turns.iter().flatten().max().copied();
	let latest_state = context
		.history
		.iter()
		.rposition(|entry| matches!(entry.event, ContextEvent::StepState { .. }));
	let first_turn = turns.iter().position(Option::is_some);
	let tail_limit = window.saturating_mul(usize::from(protected_tail_permille)) / 1000;
	let mut protected_size = 0usize;
	// `preserve_recent` counts Model Turns, as the policy and the Summary
	// Stage do; an event outside a turn counts alone.
	let mut protected_count = 0usize;
	let mut current = None;
	let mut protected = vec![false; context.history.len()];
	for index in (0..context.history.len()).rev() {
		if newest.is_some() && turns[index] == newest {
			protected[index] = true;
			continue;
		}
		let same_turn = turns[index].is_some() && turns[index] == current;
		// Native step states and evidence sit between turns; they are
		// protected with the tail around them but take no turn's place.
		// Historical states/evidence before the oldest turn are outside the tail.
		let between_turns = matches!(
			context.history[index].event,
			ContextEvent::StepState { .. } | ContextEvent::Evidence { .. }
		);
		let historical_between_turns = between_turns
			&& context.history[index].seq <= context.journal.inferred_through
			&& (protected_count >= preserve_recent || first_turn.is_none_or(|first| index < first));
		if historical_between_turns {
			break;
		}
		if !same_turn && !between_turns && protected_count >= preserve_recent {
			break;
		}
		let bytes = serde_json::to_string(&context.history[index].event).expect("history is JSON");
		let tokens = bytes.len();
		if protected_size.saturating_add(tokens) > tail_limit {
			break;
		}
		protected[index] = true;
		if !same_turn && !between_turns {
			protected_count += 1;
			current = turns[index];
		}
		protected_size += tokens;
	}
	for (index, kept) in protected.iter().copied().enumerate() {
		if current_size <= target {
			break;
		}
		if !kept
			&& !context
				.offload_reads
				.protects(context.history[index].seq, step)
			&& replace_at(context, index, latest_state, &mut result)
		{
			changed = true;
			current_size = size(context);
		}
	}

	// Delivery is a property of the original entry. Neither a covering
	// summary nor a shorter marker is evidence of acceptance.
	let eligible = |index: usize| {
		let entry = &context.history[index];
		matches!(
			entry.event,
			ContextEvent::StepState { .. } | ContextEvent::Evidence { .. }
		) && !protected[index]
			&& latest_state != Some(index)
			&& entry.seq <= context.journal.inferred_through
			&& !context.offload_reads.protects(entry.seq, step)
	};
	let eligible: Vec<_> = (0..context.history.len()).map(eligible).collect();
	for omit in [false, true] {
		for (index, &can_reduce) in eligible.iter().enumerate() {
			if current_size <= target {
				break;
			}
			if !can_reduce {
				continue;
			}
			let reduced = if omit {
				omit_entry_preview(context, index, &mut result)
			} else {
				shorten_entry_preview(&mut context.history[index])
			};
			if reduced {
				context.offloaded.get_or_insert_default();
				changed = true;
				current_size = size(context);
			}
		}
	}

	if current_size > target {
		use aidash_domain::projection::native::{is_grouped_entry, rendered_step_runs};
		// Measure each contiguous group as one replacement. An isolated
		// range reference can cost more than the data it would replace.
		'runs: for run in rendered_step_runs(&context.history) {
			for indices in run.split(|&i| !eligible[i]) {
				let mut originals = Vec::new();
				let initial_ranges = result.ranges.len();
				let offloaded = context.offloaded.clone();
				for &index in indices {
					let event = &context.history[index].event;
					if is_grouped_entry(event) {
						continue;
					}
					let original = event.clone();
					if group_entry(context, index, &mut result) {
						originals.push((index, original));
					}
				}
				if originals.is_empty() {
					continue;
				}
				let reduced = size(context);
				if reduced >= current_size {
					for (index, event) in originals {
						context.history[index].event = event;
					}
					result.ranges.truncate(initial_ranges);
					context.offloaded = offloaded;
					continue;
				}
				changed = true;
				current_size = reduced;
				if current_size <= target {
					break 'runs;
				}
			}
		}
	}

	result
		.ranges
		.sort_by_key(|range| (range.from_seq, range.through_seq));
	result.ranges.dedup();
	(result, changed)
}

/// Make room in an over-budget request by offloading the largest results
/// of its newest Model Turn. The turn and its call/result pairing survive.
pub(super) fn newest_results(
	context: &mut Context,
	step: u32,
	mut fits: impl FnMut(&Context) -> bool,
) -> OffloadBatch {
	let mut batch = OffloadBatch::default();
	let turns = aidash_domain::projection::native::model_turns(&context.history);
	let Some(newest) = turns.iter().flatten().max().copied() else {
		return batch;
	};
	let mut results = context
		.history
		.iter()
		.zip(turns)
		.enumerate()
		.filter_map(|(index, (entry, turn))| {
			if turn != Some(newest) || context.offload_reads.protects(entry.seq, step) {
				return None;
			}
			match &entry.event {
				ContextEvent::Tool { result, .. } if !is_offloaded_result(result) => {
					Some((result.to_string().len(), index))
				}
				_ => None,
			}
		})
		.collect::<Vec<_>>();
	results.sort_unstable_by(|left, right| right.cmp(left));
	for (_, index) in results {
		if fits(context) {
			break;
		}
		replace(context, index, &mut batch);
	}
	batch.ranges.sort_by_key(|range| range.from_seq);
	batch
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::provider::ToolCall;
	use serde_json::json;

	fn call(id: &str) -> ToolCall {
		ToolCall {
			id: id.into(),
			name: "read".into(),
			arguments: json!({}),
		}
	}

	fn turn(context: &mut Context, id: &str, bytes: usize) {
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 1,
			text: String::new(),
			calls: vec![id.into()],
			reasoning: None,
		});
		context.push(ContextEvent::tool(call(id), json!("x".repeat(bytes))));
	}

	fn size(context: &Context) -> usize {
		context
			.history
			.iter()
			.map(|entry| match &entry.event {
				ContextEvent::Tool { result, .. } => result.to_string().len() / 4,
				_ => 0,
			})
			.sum()
	}

	/// Record a Native step's state and evidence, as the Harness does.
	fn step(context: &mut Context, phase: &str, tasks: &[String]) {
		let mut pinned = json!({
			"agent_state": {"phase": phase},
			"turn_instructions": "i".repeat(1000),
			"thread": {"tasks": tasks},
		});
		aidash_domain::projection::native::record_step_state(context, &pinned);
		aidash_domain::projection::native::record_evidence(context, &mut pinned, usize::MAX);
	}

	fn whole(context: &Context) -> usize {
		context
			.history
			.iter()
			.map(|entry| serde_json::to_string(&entry.event).unwrap().len() / 4)
			.sum()
	}

	#[test]
	fn a_compaction_step_keeps_the_latest_state_and_never_reappends_evidence() {
		// Arrange: three Native steps, each with a new state and new evidence.
		let mut context = Context::default();
		let task = |n: usize| format!("{n}{}", "t".repeat(2000));
		let mut tasks = Vec::new();
		for (n, phase) in ["a", "b", "c"].into_iter().enumerate() {
			tasks.push(task(n));
			step(&mut context, phase, &tasks);
			turn(&mut context, &format!("call-{n}"), 10);
			context.journal.inferred_through = context.journal.head;
		}
		let latest = context
			.history
			.iter()
			.rposition(|entry| matches!(entry.event, ContextEvent::StepState { .. }))
			.unwrap();
		let latest_state = context.history[latest].clone();
		// Act
		let batch = batch(&mut context, 1000, 100, 1, 1, 0, whole);
		// Assert: older evidence and states are markers, the latest state is
		// whole and the newest turn's evidence stays protected.
		assert!(!batch.ranges.is_empty());
		assert_eq!(context.history[latest], latest_state);
		let first_evidence = context
			.history
			.iter()
			.find_map(|entry| match &entry.event {
				ContextEvent::Evidence { items } => Some(items),
				_ => None,
			})
			.unwrap();
		assert!(is_marker(&first_evidence[0].content));
		assert!(matches!(
			&context.history[0].event,
			ContextEvent::StepState { state, .. } if is_marker(state)
		));
		// The next step appends neither offloaded evidence nor an unchanged state.
		let before = context.history.len();
		step(&mut context, "c", &tasks);
		assert_eq!(context.history.len(), before);
		let pinned = json!({"thread": {"tasks": tasks}});
		let delivered =
			aidash_domain::projection::native::delivered_evidence(&context, &pinned, "thread")
				.unwrap();
		assert_eq!(delivered["tasks"][0], Value::Null);
	}

	#[test]
	fn marker_names_original_and_does_not_request_a_tool_reexecution() {
		let original = json!(format!("{}tail", "あ".repeat(300)));
		let value = marker(42, &original);
		assert_eq!(value["head"], "あ".repeat(300));
		assert!(is_marker(&value));
		let text = value.to_string();
		assert!(text.contains("Journal Query"));
		assert!(text.contains("\"from_seq\":42"));
		assert!(text.contains("\"through_seq\":42"));
		assert!(!text.contains("run the tool"));
	}

	#[test]
	fn intake_offloads_large_result_even_in_latest_turn() {
		let mut context = Context::default();
		assert!(!aidash_domain::context::journal_query::offloaded_any(
			&context
		));
		turn(&mut context, "large", 12_000);
		let range = intake(&mut context, 1000, 1, 0);
		assert_eq!(
			range.ranges,
			vec![JournalRange {
				from_seq: 2,
				through_seq: 2
			}]
		);
		assert!(
			matches!(&context.history[1].event, ContextEvent::Tool { call, result, .. } if call.id == "large" && is_marker(result))
		);
		range.record_compaction(&mut context, false);
		assert_eq!(context.compactions, 1);
		assert_eq!(context.prefix_rewrites(), 0);
		let mut restored: Context =
			serde_json::from_value(serde_json::to_value(context).unwrap()).unwrap();
		assert_eq!(restored.prefix_rewrites(), 0);
		restored.journal.inferred_through = 2;
		range.record_compaction(&mut restored, false);
		assert_eq!(restored.prefix_rewrites(), 1);
		assert!(aidash_domain::context::journal_query::offloaded_any(
			&restored
		));
	}

	/// What the harness records for a call of `tool` that returned `receipt`.
	fn recorded(tool: &str, receipt: Value) -> Value {
		let result = aidash_domain::tool::builtin_result(tool, receipt, true);
		aidash_domain::agent_result::AgentReply::new(result, std::time::Duration::ZERO)
			.stored()
			.unwrap()
	}

	#[test]
	fn completed_journal_results_share_immunity_and_escalation() {
		let mut context = Context::default();
		let policy = aidash_domain::context::policy::Effective::of(None);
		let input = json!({"from_seq":3,"through_seq":5});
		for (name, arguments, result) in [
			(
				"journal_read",
				input.clone(),
				json!({"text":"x".repeat(10_000)}),
			),
			(
				"journal_search",
				input.clone(),
				json!({"results":[{"seq":3}]}),
			),
			(
				"journal_query",
				json!({"journal_range":input}),
				json!({"contract":"aidash.journal.query/1","stdout":"found"}),
			),
		] {
			let result = recorded(name, result);
			context.push(ContextEvent::tool(call(name), result.clone()));
			let seq = context.journal.head;
			let contract = aidash_domain::tool::builtin_contract(name).unwrap();
			note_journal_result(
				&mut context,
				uuid::Uuid::nil(),
				&contract,
				&arguments,
				&result,
				seq,
				10,
				&policy,
			);
		}
		assert_eq!(context.offload_reads.ranges.len(), 3);
		assert!(context.offload_reads.summary_pending && context.offload_reads.notice_pending);
		assert!(intake(&mut context, 1000, 1, 13).ranges.is_empty());
		assert_eq!(intake(&mut context, 1000, 1, 14).ranges.len(), 1);
		let restored: Context =
			serde_json::from_value(serde_json::to_value(context).unwrap()).unwrap();
		assert_eq!(restored.offload_reads.ranges[2].reads, 3);
	}

	#[test]
	fn reads_of_the_same_sequence_in_different_runs_are_counted_separately() {
		let mut context = Context::default();
		let policy = aidash_domain::context::policy::Effective::of(None);
		let contract = aidash_domain::tool::builtin_contract("journal_read").unwrap();
		let creator = uuid::Uuid::from_u128(42);
		let reader = uuid::Uuid::from_u128(1);
		for (seq, input) in [
			(1, json!({"from_seq":3,"through_seq":5})),
			(2, json!({"run_id":creator,"from_seq":3,"through_seq":5})),
			(3, json!({"run_id":creator,"from_seq":3,"through_seq":5})),
			(4, json!({"run_id":reader,"from_seq":3,"through_seq":5})),
		] {
			note_journal_result(
				&mut context,
				reader,
				&contract,
				&input,
				&recorded("journal_read", json!({"text":"result"})),
				seq,
				10,
				&policy,
			);
		}
		assert_eq!(
			context
				.offload_reads
				.ranges
				.iter()
				.map(|read| read.reads)
				.collect::<Vec<_>>(),
			[1, 1, 2, 2]
		);
		assert!(!context.offload_reads.summary_pending);
		let mut restored: Context =
			serde_json::from_value(serde_json::to_value(context).unwrap()).unwrap();
		assert_eq!(restored.offload_reads.ranges[1].target_run, Some(creator));
		let query = aidash_domain::tool::builtin_contract("journal_query").unwrap();
		note_journal_result(
			&mut restored,
			reader,
			&query,
			&json!({"run_id":creator,"journal_range":{"from_seq":3,"through_seq":5}}),
			&recorded(
				"journal_query",
				json!({"contract":"aidash.journal.query/1","stdout":"result"}),
			),
			5,
			10,
			&policy,
		);
		assert_eq!(restored.offload_reads.ranges[4].reads, 3);
		assert!(restored.offload_reads.summary_pending);
	}

	#[test]
	fn paging_and_unranged_reads_do_not_ask_for_a_summary() {
		let mut context = Context::default();
		let policy = aidash_domain::context::policy::Effective::of(None);
		let read = aidash_domain::tool::builtin_contract("journal_read").unwrap();
		let search = aidash_domain::tool::builtin_contract("journal_search").unwrap();
		let query = aidash_domain::tool::builtin_contract("journal_query").unwrap();
		let mut seq = 0;
		let mut note = |context: &mut Context,
		                contract: &aidash_domain::tool::ToolContract,
		                input: Value,
		                result: Value| {
			seq += 1;
			note_journal_result(
				context,
				uuid::Uuid::nil(),
				contract,
				&input,
				// A success is recorded alike whichever Journal tool returned it.
				&recorded("journal_read", result),
				seq,
				10,
				&policy,
			);
		};
		// One 9000-char original read in three pages.
		for offset in [0, 4000, 8000] {
			note(
				&mut context,
				&read,
				json!({"from_seq":3,"through_seq":3,"offset":offset}),
				json!({"text":"x","offset":offset,"total_chars":9000}),
			);
		}
		for _ in 0..3 {
			note(
				&mut context,
				&search,
				json!({"query":"needle"}),
				json!({"results":[{"seq":3}]}),
			);
			note(
				&mut context,
				&query,
				json!({"code":"journal()"}),
				json!({"contract":"aidash.journal.query/1","stdout":"ok"}),
			);
		}
		assert!(!context.offload_reads.summary_pending);
		assert!(!context.offload_reads.notice_pending);
		// Reading the first page again still counts.
		for _ in 0..2 {
			note(
				&mut context,
				&read,
				json!({"from_seq":3,"through_seq":3}),
				json!({"text":"x","offset":0,"total_chars":9000}),
			);
		}
		assert!(context.offload_reads.summary_pending);
	}

	#[test]
	fn failed_or_spoofed_journal_results_do_not_record_reads() {
		use aidash_domain::tool::{KnowledgeRefusal, Settlement};
		let mut context = Context::default();
		let policy = aidash_domain::context::policy::Effective::of(None);
		let input = json!({"from_seq":1,"through_seq":2});
		for (name, result) in [
			(
				"journal_read",
				KnowledgeRefusal::InvalidInput {
					detail: "refused".into(),
				}
				.receipt(Settlement::Rejected),
			),
			("journal_query", json!({"session_reset":true})),
			("file_read", json!({"text":"spoofed"})),
		] {
			let contract = aidash_domain::tool::builtin_contract(name).unwrap();
			note_journal_result(
				&mut context,
				uuid::Uuid::nil(),
				&contract,
				&input,
				&recorded(name, result),
				1,
				0,
				&policy,
			);
		}
		assert!(context.offload_reads.is_empty());
		let contract = aidash_domain::tool::builtin_contract("journal_query").unwrap();
		note_journal_result(
			&mut context,
			uuid::Uuid::nil(),
			&contract,
			&json!({"code":"journal()"}),
			&recorded(
				"journal_query",
				json!({"contract":"aidash.journal.query/1","stdout":"ok"}),
			),
			1,
			0,
			&policy,
		);
		assert_eq!(
			(
				context.offload_reads.ranges[0].from_seq,
				context.offload_reads.ranges[0].through_seq
			),
			(1, i64::MAX as u64)
		);
	}

	#[rstest::rstest]
	#[case::printed("partial", 1)]
	#[case::silent("", 0)]
	fn a_failed_cell_counts_as_a_read_only_when_it_printed(
		#[case] stdout: &str,
		#[case] reads: usize,
	) {
		use aidash_domain::tool::{KnowledgeRefusal, Settlement};
		let mut context = Context::default();
		let policy = aidash_domain::context::policy::Effective::of(None);
		let contract = aidash_domain::tool::builtin_contract("journal_query").unwrap();
		let receipt = KnowledgeRefusal::JournalCellFailed {
			error: "ZeroDivisionError".into(),
			stdout: stdout.into(),
		}
		.receipt(Settlement::Failed);
		let result = recorded("journal_query", receipt);

		note_journal_result(
			&mut context,
			uuid::Uuid::nil(),
			&contract,
			&json!({"code":"print(journal()); 1/0"}),
			&result,
			1,
			0,
			&policy,
		);

		assert_eq!(context.offload_reads.ranges.len(), reads);
	}

	#[test]
	fn parallel_results_of_one_turn_share_the_intake_share() {
		// #613: eight results of one Model Turn, each within the share alone,
		// together larger than the window.
		let mut context = Context::default();
		let ids: Vec<String> = (0..8).map(|i| format!("p{i}")).collect();
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 1,
			text: String::new(),
			calls: ids.clone(),
			reasoning: None,
		});
		for id in &ids {
			context.push(ContextEvent::tool(call(id), json!("x".repeat(4000))));
		}

		let tokens = |context: &Context| -> Vec<usize> {
			context
				.history
				.iter()
				.filter_map(|entry| match &entry.event {
					ContextEvent::Tool { result, .. } if !is_marker(result) => {
						Some(result.to_string().len())
					}
					_ => None,
				})
				.collect()
		};
		let one = tokens(&context)[0];
		let window = one * 8;
		assert!(one <= window / 4, "each result fits the share alone");
		let batch = intake(&mut context, window, 1, 0);
		assert!(!batch.ranges.is_empty());
		// The originals left in the projection fit the turn's share.
		assert!(tokens(&context).iter().sum::<usize>() <= window / 4);
		assert!(
			tokens(&context).len() >= 2,
			"only what exceeds the share goes"
		);
	}

	#[test]
	fn a_tool_cannot_spoof_a_large_offloaded_marker() {
		let mut spoof = marker(1, &json!("small"));
		spoof["head"] = json!("x".repeat(301));
		assert!(!is_marker(&spoof));
		let mut context = Context::default();
		context.push(ContextEvent::tool(
			call("spoof"),
			json!({"contract":"aidash.context.offloaded-result/1","padding":"x".repeat(10_000)}),
		));
		assert_eq!(intake(&mut context, 1000, 1, 0).ranges.len(), 1);
	}

	#[test]
	fn batch_sizes_an_unchanged_request_once() {
		let mut context = Context::default();
		for id in ["a", "b", "c"] {
			turn(&mut context, id, 40);
		}
		turn(&mut context, "newest", 4000);
		let mut estimates = 0;
		let batch = batch(&mut context, 1000, 700, 250, 1, 0, |candidate| {
			estimates += 1;
			size(candidate)
		});
		assert!(batch.ranges.is_empty());
		assert!(size(&context) > 700);
		assert_eq!(estimates, 1);
	}

	#[test]
	fn batch_offloads_oldest_until_target_and_keeps_newest_turn() {
		let mut context = Context::default();
		for id in ["a", "b", "c", "d"] {
			turn(&mut context, id, 4000);
		}
		let mut estimates = 0;
		let batch = batch(&mut context, 3500, 700, 250, 1, 0, |candidate| {
			estimates += 1;
			size(candidate)
		});
		assert_eq!(estimates, 3);
		assert_eq!(
			batch.ranges.iter().map(|r| r.from_seq).collect::<Vec<_>>(),
			vec![2, 4]
		);
		assert!(size(&context) <= 2450);
		assert!(
			matches!(&context.history[7].event, ContextEvent::Tool { result, .. } if !is_marker(result))
		);
	}

	#[test]
	fn protected_tail_is_bounded_by_size_not_only_count() {
		let mut context = Context::default();
		for id in ["a", "b", "c"] {
			turn(&mut context, id, 4000);
		}
		let batch = batch(&mut context, 2500, 700, 250, 20, 0, size);
		assert!(batch.ranges.iter().any(|r| r.from_seq == 2));
		assert!(batch.ranges.iter().any(|r| r.from_seq == 4));
		assert!(
			matches!(&context.history[5].event, ContextEvent::Tool { result, .. } if !is_marker(result))
		);
	}

	#[test]
	fn a_read_back_result_is_not_offloaded_during_its_immunity() {
		let mut context = Context::default();
		turn(&mut context, "readback", 12_000);
		let policy = aidash_domain::context::policy::Effective::of(None);
		let original = JournalRange {
			from_seq: 9,
			through_seq: 9,
		};
		assert!(!note_journal_read(&mut context, original, 2, 4, &policy));
		assert!(intake(&mut context, 1000, 1, 7).ranges.is_empty());
		assert_eq!(intake(&mut context, 1000, 1, 8).ranges.len(), 1);
	}

	#[test]
	fn batch_shortens_and_omits_oldest_previews_before_grouping() {
		let mut context = Context::default();
		for n in 0..8 {
			let mut pinned = json!({
				"agent_state": {"phase": format!("{n}:{}", "s".repeat(1200))},
				"thread": {"tasks": [{"title": format!("{n}:{}", "t".repeat(1200))}]},
			});
			aidash_domain::projection::native::record_step_state(&mut context, &pinned);
			aidash_domain::projection::native::record_evidence(
				&mut context,
				&mut pinned,
				usize::MAX,
			);
		}
		context.journal.inferred_through = context.journal.head;
		turn(&mut context, "newest", 10);

		// Start from a history of individually offloaded entries.
		let mut first = OffloadBatch::default();
		for index in 0..16 {
			replace(&mut context, index, &mut first);
		}
		assert_eq!(first.ranges.len(), 15);
		let first_marker_head = match &context.history[0].event {
			ContextEvent::StepState { state, .. } => state["head"].as_str().unwrap().len(),
			_ => panic!("expected step state"),
		};
		assert_eq!(first_marker_head, 300);

		// Tighter target forces preview shortening/omission on oldest entries
		// without re-offloading any sequence or grouping when omission suffices.
		let current = whole(&context);
		let tight_window = ((current - 300) * 1000 / 700).max(100);
		let (second, changed) =
			batch_with_changes(&mut context, tight_window, 700, 50, 1, 2, whole);
		assert!(changed);
		assert!(
			second.ranges.is_empty(),
			"already-offloaded entries must not be re-emitted: {:?}",
			second.ranges
		);
		match &context.history[0].event {
			ContextEvent::StepState { state, .. } => {
				assert!(is_marker(state));
				assert!(!is_grouped_marker(state));
				assert!(
					state
						.get("head")
						.and_then(Value::as_str)
						.is_none_or(|head| head.chars().count() < 300)
				);
			}
			_ => panic!("expected step state"),
		}
		// Newest eligible state before latest keeps its 300-char preview when
		// shortening oldest entries already reached target.
		match &context.history[12].event {
			ContextEvent::StepState { state, .. } => {
				assert_eq!(state["head"].as_str().map(|s| s.chars().count()), Some(300));
			}
			_ => panic!("expected step state"),
		}
	}

	#[test]
	fn batch_groups_old_step_states_and_evidence_and_preserves_protected_entries() {
		let mut context = Context::default();
		// 20 old steps with small states and evidence (some already offloaded,
		// some small verbatim, plus one read-protected entry).
		for n in 0..20 {
			let mut pinned = json!({
				"agent_state": {"step": n, "note": "x".repeat(40)},
				"thread": {"tasks": [{"title": format!("task-{n}")}]},
			});
			aidash_domain::projection::native::record_step_state(&mut context, &pinned);
			aidash_domain::projection::native::record_evidence(
				&mut context,
				&mut pinned,
				usize::MAX,
			);
		}
		// Pre-offload seq 1 so we verify no re-offload occurs for already-offloaded seqs.
		let first = &mut context.history[0];
		if let ContextEvent::StepState { state, .. } = &mut first.event {
			*state = marker(first.seq, state);
		}
		// Protect seq 5 (step 2's StepState) via ReadGuard immunity.
		let protected_seq = context.history[4].seq;
		let policy = aidash_domain::context::policy::Effective::of(None);
		note_journal_read(
			&mut context,
			JournalRange {
				from_seq: 1,
				through_seq: 1,
			},
			protected_seq,
			10,
			&policy,
		);
		context.journal.inferred_through = context.journal.head;

		// Add an input awaiting its first inference (seq > inferred_through)
		// and a latest StepState, plus one Model Turn.
		let mut awaiting = json!({
			"agent_state": {"step": 21},
			"run_messages": [{"seq": 1, "content": "awaiting inference"}],
		});
		aidash_domain::projection::native::record_evidence(&mut context, &mut awaiting, usize::MAX);
		let awaiting_seq = context.history.last().unwrap().seq;
		aidash_domain::projection::native::record_step_state(&mut context, &awaiting);
		let latest_state_seq = context.history.last().unwrap().seq;
		turn(&mut context, "final", 10);

		let native_size = |ctx: &Context| -> usize {
			aidash_domain::projection::native::native_context(ctx, &json!({}))
				.history
				.iter()
				.map(|msg| serde_json::to_string(msg).unwrap().len() / 4)
				.sum()
		};
		let before = native_size(&context);
		// Budget exactly the two reducible ranges and the protected entries.
		let mut expected = context.clone();
		for index in (0..40).filter(|&i| i != 4) {
			group_entry(&mut expected, index, &mut OffloadBatch::default());
		}
		let target = native_size(&expected);
		let (first, changed) =
			batch_with_changes(&mut context, target, 1000, 50, 1, 10, native_size);
		assert!(changed);
		assert!(
			native_size(&context) <= target,
			"actual {} target {target}",
			native_size(&context)
		);
		assert!(native_size(&context) < before);
		// Seq 1 was already offloaded; protected_seq, awaiting_seq, and latest_state_seq stay intact.
		assert!(
			first
				.ranges
				.iter()
				.all(|range| range.from_seq == range.through_seq)
		);
		assert!(!first.ranges.iter().any(|range| range.from_seq == 1));
		assert!(
			!first
				.ranges
				.iter()
				.any(|range| range.from_seq == protected_seq)
		);
		assert!(
			!first
				.ranges
				.iter()
				.any(|range| range.from_seq == awaiting_seq)
		);
		assert!(
			!first
				.ranges
				.iter()
				.any(|range| range.from_seq == latest_state_seq)
		);

		assert!(matches!(
			&context.history[0].event,
			ContextEvent::StepState { state, .. } if is_grouped_marker(state)
		));
		assert!(matches!(
			&context.history[4].event,
			ContextEvent::StepState { state, .. } if !is_marker(state)
		));
		assert!(context.history.iter().any(|entry| {
			entry.seq == awaiting_seq
				&& matches!(&entry.event, ContextEvent::Evidence { items } if !is_marker(&items[0].content))
		}));
		assert!(context.history.iter().any(|entry| {
			entry.seq == latest_state_seq
				&& matches!(&entry.event, ContextEvent::StepState { state, .. } if !is_marker(state))
		}));

		// Running batch again, even with a tighter target, makes no resizes or
		// re-offloads for unchanged entries.
		let snapshot = context.clone();
		let (repeat, repeat_changed) =
			batch_with_changes(&mut context, 100, 700, 50, 1, 10, native_size);
		assert!(repeat.ranges.is_empty());
		assert!(!repeat_changed);
		assert_eq!(context.history, snapshot.history);
	}
}
