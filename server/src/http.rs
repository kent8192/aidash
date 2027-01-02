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

mod audit;
mod configurator;
mod definitions;
mod dependencies;
mod events;
mod images;
mod tenants;
mod transport;
mod workspaces;
use crate::{database, identity, registry, resources, tasks};
use aidash_application::{OutsideTx, ports::WorkspaceRepository};
use futures_util::future::BoxFuture;
use serde_json::json;
pub(crate) use transport::ResponseBody;
pub use transport::serve;

fn absent() -> Error {
	Error::NotFound("Workspace route".into())
}
fn denied() -> Error {
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope)
}
pub(crate) fn parts(path: &str) -> Result<Vec<String>> {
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
			// A route that changes something checks the Run again, in the transaction that does it.
			let person = store
				.read_workspace(outside, ws, |state, now| {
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

/// The parts of the API do not share one type of future. Each proves on its own that it can move
/// between threads, which keeps the compiler from proving it again wherever `dispatch` is used.
fn erased<'a>(
	answer: impl Future<Output = Result<Reply>> + Send + 'a,
) -> BoxFuture<'a, Result<Reply>> {
	Box::pin(answer)
}

pub(crate) async fn dispatch(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
) -> Result<Reply> {
	let method = req.method.as_str();
	let decoded = parts(&req.path)?;
	if let Some(reply) = crate::bootstrap::build::current()
		.extension
		.route(store, outside, req)
		.await?
	{
		return Ok(reply);
	}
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
		(_, ["auth", "gcip", ..]) => Err(absent()),
		(
			"GET",
			[
				".well-known",
				"oauth-authorization-server" | "oauth-protected-resource",
			]
			| [".well-known", "oauth-protected-resource", "mcp"]
			| ["oauth", "authorize" | "consent"],
		)
		| ("POST", ["oauth", "consent" | "token" | "revoke"])
		| ("GET", ["api", "mcp-clients"])
		| ("PATCH" | "DELETE", ["api", "mcp-clients", _]) => {
			erased(identity::mcp_oauth::handle(store, outside, req)).await
		}
		(_, ["auth", ..] | ["api", "session"]) => erased(identity::auth(store, outside, req)).await,
		(_, ["api", "previews", ..] | ["api", "executions", _, "live-preview", ..]) => {
			let by = identity::authenticate(store, outside, req).await?;
			erased(crate::preview::handle(store, outside, &by, &path, req)).await
		}
		(_, ["api", "tenants", tail @ ..]) => {
			let by = identity::authenticate(store, outside, req).await?;
			erased(tenants::handle(store, outside, &by, tail, req)).await
		}
		(_, ["api", "invitations", tail @ ..]) => {
			let by = identity::authenticate(store, outside, req).await?;
			erased(tenants::invitation(store, outside, by.person, tail, req)).await
		}
		("GET", ["api", "inbox"]) => {
			let by = identity::authenticate(store, outside, req).await?;
			let inbox = aidash_application::inbox::inbox(outside, store, store, by.person).await?;
			Reply::json(inbox)
		}
		("GET", ["api", "workspaces"]) => {
			let by = identity::authenticate(store, outside, req).await?;
			Reply::json(tenants::every_view(store, outside, by.person).await?)
		}
		("POST", ["api", "workspaces", ws, "duties", id, "webhook"]) => {
			erased(resources::webhook(
				store,
				outside,
				ws.parse()?,
				id.parse()?,
				req,
			))
			.await
		}
		(_, ["api", "workspaces", ws, tail @ ..]) => {
			let ws = ws.parse()?;
			let by = actor(store, outside, ws, tail, req).await?;
			if (by.run.is_some() || by.script.is_some())
				&& !matches!(
					(method, tail),
					("POST", ["duties"])
						| (
							"GET",
							["members"
								| "models" | "skills" | "agents"
								| "plugins" | "connections"
								| "duties" | "files" | "usage"]
						) | (
						_,
						[
							"tasks"
								| "artifacts" | "collections"
								| "scripts" | "plugin-data"
								| "memory",
							..
						]
					)
				) {
				return Err(denied());
			}
			match tail.first().copied() {
				Some("tasks" | "artifacts" | "approvals" | "usage" | "monitoring") => {
					erased(tasks::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("plugins" | "plugin-data" | "collections" | "scripts") => {
					erased(registry::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("duties" | "memory" | "files" | "uploads") => {
					erased(resources::handle(store, outside, &by, ws, tail, req)).await
				}
				Some("models" | "agents" | "skills" | "connections") => {
					erased(definitions::mirror(store, outside, &by, ws, tail, req)).await
				}
				Some("images") => {
					erased(images::handle_workspace(store, outside, &by, ws, tail, req)).await
				}
				None | Some("members" | "join") => {
					erased(workspaces::handle(store, outside, &by, ws, tail, req)).await
				}
				_ => Err(absent()),
			}
		}
		_ => Err(absent()),
	}
}

#[cfg(test)]
pub(crate) mod tests;
