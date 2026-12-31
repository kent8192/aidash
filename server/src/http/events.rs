//! Resume committed Workspace and Task events in publication order (ADR 0220, ADR 0294).
//! Mutable Task rows carry no new cursor. Recheck the session and access on every poll.
use super::*;
use crate::{
	models::{Messages, RunActivities, TaskRuns, TaskStateEvents},
	store::tenants as membership,
	tasks_db,
};
use aidash_application::coordination::TaskState;
use aidash_domain::{Message, TaskId};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use reinhardt::db::orm::{AtomicTransaction as Tx, Model};
use std::{collections::HashMap, convert::Infallible, fmt::Write, str::FromStr, time::Duration};
use uuid::Uuid;

const PAGE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cursor {
	Sequence(i64),
	Legacy {
		message: Option<Uuid>,
		step: Option<Uuid>,
	},
}

impl FromStr for Cursor {
	type Err = Error;

	fn from_str(text: &str) -> Result<Self> {
		let invalid = || Error::Invalid("invalid event cursor".into());
		if let Some(seq) = text.strip_prefix("s.") {
			return seq
				.parse::<i64>()
				.ok()
				.filter(|seq| *seq >= 0)
				.map(Self::Sequence)
				.ok_or_else(invalid);
		}
		let (message, step) = text.split_once('.').unwrap_or((text, "-"));
		let parse = |id: &str| {
			(id != "-")
				.then(|| Uuid::parse_str(id).map_err(|_| invalid()))
				.transpose()
		};
		Ok(Self::Legacy {
			message: parse(message)?,
			step: parse(step)?,
		})
	}
}

macro_rules! scoped {
	($model:ident, $ws:expr, $task:expr) => {{
		let mut query = $model::objects().filter($model::field_workspace_id().eq($ws.get()));
		if let Some(id) = $task {
			query = query.filter($model::field_task_id().eq(id.get()));
		}
		query
	}};
}

