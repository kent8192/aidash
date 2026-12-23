//! Visibility is applied before pages, snapshots and fitted observations are disclosed.
use crate::{
	Result,
	ports::authorization::{projection::ThreadProjection, visibility::RunVerdicts},
};
use aidash_domain::{
	Event, Message, Task, ThreadSnapshot,
	provenance::{Content, ContentKind, Ledger, shows},
	threads::TaskPage,
	unconfirmed::{Kind, Tally},
};
use serde_json::Value;
use uuid::Uuid;
/// Bound raw visibility work to 4096 candidates before returning a continuation.
pub const EVENT_SCAN_LIMIT: usize = 4096;
/// Match the 100-item Thread message window and bound the projected response size.
pub const EVENT_PROJECTION_PAGE: usize = 100;

#[derive(Debug)]
pub struct EventRead {
	pub events: Vec<Event>,
	pub cursor: i64,
	pub partial: bool,
	pub unconfirmed: Tally,
}
pub async fn task_page(
	scope: &mut dyn ThreadProjection,
	threads: &[Uuid],
	offset: u64,
) -> Result<TaskPage> {
	let mut cursor = offset;
	let mut tasks: Vec<Task> = vec![];
	let mut unconfirmed = Tally::new();
	let ledger = scope.ledger().await?;
	loop {
		let rows = scope.task_rows(threads, cursor).await?;
		let exhausted = rows.len() < 500;
		for task in rows {
			cursor = cursor.saturating_add(1);
			if let Some(ref ledger) = ledger
				&& !shows(ledger, &Content::new(ContentKind::Task, task.id))
			{
				continue;
			}
			scope.begin_row();
			let visible = scope.task_visible(&task).await?;
			let silence = scope.take_row_silence();
			if unconfirmed.settle(silence, Kind::Task, task.thread_id, visible) {
				tasks.push(task);
			}
			if tasks.len() == 500 {
				return Ok(TaskPage {
					tasks,
					next_offset: Some(cursor),
					unconfirmed: unconfirmed.into_entries(),
				});
			}
		}
		if exhausted {
			return Ok(TaskPage {
				tasks,
				next_offset: None,
				unconfirmed: unconfirmed.into_entries(),
			});
		}
	}
}
pub async fn latest_visible_events(
	scope: &mut dyn ThreadProjection,
	threads: &[Uuid],
	include_marketplace: bool,
) -> Result<Vec<Event>> {
	latest_visible_events_counted(scope, threads, include_marketplace, i64::MAX)
		.await
		.map(|page| page.events)
}
/// The latest visible events and the events left out because a Node did not answer (#770).
pub async fn latest_visible_events_counted(
	scope: &mut dyn ThreadProjection,
	threads: &[Uuid],
	include_marketplace: bool,
	before: i64,
) -> Result<EventRead> {
	let mut cursor = before;
	let mut partial = false;
	let mut result = vec![];
	let mut unconfirmed = Tally::new();
	let mut scanned = 0;
	// Every event of a Run would otherwise repeat that Run's full disclosure check (#292).
	let mut runs = RunVerdicts::default();
	let ledger = scope.ledger().await?;
	while scanned < EVENT_SCAN_LIMIT {
		let page_size = (EVENT_SCAN_LIMIT - scanned).min(EVENT_PROJECTION_PAGE);
		let rows = scope
			.event_rows(threads, include_marketplace, cursor, page_size)
			.await?;
		let exhausted = rows.len() < page_size;
		scanned += rows.len();
		let mut rows = rows.into_iter().peekable();
		while let Some(event) = rows.next() {
			cursor = event.sequence;
			if let Some(ref ledger) = ledger
				&& !event_shown_by_ledger(ledger, &event)
			{
				continue;
			}
			scope.begin_row();
			let visible = scope.event_visible(&event, &mut runs).await?;
			let silence = scope.take_row_silence();
			if unconfirmed.settle_in(silence, Kind::Event, event.thread_id, visible) {
				result.push(event);
			}
			if result.len() == EVENT_PROJECTION_PAGE {
				partial = rows.peek().is_some();
				break;
			}
		}
		if exhausted {
			break;
		}
		if result.len() == EVENT_PROJECTION_PAGE || scanned == EVENT_SCAN_LIMIT {
			partial = partial
				|| !scope
					.event_rows(threads, include_marketplace, cursor, 1)
					.await?
					.is_empty();
			break;
		}
	}
	result.reverse();
	Ok(EventRead {
		events: result,
		cursor,
		partial,
		unconfirmed,
	})
}
pub async fn latest_visible_messages(
	scope: &mut dyn ThreadProjection,
	thread: Uuid,
) -> Result<Vec<Message>> {
	latest_visible_messages_counted(scope, thread)
		.await
		.map(|(messages, _)| messages)
}
/// The latest visible messages and the messages left out because a Node did not answer (#770).
pub async fn latest_visible_messages_counted(
	scope: &mut dyn ThreadProjection,
	thread: Uuid,
) -> Result<(Vec<Message>, Tally)> {
	let mut offset = 0;
	let mut result = vec![];
	let mut unconfirmed = Tally::new();
	let ledger = scope.ledger().await?;
	loop {
		let rows = scope.message_rows(thread, offset).await?;
		let exhausted = rows.len() < 100;
		for message in rows {
			if let Some(ref ledger) = ledger
				&& !shows(ledger, &Content::new(ContentKind::Message, message.id))
			{
				continue;
			}
			scope.begin_row();
			let visible = scope.message_visible(&message).await?;
			let silence = scope.take_row_silence();
			if unconfirmed.settle(silence, Kind::Message, message.thread_id, visible) {
				result.push(message);
			}
			if result.len() == 100 {
				break;
			}
		}
		if exhausted || result.len() == 100 {
			break;
		}
		offset += 100;
	}
	result.reverse();
	Ok((result, unconfirmed))
}
pub async fn snapshot_untracked(
	scope: &mut dyn ThreadProjection,
	id: Uuid,
	events_before: Option<i64>,
) -> Result<ThreadSnapshot> {
	let thread = scope.thread(id).await?;
	scope.require(&thread, "thread.read").await?;
	let mut unconfirmed = Tally::new();
	let (events, next_event_cursor) = if scope.decide(&thread, "thread.events").await? {
		let page =
			latest_visible_events_counted(scope, &[id], false, events_before.unwrap_or(i64::MAX))
				.await?;
		unconfirmed.merge(page.unconfirmed);
		(page.events, page.partial.then(|| page.cursor.to_string()))
	} else {
		(vec![], None)
	};
	let thread_row = scope.thread_row(id).await?;
	let thread_tasks = scope.thread_tasks(id).await?;
	let (messages, left_out) = latest_visible_messages_counted(scope, id).await?;
	unconfirmed.merge(left_out);
	let mut snapshot = ThreadSnapshot {
		thread: thread_row,
		tasks: thread_tasks,
		messages,
		events,
		partial: next_event_cursor.is_some(),
		next_event_cursor,
		unconfirmed: vec![],
	};
	let ledger = scope.ledger().await?;
	let mut tasks = vec![];
	for task in snapshot.tasks {
		if let Some(ref ledger) = ledger
			&& !shows(ledger, &Content::new(ContentKind::Task, task.id))
		{
			continue;
		}
		scope.begin_row();
		let visible = scope.task_visible(&task).await?;
		let silence = scope.take_row_silence();
		if unconfirmed.settle(silence, Kind::Task, task.thread_id, visible) {
			tasks.push(task);
		}
	}
	snapshot.tasks = tasks;
	// Each message was judged by `latest_visible_messages` and is judged again
	// here. Messages dropped by the first pass are not in the list, so a message
	// dropped now, because a Node stopped answering in between, is counted once.
	let mut messages = vec![];
	for message in snapshot.messages {
		if let Some(ref ledger) = ledger
			&& !shows(ledger, &Content::new(ContentKind::Message, message.id))
		{
			continue;
		}
		scope.begin_row();
		let visible = scope.message_visible(&message).await?;
		let silence = scope.take_row_silence();
		if unconfirmed.settle(silence, Kind::Message, message.thread_id, visible) {
			messages.push(message);
		}
	}
	snapshot.messages = messages;
	snapshot.unconfirmed = unconfirmed.into_entries();
	Ok(snapshot)
}
pub async fn snapshot(
	scope: &mut dyn ThreadProjection,
	id: Uuid,
	events_before: Option<i64>,
) -> Result<ThreadSnapshot> {
	let snapshot = snapshot_untracked(scope, id, events_before).await?;
	scope.track(&snapshot).await?;
	Ok(snapshot)
}
pub async fn observation_fitted<F>(
	scope: &mut dyn ThreadProjection,
	id: Uuid,
	offset: usize,
	limit: usize,
	fits: F,
) -> Result<Option<(usize, Value)>>
where
	F: FnMut(usize, &Value) -> Result<bool>,
{
	fitted(scope, id, None, offset, limit, fits).await
}
/// `exclude_run` leaves that Run's own events out before the page is
/// projected, counted and tracked, so all three describe the same rows.
async fn fitted<F>(
	scope: &mut dyn ThreadProjection,
	id: Uuid,
	exclude_run: Option<Uuid>,
	offset: usize,
	limit: usize,
	fits: F,
) -> Result<Option<(usize, Value)>>
where
	F: FnMut(usize, &Value) -> Result<bool>,
{
	let mut snapshot = snapshot_untracked(scope, id, None).await?;
	if let Some(run) = exclude_run {
		aidash_domain::context::observation::without_run_events(&mut snapshot, run);
	}
	let ids = snapshot
		.messages
		.iter()
		.map(|message| message.id)
		.collect::<Vec<_>>();
	let attachments = scope.message_attachments(id, &ids).await?;
	let enrich = |output: &mut Value| {
		if let Some(messages) = output["messages"].as_array_mut() {
			for message in messages {
				let id = message["id"]
					.as_str()
					.and_then(|value| value.parse::<Uuid>().ok());
				message["attachments"] = serde_json::json!(
					attachments
						.iter()
						.filter(|row| Some(row.message_id) == id)
						.map(|row| &row.attachment)
						.collect::<Vec<_>>()
				);
			}
		}
	};
	let mut fits = fits;
	let Some((fitted_limit, mut output)) = aidash_domain::context::observation::fit_projection(
		&snapshot,
		offset,
		limit,
		|n, candidate| {
			let mut candidate = candidate.clone();
			enrich(&mut candidate);
			fits(n, &candidate)
		},
	)?
	else {
		return Ok(None);
	};
	enrich(&mut output);
	let dependencies = ThreadSnapshot {
		next_event_cursor: None,
		partial: false,
		thread: snapshot.thread.clone(),
		tasks: snapshot
			.tasks
			.iter()
			.skip(offset)
			.take(fitted_limit)
			.cloned()
			.collect(),
		events: snapshot
			.events
			.iter()
			.rev()
			.skip(offset)
			.take(fitted_limit)
			.cloned()
			.collect(),
		messages: snapshot
			.messages
			.iter()
			.rev()
			.skip(offset)
			.take(fitted_limit)
			.cloned()
			.collect(),
		unconfirmed: vec![],
	};
	scope.track(&dependencies).await?;
	Ok(Some((fitted_limit, output)))
}
/// Event-only reads need the same Task identity as the snapshot gate.
pub(crate) fn event_task_id(event: &Event) -> Option<Uuid> {
	[
		&event.data["task"]["id"],
		&event.data["task_id"],
		&event.data["id"],
	]
	.into_iter()
	.find_map(|value| value.as_str()?.parse().ok())
}

