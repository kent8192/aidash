//! The stream of a Workspace or a Task. A cursor names the last Message and the last step that
//! arrived, so a reader goes on where it stopped. The session and the access of the reader are
//! checked again before every delivery.
use super::*;
use aidash_application::coordination::TaskState;
use aidash_domain::{Message, TaskId, ids::MessageId};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use std::{
	collections::{HashMap, HashSet},
	convert::Infallible,
	fmt::Write,
	str::FromStr,
	time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Copy, Default)]
struct Cursor {
	message: Option<MessageId>,
	step: Option<Uuid>,
}

impl FromStr for Cursor {
	type Err = Error;

	fn from_str(text: &str) -> Result<Self> {
		let (message, step) = text.split_once('.').unwrap_or((text, "-"));
		Ok(Self {
			message: match message {
				"-" => None,
				id => Some(id.parse()?),
			},
			step: match step {
				"-" => None,
				id => Some(
					Uuid::parse_str(id)
						.map_err(|_| Error::Invalid("invalid event cursor".into()))?,
				),
			},
		})
	}
}

impl std::fmt::Display for Cursor {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.message {
			Some(id) => write!(f, "{id}.")?,
			None => f.write_str("-.")?,
		}
		match self.step {
			Some(id) => write!(f, "{id}"),
			None => f.write_str("-"),
		}
	}
}

/// What there is to tell now.
struct News {
	messages: Vec<Message>,
	steps: Vec<(Uuid, Value)>,
	rows: Vec<Row>,
	state: Option<State>,
}

/// A claim, an Artifact, a candidate or a judgment as it is now. A later one with the same id
/// replaces it.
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
	claims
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

async fn news(
	store: &Store,
	req: &Request,
	ws: WorkspaceId,
	task: Option<TaskId>,
	after: Option<Uuid>,
) -> Result<News> {
	database::run_owner(database::run_root(async |outside| {
		let by = identity::authenticate(store, outside, req).await?;
		let (messages, rows, state) = store
			.read_workspace(outside, ws, move |state, _| {
				state.access(by.person)?;
				let mut messages: Vec<Message> = match task {
					Some(id) => state.task(id)?.messages.clone(),
					None => state
						.tasks
						.values()
						.flat_map(|t| t.messages.iter().cloned())
						.collect(),
				};
				messages.sort_by_key(|m| (m.created_at, m.id));
				let Some(id) = task else {
					return Ok((messages, Vec::new(), None));
				};
				let shown = state.task(id)?;
				let runs: Vec<_> = shown
					.runs
					.values()
					.map(|run| json!([run.id, run.phase, run.wait_reason]))
					.collect();
				let claims: Vec<_> = shown
					.claims
					.iter()
					.map(|c| json!([c.id, c.claim_generation, c.released_at, c.waiting_run_ids]))
					.collect();
				let candidates: Vec<_> = shown
					.candidates
					.iter()
					.map(|c| json!([c.id, c.status]))
					.collect();
				let judgments: Vec<_> = shown
					.judgments
					.iter()
					.map(|j| json!([j.id, j.state]))
					.collect();
				let event = json!({
					"status": shown.task.status,
					"current_goal_revision": shown.task.current_goal_revision,
				});
				let seen_as = json!([
					event,
					runs,
					claims,
					candidates,
					judgments,
					shown.artifacts.len(),
					shown.withdrawn.len(),
					shown.task.budget_limit_nanocredits,
				])
				.to_string();
				Ok((messages, rows(shown)?, Some(State { event, seen_as })))
			})
			.await?;
		let (steps, changed) = match task {
			Some(id) => tasks::steps(store, outside, ws, id, after).await?,
			None => Default::default(),
		};
		let state = state.map(|mut state| {
			state.event["runs_updated_at"] = json!(changed);
			state
		});
		Ok(News {
			messages,
			steps,
			rows,
			state,
		})
	}))
	.await
}

