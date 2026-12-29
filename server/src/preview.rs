//! The dashboard issues a short-lived handoff. Only the gateway exchanges it
//! for a host-only cookie, and every request rechecks the original credential.
mod gateway;
mod live;
mod remote;
mod tickets;
mod upload;
use crate::{
	Error, Result, Store,
	database::{self, scope::DatabaseScope},
	http::{Actor, Reply, Request},
	models::{Identities, OidcExchanges},
};
use aidash_application::{
	self as app, OutsideTx,
	coordination::WorkspaceState,
	ports::WorkspaceRepository,
	preview::{self as api, Target},
	workspaces::WorkspaceDirectory,
};
use aidash_domain::{
	ArtifactVersionRef, ForbiddenReason, RunAuthority, RunId, WorkspaceId,
	ids::{FileId, IdentityId},
	preview::{self, PreviewKind, PreviewLabel, PreviewSecret},
};
use chrono::{DateTime, Utc};
pub(crate) use live::{start, status};
use reinhardt::db::orm::{AtomicTransaction as Tx, Model};
pub(crate) use remote::{authority, register};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, sync::Arc};
use tokio::sync::watch;
use uuid::Uuid;

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::NotVisible)
}
fn expired() -> Error {
	Error::Conflict("PREVIEW_EXPIRED".into())
}

struct Gateway {
	store: Store,
	domain: String,
	port: Option<u16>,
}

fn port(key: &str, default: u16) -> Result<u16> {
	match env::var(key) {
		Ok(value) => value
			.parse()
			.ok()
			.filter(|p| *p > 0)
			.ok_or_else(|| Error::Invalid(format!("Invalid {key}"))),
		Err(_) => Ok(default),
	}
}

fn domain() -> Result<Option<String>> {
	let Some(raw) = env::var("AIDASH_PREVIEW_DOMAIN")
		.ok()
		.filter(|s| !s.is_empty())
	else {
		return Ok(None);
	};
	let name = preview::preview_domain(&raw)?;
	if let Ok(origin) = env::var("AIDASH_OIDC_PUBLIC_ORIGIN") {
		preview::refuse_shared_registrable_domain(&name, &origin)?;
	}
	Ok(Some(name))
}
impl Gateway {
	fn configured(store: Store) -> Result<Self> {
		let domain = domain()?.ok_or_else(|| Error::Conflict("PREVIEW_UNAVAILABLE".into()))?;
		let public = port("AIDASH_PREVIEW_PUBLIC_PORT", 443)?;
		Ok(Self {
			store,
			domain,
			port: (public != 443).then_some(public),
		})
	}
}
pub(crate) async fn serve(url: &str, stop: watch::Receiver<bool>) -> Result<()> {
	let pool = database::runtime::connect_preview(url).await?;
	let remote = remote::Remote {
		store: Store::new(pool, crate::bootstrap::blobs()?),
		issuer: remote::issuer()?,
	};
	listen(Arc::new(remote), stop).await
}
pub(crate) async fn serve_with(store: Store, stop: watch::Receiver<bool>) -> Result<()> {
	listen(Arc::new(Gateway::configured(store)?), stop).await
}
async fn listen(gateway: Arc<dyn api::Authority>, stop: watch::Receiver<bool>) -> Result<()> {
	live::pod_port()?;
	let addr = env::var("AIDASH_PREVIEW_LISTEN").unwrap_or_else(|_| "0.0.0.0:8960".into());
	let listener = tokio::net::TcpListener::bind(addr).await?;
	Ok(aidash_integrations::preview::serve(listener, gateway, stop).await?)
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Pin {
	File { file_id: FileId, version: i32 },
	Artifact(ArtifactVersionRef),
	Live(Uuid),
}
impl Pin {
	fn target(self, workspace_id: WorkspaceId) -> Target {
		match self {
			Self::File { file_id, version } => Target::Preview(PreviewKind::File {
				workspace_id,
				file_id,
				version,
			}),
			Self::Artifact(version) => Target::Artifact {
				workspace_id,
				version,
			},
			Self::Live(live_preview_id) => Target::Preview(PreviewKind::Live {
				workspace_id,
				live_preview_id,
			}),
		}
	}
	async fn admit(
		self,
		state: &WorkspaceState,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let mut files = state.preview_files(person)?;
		if let Self::Live(id) = self {
			let (_, preview) = live::by_id(state, id, now)?.ok_or_else(denied)?;
			if !preview.admits(now) {
				return Err(expired());
			}
		} else {
			self.target(state.workspace.id).content(&mut files).await?;
		}
		Ok(())
	}
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if by.run.is_some() || by.script.is_some() {
		return Err(denied());
	}
	let ticket = match (req.method.as_str(), path) {
		("GET", ["api", "previews", "availability"]) => {
			return Reply::json(api::Availability::of(domain()?.as_deref()));
		}
		("GET", ["api", "executions", run, "live-preview"]) => {
			return live::management(store, outside, by.person, run.parse()?, false).await;
		}
		("POST", ["api", "executions", run, "live-preview", "stop"]) => {
			return live::management(store, outside, by.person, run.parse()?, true).await;
		}
		("POST", ["api", "previews", "live-tickets"]) => {
			let id = serde_json::from_value(req.json()?["live_preview_id"].clone())?;
			let mut found = None;
			for (workspace, _) in store.identity_workspaces(outside, by.person).await? {
				if store
					.transact(outside, workspace.id, |state, now| {
						state.access(by.person)?;
						Ok(live::by_id(state, id, now)?.is_some())
					})
					.await?
				{
					found = Some(workspace.id);
					break;
				}
			}
			(found.ok_or_else(denied)?, Pin::Live(id))
		}
		("POST", ["api", "previews", "file-tickets"]) => {
			#[derive(Deserialize)]
			struct Input {
				workspace_id: WorkspaceId,
				file_id: FileId,
				version: i32,
			}
			let Input {
				workspace_id,
				file_id,
				version,
			} = serde_json::from_value(req.json()?)?;
			(workspace_id, Pin::File { file_id, version })
		}
		("POST", ["api", "previews", "artifact-tickets"]) => {
			#[derive(Deserialize)]
			struct Input {
				workspace_id: WorkspaceId,
				#[serde(flatten)]
				version: ArtifactVersionRef,
			}
			let Input {
				workspace_id,
				version,
			} = serde_json::from_value(req.json()?)?;
			(workspace_id, Pin::Artifact(version))
		}
		_ => return Err(Error::NotFound("Preview".into())),
	};
	let token = req
		.header("authorization")
		.and_then(|h| h.strip_prefix("Bearer "))
		.or_else(|| {
			req.header("cookie")?
				.split(';')
				.find_map(|part| part.trim().strip_prefix("aidash-session="))
		})
		.ok_or(Error::Unauthorized)?;
	let gateway = Gateway::configured(store.clone())?;
	let issued = gateway
		.issue(outside, by.person, token, ticket.0, ticket.1)
		.await?;
	let mut reply = Reply::json(issued)?;
	reply
		.headers
		.insert("cache-control", http::HeaderValue::from_static("no-store"));
	Ok(reply)
}

#[cfg(test)]
mod tests;