pub(crate) fn event_shown_by_ledger(ledger: &Ledger, event: &Event) -> bool {
	let Some(thread_id) = event.thread_id else {
		return event.kind.starts_with("marketplace.");
	};
	if !shows(
		ledger,
		&Content::new(ContentKind::WorkspaceEvents, thread_id),
	) {
		return false;
	}
	let id = |value: &Value| value.as_str().and_then(|s| s.parse::<Uuid>().ok());
	if event.kind.starts_with("conversation.") {
		return id(&event.data["id"])
			.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Conversation, id)));
	}
	if event.kind.starts_with("generation.") {
		return id(&event.data["id"])
			.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Generation, id)));
	}
	if event.kind == "execution.created" {
		return id(&event.data["id"])
			.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Run, id)));
	}
	if event.kind == "message.created" || event.kind == "message.thread_opened" {
		return id(&event.data["id"])
			.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Message, id)));
	}
	if event.kind.starts_with("task.") {
		let task_id = event_task_id(event);
		return task_id.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Task, id)))
			&& event
				.data
				.get("message_id")
				.filter(|value| !value.is_null())
				.is_none_or(|value| {
					id(value)
						.is_some_and(|id| shows(ledger, &Content::new(ContentKind::Message, id)))
				});
	}
	// A Thread stream alone cannot disclose a sibling's Run events.
	event.data.get("run_id").is_none_or(|value| {
		id(value).is_some_and(|id| shows(ledger, &Content::new(ContentKind::Run, id)))
	})
}

#[cfg(test)]
mod tests;

/// An unconstrained observation still records only its selected page before disclosure.
/// A Run's per-step Thread view passes its own id as `exclude_run` (#942);
/// the model's observe tool passes `None` and sees every event.
pub async fn observation(
	scope: &mut dyn ThreadProjection,
	id: Uuid,
	offset: usize,
	limit: usize,
	exclude_run: Option<Uuid>,
) -> Result<Value> {
	fitted(scope, id, exclude_run, offset, limit, |_, _| Ok(true))
		.await?
		.map(|(_, output)| output)
		.ok_or_else(|| crate::Error::Invalid("thread observation could not be fitted".into()))
}
