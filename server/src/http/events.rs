//! A cursor addresses the same durable Message history on reconnect.
//! Recheck the browser session and membership before every delivery.
use super::*;
use aidash_domain::{Message, TaskId};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use std::{convert::Infallible, time::Duration};

async fn history(
	store: &Store,
	req: &Request,
	ws: WorkspaceId,
	task: Option<TaskId>,
) -> Result<Vec<Message>> {
	database::run_owner(database::run_root(async |outside| {
		let by = identity::authenticate(store, outside, req).await?;
		Ok(store
			.transact(outside, ws, |state, _| {
				state.access(by.person)?;
				let mut messages = if let Some(id) = task {
					state.task(id)?.messages.clone()
				} else {
					state
						.tasks
						.values()
						.flat_map(|t| t.messages.iter().cloned())
						.collect()
				};
				messages.sort_by_key(|m| (m.created_at, m.id));
				Ok(messages)
			})
			.await?)
	}))
	.await
}
pub(super) async fn respond(store: Store, req: Request) -> Result<transport::ResponseBody> {
	let decoded = parts(&req.path)?;
	let mut path = decoded.iter().map(String::as_str).collect::<Vec<_>>();
	let mut stream = path.last() == Some(&"stream");
	if stream {
		path.pop();
	}
	stream |= req
		.header("accept")
		.is_some_and(|a| a.contains("text/event-stream"));
	let (ws, task) = match path.as_slice() {
		["api", "workspaces", ws, "tasks", id, "events"] => (ws.parse()?, Some(id.parse()?)),
		["api", "workspaces", ws, "events"] => (ws.parse()?, None),
		_ => return Err(absent()),
	};
	let mut messages = history(&store, &req, ws, task).await?;
	if !stream {
		let mut result = hyper::Response::new(
			http_body_util::Full::new(Bytes::from(serde_json::to_vec(&messages)?)).boxed_unsync(),
		);
		result.headers_mut().insert(
			"content-type",
			http::HeaderValue::from_static("application/json"),
		);
		result
			.headers_mut()
			.insert("cache-control", http::HeaderValue::from_static("no-store"));
		return Ok(result);
	}
	let mut cursor = req
		.header("last-event-id")
		.map(str::parse::<aidash_domain::ids::MessageId>)
		.transpose()?;
	let frames = async_stream::stream! {
		loop{
			let start=cursor.and_then(|id|messages.iter().position(|m|m.id==id)).map_or(0,|idx|idx+1);
			if start==messages.len(){
				yield Ok::<_,Infallible>(Frame::data(Bytes::from_static(b": current\n\n")));
			} else {
				let mut batch=String::new();
				for m in &messages[start..]{
					use std::fmt::Write;
					let Ok(body)=serde_json::to_string(m) else{return};
					let _=write!(batch,"id: {}\nevent: message\ndata: {}\n\n",m.id,body);
					cursor=Some(m.id);
				}
				yield Ok(Frame::data(Bytes::from(batch)));
			}
			tokio::time::sleep(Duration::from_secs(1)).await;
			let Ok(current)=Box::pin(history(&store,&req,ws,task)).await else{break};
			messages=current;
		}
	};
	let mut result = hyper::Response::new(StreamBody::new(frames).boxed_unsync());
	result.headers_mut().insert(
		"content-type",
		http::HeaderValue::from_static("text/event-stream"),
	);
	result
		.headers_mut()
		.insert("cache-control", http::HeaderValue::from_static("no-store"));
	Ok(result)
}
