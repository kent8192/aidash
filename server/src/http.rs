//! Shared request and reply types for the Workspace API.
use crate::{Error, Result, Store};
use aidash_domain::{RunAuthority, WorkspaceId, ids::IdentityId};
use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::Value;

pub struct Request {
	pub method: String,
	pub path: String,
	pub headers: HeaderMap,
	pub body: Bytes,
	pub query: std::collections::HashMap<String, String>,
}
impl Request {
	pub fn json(&self) -> Result<Value> {
		if self.body.is_empty() {
			return Ok(serde_json::json!({}));
		}
		Ok(serde_json::from_slice(&self.body)?)
	}
	pub fn header(&self, name: &str) -> Option<&str> {
		self.headers.get(name)?.to_str().ok()
	}
}
pub struct Actor {
	pub person: IdentityId,
	pub subject: String,
	pub email: Option<String>,
	pub run: Option<RunAuthority>,
	pub script: Option<uuid::Uuid>,
}
pub struct Reply {
	pub status: StatusCode,
	pub headers: HeaderMap,
	pub body: Bytes,
}
impl Reply {
	pub fn json(value: impl serde::Serialize) -> Result<Self> {
		let mut r = Self::empty(StatusCode::OK);
		r.body = serde_json::to_vec(&value)?.into();
		r.headers.insert(
			"content-type",
			http::HeaderValue::from_static("application/json"),
		);
		Ok(r)
	}
	pub fn empty(status: StatusCode) -> Self {
		Self {
			status,
			headers: HeaderMap::new(),
			body: Bytes::new(),
		}
	}
}

mod definitions;
mod events;
mod transport;
mod workspaces;
use crate::{database, identity, registry, resources, tasks};
use aidash_application::{OutsideTx, ports::WorkspaceRepository};
use serde_json::json;
pub use transport::serve;

fn absent() -> Error {
	Error::NotFound("Workspace route".into())
}
fn denied() -> Error {
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope)
}
fn parts(path: &str) -> Result<Vec<String>> {
	path.trim_start_matches('/')
		.split('/')
		.map(|part| {
			let part = percent_encoding::percent_decode_str(part)
				.decode_utf8()
				.map_err(|_| absent())?;
			if matches!(part.as_ref(), "" | "." | "..") || part.contains(['/', '\\', '\0']) {
				return Err(absent());
			}
			Ok(part.into_owned())
		})
		.collect()
}
async fn actor(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	tail: &[&str],
	req: &Request,
) -> Result<Actor> {
	let token = req
		.header("authorization")
		.or_else(|| req.header("proxy-authorization"))
		.and_then(|h| h.strip_prefix("Bearer "));
	let (person, run, script) = match token {
		Some(value) if value.starts_with("script.") => {
			let (person, run, id) =
				registry::sdk_identity(store, outside, ws, value, &req.method, tail).await?;
			(person, run, Some(id))
		}
		Some(value) if value.starts_with("run.v1.") => {
			let auth = crate::egress::authenticate(store, outside, value).await?;
			if auth.workspace_id != ws {
				return Err(denied());
			}
			let person = store
				.transact(outside, ws, |state, now| {
					state.participant(auth, now)?;
					Ok(state.task(auth.task_id)?.task.requester_identity_id)
				})
				.await?;
			(person, Some(auth), None)
		}
		_ => return identity::authenticate(store, outside, req).await,
	};
	Ok(Actor {
		person,
		run,
		script,
		subject: String::new(),
		email: None,
	})
}

pub(crate) async fn dispatch(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
) -> Result<Reply> {
	let method = req.method.as_str();
	let decoded = parts(&req.path)?;
	let path = decoded.iter().map(String::as_str).collect::<Vec<_>>();
	match (method, path.as_slice()) {
		("GET", ["health"]) => Reply::json(json!({"status":"ok"})),
		("GET", ["api", "scaling", "worker-demand"]) => {
			if let Ok(expected) = std::env::var("AIDASH_SCALING_TOKEN") {
				let token = req
					.header("authorization")
					.and_then(|v| v.strip_prefix("Bearer "))
					.ok_or(Error::Unauthorized)?;
				if expected.is_empty()
					|| !aidash_application::egress::credentials_match(&expected, token)
				{
					return Err(Error::Unauthorized);
				}
			}
			Reply::json(store.worker_demand(outside).await?)
		}
		(_, ["auth", "gcip", ..]) => extension(store, outside, req).await,
		(_, ["auth", ..] | ["api", "session"]) => identity::auth(store, outside, req).await,
		(_, ["api", "previews", ..] | ["api", "executions", _, "live-preview", ..]) => {
			let by = identity::authenticate(store, outside, req).await?;
			crate::preview::handle(store, outside, &by, &path, req).await
		}
		(_, ["api", "workspaces"] | ["api", "invitations", _, "accept"]) => {
			let by = identity::authenticate(store, outside, req).await?;
			workspaces::directory(store, outside, &by, &path, req).await
		}
		("POST", ["api", "workspaces", ws, "duties", id, "webhook"]) => {
			resources::webhook(store, outside, ws.parse()?, id.parse()?, req).await
		}
		(_, ["api", "workspaces", ws, tail @ ..]) => {
			let ws = ws.parse()?;
			let by = actor(store, outside, ws, tail, req).await?;
			if (by.run.is_some() || by.script.is_some())
				&& !matches!(
					(method, tail),
					("POST", ["duties"] | ["plugins"] | ["plugins", _, "test"])
						| ("GET", ["plugins"])
						| ("GET", ["members" | "agents" | "duties" | "files" | "usage"])
						| (
							_,
							[
								"tasks"
									| "artifacts" | "collections"
									| "scripts" | "plugin-data" | "memory",
								..
							]
						)
				) {
				return Err(denied());
			}
			match tail.first().copied() {
				Some("connections" | "plan-connections" | "secrets") => {
					Box::pin(identity::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("tasks" | "artifacts" | "approvals" | "usage") => {
					Box::pin(tasks::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("plugins" | "plugin-data" | "collections" | "scripts") => {
					Box::pin(registry::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("duties" | "memory" | "files" | "uploads") => {
					Box::pin(resources::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("models" | "agents" | "skills") => {
					definitions::handle(store, outside, &by, ws, tail, req).await
				}
				None | Some("members" | "invitations" | "transfer-ownership") => {
					workspaces::handle(store, outside, &by, ws, tail, req).await
				}
				_ => extension(store, outside, req).await,
			}
		}
		_ => extension(store, outside, req).await,
	}
}
async fn extension(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	crate::bootstrap::build::current()
		.extension
		.route(store, outside, req)
		.await?
		.ok_or_else(absent)
}