impl Cursor {
	async fn resolve(self, tx: &mut Tx, ws: WorkspaceId, task: Option<TaskId>) -> Result<i64> {
		let (message, step) = match self {
			Self::Sequence(seq) => return Ok(seq),
			Self::Legacy { message, step } => (message, step),
		};
		let mut after = 0;
		if let Some(id) = message {
			after = scoped!(Messages, ws, task)
				.filter(Messages::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.map_or(0, |m| m.stream_seq);
		}
		if let Some(id) = step {
			let last = scoped!(RunActivities, ws, task)
				.filter(RunActivities::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.map_or(0, |a| a.stream_seq);
			after = after.max(last);
		}
		Ok(after)
	}
}

struct Event {
	seq: i64,
	name: &'static str,
	data: Value,
}

#[derive(Default)]
struct News {
	events: Vec<Event>,
	rows: Vec<Row>,
	state: Option<State>,
}

struct Row {
	event: &'static str,
	id: String,
	data: String,
}

fn row(event: &'static str, id: impl ToString, value: &impl serde::Serialize) -> Result<Row> {
	Ok(Row {
		event,
		id: id.to_string(),
		data: serde_json::to_string(value)?,
	})
}

fn rows(task: &TaskState) -> Result<Vec<Row>> {
	let claims = task.claims.iter().map(|c| row("claim", c.id, c));
	let artifacts = tasks::listed(task).into_iter().map(|artifact| {
		let id = format!("{}:{}", artifact["id"], artifact["version"]);
		row("artifact", id, &artifact)
	});
	let candidates = task.candidates.iter().map(|c| row("candidate", c.id, c));
	let judgments = task.judgments.iter().map(|j| row("judgment", j.id, j));
	let notices = tasks::notices(task).into_iter().map(|notice| {
		row(
			"notice",
			format!("{}:{}", notice.run_id, notice.id),
			&notice,
		)
	});
	claims
		.chain(notices)
		.chain(artifacts)
		.chain(candidates)
		.chain(judgments)
		.collect()
}

struct State {
	event: Value,
	/// Changes with everything that a reader has to fetch because no event carries it.
	seen_as: String,
}

async fn published(
	tx: &mut Tx,
	ws: WorkspaceId,
	task: Option<TaskId>,
	after: i64,
) -> Result<Vec<Event>> {
	// READ COMMITTED gives each SELECT its own snapshot. Fix a visible upper bound before
	// reading any page so a later activity cannot advance past a concurrent Message.
	macro_rules! latest {
		($model:ident) => {
			scoped!($model, ws, task)
				.filter($model::field_stream_seq().gt(after))
				.order_by(&["-stream_seq"])
				.limit(1)
				.all_with_executor(tx)
				.await?
				.pop()
				.map_or(after, |r| r.stream_seq)
		};
	}
	let through = latest!(Messages)
		.max(latest!(RunActivities))
		.max(latest!(TaskStateEvents));
	if through == after {
		return Ok(vec![]);
	}
	macro_rules! page {
		($model:ident) => {
			scoped!($model, ws, task)
				.filter($model::field_stream_seq().gt(after))
				.filter($model::field_stream_seq().lte(through))
				.order_by(&["stream_seq"])
				.limit(PAGE)
				.all_with_executor(tx)
				.await?
		};
	}
	let mut events = Vec::new();
	for row in page!(Messages) {
		events.push(message_event(row)?);
	}
	for row in page!(RunActivities) {
		let mut data = tasks::step(&row);
		if task.is_none() {
			data["task_id"] = json!(row.task_id);
		}
		events.push(Event {
			seq: row.stream_seq,
			name: "activity",
			data,
		});
	}
	for row in page!(TaskStateEvents) {
		events.push(Event {
			seq: row.stream_seq,
			name: "state",
			data: json!({
				"task_id":row.task_id,
				"status":row.status,
				"current_goal_revision":row.current_goal_revision,
				"runs_updated_at":row.recorded_at
			}),
		});
	}
	events.sort_unstable_by_key(|event| event.seq);
	events.truncate(PAGE);
	Ok(events)
}

fn message_event(row: Messages) -> Result<Event> {
	let seq = row.stream_seq;
	let message: Message = serde_json::from_value(serde_json::to_value(row)?)?;
	Ok(Event {
		seq,
		name: "message",
		data: serde_json::to_value(message)?,
	})
}

async fn snapshot(tx: &mut Tx, ws: WorkspaceId, id: TaskId) -> Result<(Vec<Row>, State)> {
	let workspace = membership::read_workspace(tx, ws).await?;
	let tenant = membership::read_tenant(tx, workspace.tenant_id).await?;
	let mut state = WorkspaceState::new(tenant, workspace);
	Box::pin(tasks_db::load(tx, &mut state, Some(id))).await?;
	let shown = state.task(id)?;
	let runs: Vec<_> = shown
		.runs
		.values()
		.map(|run| json!([run.id, run.phase, run.wait_reason, run.peer_wait]))
		.collect();
	let changed = scoped!(TaskRuns, ws, Some(id))
		.order_by(&["-updated_at"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map_or(shown.task.updated_at, |r| r.updated_at);
	let event = json!({
		"status": shown.task.status,
		"current_goal_revision": shown.task.current_goal_revision,
		"runs_updated_at": changed,
	});
	let seen_as = json!([shown.task.status, shown.task.current_goal_revision, runs]).to_string();
	Ok((rows(shown)?, State { event, seen_as }))
}

async fn news(
	store: &Store,
	req: &Request,
	ws: WorkspaceId,
	task: Option<TaskId>,
	cursor: Cursor,
	streams: bool,
) -> Result<News> {
	database::run_owner(database::run_root(async |outside| {
		let by = identity::authenticate(store, outside, req).await?;
		store
			.workspace_tx(outside, ws, async |tx| {
				membership::access(tx, ws, by.person).await?;
				let after = cursor.resolve(tx, ws, task).await?;
				if !streams {
					return list(tx, ws, task, after).await;
				}
				let events = Box::pin(published(tx, ws, task, after)).await?;
				let mut news = News {
					events,
					..Default::default()
				};
				if let Some(id) = task
					&& news.events.len() < PAGE
				{
					let (rows, state) = Box::pin(snapshot(tx, ws, id)).await?;
					news.rows = rows;
					news.state = Some(state);
				}
				Ok(news)
			})
			.await
	}))
	.await
}

async fn list(tx: &mut Tx, ws: WorkspaceId, task: Option<TaskId>, after: i64) -> Result<News> {
	if let Some(id) = task {
		use crate::models::Tasks;
		if Tasks::objects()
			.filter(Tasks::field_workspace_id().eq(ws.get()))
			.filter(Tasks::field_id().eq(id.get()))
			.all_with_executor(tx)
			.await?
			.is_empty()
		{
			return Err(Error::NotFound("Task".into()));
		}
	}
	let events = scoped!(Messages, ws, task)
		.filter(Messages::field_stream_seq().gt(after))
		.order_by(&["stream_seq"])
		.all_with_executor(tx)
		.await?
		.into_iter()
		.map(message_event)
		.collect::<Result<Vec<_>>>()?;
	Ok(News {
		events,
		..Default::default()
	})
}

#[derive(Default)]
struct Reader {
	rows: HashMap<(&'static str, String), String>,
	state: String,
}

impl Reader {
	fn tell(&mut self, news: News) -> String {
		let mut text = String::new();
		let mut transition = false;
		for Event { seq, name, data } in news.events {
			transition |= name == "state";
			let _ = writeln!(text, "id: s.{seq}\nevent: {name}\ndata: {data}\n");
		}
		// Full pages of committed events have no snapshot. Keep the last rows until
		// the next snapshot can distinguish a withdrawal from a delayed refresh.
		if news.state.is_none() && news.rows.is_empty() {
			return text;
		}
		let previous = std::mem::replace(&mut self.rows, HashMap::with_capacity(news.rows.len()));
		let mut changed = previous.len() != news.rows.len();
		for Row { event, id, data } in news.rows {
			let key = (event, id);
			if previous.get(&key) != Some(&data) {
				let _ = writeln!(text, "event: {event}\ndata: {data}\n");
				changed = true;
			}
			self.rows.insert(key, data);
		}
		if let Some(state) = news.state {
			if !transition && (changed || self.state != state.seen_as) {
				let _ = writeln!(text, "event: state\ndata: {}\n", state.event);
			}
			self.state = state.seen_as;
		}
		text
	}
}

pub(super) fn stream(
	frames: impl futures_util::Stream<Item = std::result::Result<Frame<Bytes>, Infallible>>
	+ Send
	+ 'static,
) -> transport::ResponseBody {
	let mut result = hyper::Response::new(StreamBody::new(frames).boxed_unsync());
	let headers = result.headers_mut();
	headers.insert(
		"content-type",
		http::HeaderValue::from_static("text/event-stream"),
	);
	headers.insert("cache-control", http::HeaderValue::from_static("no-store"));
	// A proxy that collects the response would hold every event back.
	headers.insert("x-accel-buffering", http::HeaderValue::from_static("no"));
	result
}

pub(super) fn wants_stream(req: &Request) -> bool {
	req.header("accept")
		.is_some_and(|accept| accept.contains("text/event-stream"))
}

pub(super) async fn respond(store: Store, req: Request) -> Result<transport::ResponseBody> {
	let decoded = parts(&req.path)?;
	let mut path = decoded.iter().map(String::as_str).collect::<Vec<_>>();
	let mut streams = path.last() == Some(&"stream");
	if streams {
		path.pop();
	}
	streams |= wants_stream(&req);
	let (ws, task) = match path.as_slice() {
		["api", "workspaces", ws, "tasks", id, "events"] => (ws.parse()?, Some(id.parse()?)),
		["api", "workspaces", ws, "events"] => (ws.parse()?, None),
		_ => return Err(absent()),
	};
	let mut cursor = req
		.header("last-event-id")
		.map(str::parse)
		.transpose()?
		.unwrap_or(Cursor::Sequence(0));
	let mut latest = Box::pin(news(&store, &req, ws, task, cursor, streams)).await?;
	if !streams {
		let messages: Vec<_> = latest.events.into_iter().map(|e| e.data).collect();
		return Ok(transport::response(Reply::json(messages)?));
	}
	Ok(stream(async_stream::stream! {
		let mut reader = Reader::default();
		loop {
			let full = latest.events.len() == PAGE;
			if let Some(last) = latest.events.last() {
				cursor = Cursor::Sequence(last.seq);
			}
			let text = reader.tell(latest);
			yield Ok(Frame::data(if text.is_empty() {
				Bytes::from_static(b": current\n\n")
			} else {
				Bytes::from(text)
			}));
			if !full {
				tokio::time::sleep(Duration::from_secs(1)).await;
			}
			let Ok(current) = Box::pin(news(&store, &req, ws, task, cursor, true)).await else { break };
			latest = current;
		}
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_committed_events_advance_the_cursor() {
		let snapshot = || News {
			state: Some(State {
				event: json!({"status":"active"}),
				seen_as: "active".into(),
			}),
			..Default::default()
		};
		let with = |released: bool| News {
			rows: vec![row("claim", 7, &json!({"id":7,"released":released})).unwrap()],
			..snapshot()
		};
		let mut reader = Reader::default();
		assert!(reader.tell(with(false)).contains("event: claim"));
		assert!(reader.tell(with(false)).is_empty());
		let changed = reader.tell(with(true));
		assert!(changed.contains(r#""released":true"#));
		assert!(!changed.contains("id: "));
		assert!(reader.tell(News::default()).is_empty());
		assert!(reader.tell(snapshot()).contains("event: state"));
		assert!(reader.tell(snapshot()).is_empty());
		assert!(reader.tell(with(true)).contains("event: claim"));
	}

	#[test]
	fn malformed_cursors_do_not_restart_the_stream() {
		for invalid in ["s.-1", "s.", "s.9223372036854775808", "-.nonsense", "bad"] {
			assert!(invalid.parse::<Cursor>().is_err());
		}
	}
}
