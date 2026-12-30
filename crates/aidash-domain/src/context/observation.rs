//! Bounded model views. Durable snapshots and audit payloads remain unchanged.
use crate::{Error, Result, ThreadSnapshot, agent_result::Means};
use serde_json::{Value, json};

pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 50;

pub use crate::unconfirmed::NOTE as UNCONFIRMED_NOTE;

const LABEL: usize = 256;
const BODY: usize = 512;
const KIND: usize = 128;
const TRUNCATED: &str = "… [truncated]";
const PREVIEWS: &str = "Previews may omit the end of a record.";

fn preview(text: &str, limit: usize) -> String {
	let mut chars = text.chars();
	let mut head: String = chars.by_ref().take(limit).collect();
	if chars.next().is_some() {
		head.push_str(TRUNCATED);
	}
	head
}

/// Home projects a page without knowing the receiving Run's tools. Only
/// decorate host-generated suffixes, never the same words in a record.
pub fn guide_reader(page: &mut Value, reader: Option<&Means>) {
	if page["view"] != "workspace_observation_v1" {
		return;
	}
	let marker = reader.map(|tool| format!("… [use {}]", tool.as_str()));
	let suffix = marker.as_deref().unwrap_or(TRUNCATED);
	let guide = |row: &mut Value, field: &str, limit: usize| {
		if let Some(Value::String(text)) = row.get_mut(field)
			&& let Some(prefix) = text
				.strip_suffix(TRUNCATED)
				// A Home running the previous version still sends its old hint.
				.or_else(|| text.strip_suffix("… [use workspace_read]"))
			&& prefix.chars().count() == limit
		{
			text.truncate(prefix.len());
			text.push_str(suffix);
		}
	};
	if let Some(thread) = page.get_mut("thread") {
		guide(thread, "title", LABEL);
	}
	for (collection, field, limit) in [
		("tasks", "title", LABEL),
		("tasks", "description_preview", BODY),
		("events", "kind", KIND),
		("messages", "sender", LABEL),
		("messages", "content_preview", BODY),
	] {
		if let Some(Value::Array(rows)) = page.get_mut(collection) {
			for row in rows {
				guide(row, field, limit);
			}
		}
	}
	page["details"] = match reader {
		Some(tool) => json!(format!(
			"Use {} with kind and id for full records. Concatenate its content chunks in offset order to recover the JSON record.",
			tool.as_str()
		)),
		None => json!(PREVIEWS),
	};
}

/// Collections are paged independently with a common offset. Events/messages
/// are newest first; tasks/artifacts retain snapshot order. Counts and cursors
/// describe this snapshot, so callers should refresh after concurrent changes.
pub fn project(snapshot: &ThreadSnapshot, offset: usize, limit: usize) -> Value {
	let limit = limit.clamp(1, MAX_LIMIT);
	let w = &snapshot.thread;
	let mut value = json!({
		"view":"workspace_observation_v1",
		"thread":{"id":w.id,"title":preview(&w.title,LABEL),"revision":w.revision},
		"tasks":snapshot.tasks.iter().skip(offset).take(limit).map(|t| json!({
			"id":t.id,"title":preview(&t.title,LABEL),"description_preview":preview(&t.description,BODY),
			"status":t.status,"owner":t.owner,"parent_id":t.parent_id,"revision":t.revision,
			"dependencies":t.dependencies.iter().take(MAX_LIMIT).collect::<Vec<_>>(),
			"dependency_count":t.dependencies.len()
		})).collect::<Vec<_>>(),
		"events":snapshot.events.iter().rev().skip(offset).take(limit).map(|e| json!({
			"id":e.id,"sequence":e.sequence,"kind":preview(&e.kind,KIND),"created_at":e.created_at
		})).collect::<Vec<_>>(),
		"messages":snapshot.messages.iter().rev().skip(offset).take(limit).map(|m| json!({
			"id":m.id,"sender":preview(&m.sender,LABEL),"content_preview":preview(&m.content,BODY),"created_at":m.created_at
		})).collect::<Vec<_>>(),
		"details":PREVIEWS
	});
	// Only when something was left out, so an ordinary result does not change.
	crate::unconfirmed::attach(&mut value, snapshot.unconfirmed.clone());
	for (name, count) in [
		("tasks", snapshot.tasks.len()),
		("events", snapshot.events.len()),
		("messages", snapshot.messages.len()),
	] {
		let end = offset.saturating_add(limit).min(count);
		value["pages"][name] = json!({"offset":offset,"limit":limit,"total":count,"next_offset":(end<count).then_some(end)});
	}
	value
}

/// Drop the Thread events that `run` produced itself (`data.run_id`) from
/// a snapshot, before it is projected for that Run's per-step view (#942).
/// They are the Run's own lifecycle telemetry, which its history already
/// holds; every step mints new ones, so as evidence they would never repeat
/// and history would grow each step. The model's observe tool keeps them.
pub fn without_run_events(snapshot: &mut ThreadSnapshot, run: uuid::Uuid) {
	snapshot.events.retain(|event| {
		event
			.data
			.get("run_id")
			.and_then(Value::as_str)
			.and_then(|id| id.parse::<uuid::Uuid>().ok())
			!= Some(run)
	});
}

/// Select the largest observation page that fits without causing authorization
/// tracking for pages that will be discarded. Callers may size each
/// projection against the complete pending tool event, then track only the
/// page returned here.
pub fn fit_projection<F, E>(
	snapshot: &ThreadSnapshot,
	offset: usize,
	requested_limit: usize,
	mut fits: F,
) -> std::result::Result<Option<(usize, Value)>, E>
where
	F: FnMut(usize, &Value) -> std::result::Result<bool, E>,
{
	let requested_limit = requested_limit.clamp(1, MAX_LIMIT);
	for limit in (1..=requested_limit).rev() {
		let output = project(snapshot, offset, limit);
		if fits(limit, &output)? {
			return Ok(Some((limit, output)));
		}
	}
	Ok(None)
}

pub fn chunk_record(
	value: Value,
	kind: &str,
	id: &str,
	offset: usize,
	max_chars: usize,
) -> Result<Value> {
	let id = id
		.parse::<uuid::Uuid>()
		.map_err(|_| Error::Invalid("invalid thread record id".into()))?;
	let text = value.to_string();
	let total = text.chars().count();
	if offset > total {
		return Err(Error::Invalid("thread record offset out of range".into()));
	}
	let content: String = text
		.chars()
		.skip(offset)
		.take(max_chars.min(16000))
		.collect();
	let end = offset + content.chars().count();
	Ok(json!({
		"kind":kind,"id":id,"encoding":"json","content":content,
		"offset":offset,"total_chars":total,"next_offset":(end<total).then_some(end),
		"budget_limited":max_chars == 0
	}))
}

/// Upgrade replayed legacy observations in the working context only. Human
/// records, other tool results and the durable invocation journal stay intact.
pub fn normalize_history(history: &mut [super::HistoryEntry]) {
	for entry in history {
		if let super::ContextEvent::Tool { call, result, .. } = &mut entry.event
			&& crate::tool::thread_tools::is(&call.name, "thread_observe")
			&& let data = crate::agent_result::payload_mut(result)
			&& data["view"] != "workspace_observation_v1"
			&& let Ok(snapshot) = serde_json::from_value::<ThreadSnapshot>(data.clone())
		{
			*data = project(&snapshot, 0, DEFAULT_LIMIT);
		}
	}
}

#[cfg(test)]
mod tests;