/// What a reader has been told so far.
#[derive(Default)]
struct Reader {
	cursor: Cursor,
	/// Steps that may be found once more, because their ids are close to the newest one.
	steps: HashSet<Uuid>,
	/// What was told of each row last.
	rows: HashMap<(&'static str, String), String>,
	state: String,
}

impl Reader {
	/// The events that are new to this reader. Every one of them moves the cursor.
	fn tell(&mut self, news: &News) -> serde_json::Result<String> {
		let mut text = String::new();
		let mut say = |cursor: Cursor, event: &str, data: String| {
			// Writing to a String cannot fail.
			let _ = write!(text, "id: {cursor}\nevent: {event}\ndata: {data}\n\n");
		};
		let from = self
			.cursor
			.message
			.and_then(|id| news.messages.iter().position(|m| m.id == id))
			.map_or(0, |at| at + 1);
		for message in &news.messages[from..] {
			self.cursor.message = Some(message.id);
			say(self.cursor, "message", serde_json::to_string(message)?);
		}
		for (id, step) in &news.steps {
			if self.steps.contains(id) {
				continue;
			}
			self.cursor.step = self.cursor.step.max(Some(*id));
			say(self.cursor, "activity", step.to_string());
		}
		self.steps = news.steps.iter().map(|(id, _)| *id).collect();
		for Row { event, id, data } in &news.rows {
			let told = self.rows.entry((event, id.clone())).or_default();
			if told != data {
				told.clone_from(data);
				say(self.cursor, event, data.clone());
			}
		}
		if let Some(state) = &news.state
			&& state.seen_as != self.state
		{
			self.state.clone_from(&state.seen_as);
			say(self.cursor, "state", state.event.to_string());
		}
		Ok(text)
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
	let mut reader = Reader {
		cursor: req
			.header("last-event-id")
			.map(str::parse)
			.transpose()?
			.unwrap_or_default(),
		..Reader::default()
	};
	let mut latest = news(&store, &req, ws, task, reader.cursor.step).await?;
	if !streams {
		return Ok(transport::response(Reply::json(latest.messages)?));
	}
	Ok(stream(async_stream::stream! {
		loop {
			let Ok(text) = reader.tell(&latest) else { return };
			yield Ok(Frame::data(if text.is_empty() {
				Bytes::from_static(b": current\n\n")
			} else {
				Bytes::from(text)
			}));
			tokio::time::sleep(Duration::from_secs(1)).await;
			let after = reader.cursor.step;
			let Ok(current) = Box::pin(news(&store, &req, ws, task, after)).await else { break };
			latest = current;
		}
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn found(steps: &[u128]) -> News {
		News {
			messages: Vec::new(),
			steps: steps
				.iter()
				.map(|id| (Uuid::from_u128(*id), json!({"step": *id as u64})))
				.collect(),
			rows: Vec::new(),
			state: Some(State {
				event: json!({"status": "active"}),
				seen_as: format!("{}", steps.len() / 3),
			}),
		}
	}

	#[test]
	fn a_reader_gets_each_step_once_even_if_it_was_recorded_late() {
		let mut reader = Reader::default();
		let first = reader.tell(&found(&[10, 12])).unwrap();
		assert_eq!(first.matches("event: activity").count(), 2);
		assert_eq!(first.matches("event: state").count(), 1);
		let last = Uuid::from_u128(12);
		assert!(first.contains(&format!("id: -.{last}\nevent: state")));
		assert_eq!(reader.tell(&found(&[10, 12])).unwrap(), "");
		let late = reader.tell(&found(&[10, 11, 12])).unwrap();
		assert!(late.contains(r#"data: {"step":11}"#));
		assert_eq!(late.matches("event: activity").count(), 1);
		// The cursor stays at the newest one.
		assert!(late.contains(&format!("id: -.{last}\n")));
	}

	#[test]
	fn a_row_is_told_again_only_when_it_changed() {
		let with = |released: bool| News {
			rows: vec![row("claim", 7, &json!({"id": 7, "released": released})).unwrap()],
			..found(&[])
		};
		let mut reader = Reader::default();
		let first = reader.tell(&with(false)).unwrap();
		assert!(first.contains("event: claim\ndata: {\"id\":7,\"released\":false}\n\n"));
		assert_eq!(reader.tell(&with(false)).unwrap(), "");
		let changed = reader.tell(&with(true)).unwrap();
		assert_eq!(changed.matches("event: ").count(), 1);
		assert!(changed.contains(r#""released":true"#));
	}

	#[test]
	fn a_cursor_reads_back_and_a_bare_message_is_one() {
		let message = MessageId::from(Uuid::from_u128(7));
		let cursor = Cursor {
			message: Some(message),
			step: Some(Uuid::from_u128(9)),
		};
		let read: Cursor = cursor.to_string().parse().unwrap();
		assert_eq!((read.message, read.step), (cursor.message, cursor.step));
		let bare: Cursor = message.to_string().parse().unwrap();
		assert_eq!((bare.message, bare.step), (Some(message), None));
		assert!("-.nonsense".parse::<Cursor>().is_err());
	}
}
