//! Issue one-time Live preview tickets and recheck authority at the gateway.
use crate::{Error, Result, coordination::WorkspaceState};
use aidash_domain::preview::{
	PreviewKind, PreviewLabel, PreviewSecret, Session, TICKET_PATH, TICKET_SECONDS, Ticket,
	landing_path_is_safe, origin, refuse_shared_registrable_domain,
};
use aidash_domain::{
	Artifact, ArtifactVersionRef, ForbiddenReason, WorkspaceId,
	ids::{FileId, IdentityId},
	workspace::Access,
	workspace_files::{FileContent, WorkspaceFile},
};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The largest File version the gateway buffers for one response.
pub const MAX_PAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Whether this Deployment offers Previews at all, and where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
	pub available: bool,
	pub preview_domain: Option<String>,
}

impl Availability {
	pub fn of(domain: Option<&str>) -> Self {
		Self {
			available: domain.is_some(),
			preview_domain: domain.map(str::to_owned),
		}
	}
}

/// A random subdomain is pinned to one exact resource. A published
/// Artifact is available after its author has retired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
	Preview(PreviewKind),
	Artifact {
		workspace_id: WorkspaceId,
		version: ArtifactVersionRef,
	},
}

/// The persistent versions visible to the current Workspace member. Read
/// the rows on each view, even when the bytes have already been cached.
#[async_trait]
pub trait Files: Send {
	fn access(&self) -> Access;
	async fn file(&mut self, id: FileId, version: i32) -> Result<WorkspaceFile>;
	async fn artifact(&mut self, version: ArtifactVersionRef) -> Result<Artifact>;
}

/// A read of the versions available in a single Workspace transaction.
/// The borrow cannot outlive the membership and source checks of that read.
pub struct Published<'a> {
	state: &'a WorkspaceState,
	by: Access,
}

impl WorkspaceState {
	pub fn preview_files(&self, viewer: IdentityId) -> Result<Published<'_>> {
		Ok(Published {
			state: self,
			by: self.access(viewer)?,
		})
	}
}

#[async_trait]
impl Files for Published<'_> {
	fn access(&self) -> Access {
		self.by
	}

	async fn file(&mut self, id: FileId, version: i32) -> Result<WorkspaceFile> {
		Ok(self
			.state
			.file_version(self.by.identity_id(), id, version)?
			.file
			.clone())
	}

	async fn artifact(&mut self, version: ArtifactVersionRef) -> Result<Artifact> {
		let workspace = self.by.workspace_id();
		self.state
			.tasks
			.values()
			.filter(|state| {
				state.task.workspace_id == workspace && !state.withdrawn.contains(&version)
			})
			.find_map(|state| {
				state.artifacts.iter().find(|artifact| {
					artifact.task_id == state.task.id
						&& artifact.workspace_id == workspace
						&& artifact.reference() == version
				})
			})
			.cloned()
			.ok_or_else(|| Error::NotFound("Artifact".into()))
	}
}

impl Target {
	/// Resolve before issuing a ticket and on every file request. The
	/// returned digest is the only object the gateway may download.
	pub async fn content(&self, files: &mut dyn Files) -> Result<FileContent> {
		let by = files.access();
		let content = match self {
			Self::Preview(
				kind @ PreviewKind::File {
					workspace_id,
					file_id,
					version,
				},
			) if *version > 0 => {
				by.within(*workspace_id)?;
				let file = files.file(*file_id, *version).await?;
				kind.admit_file(&file, by)?;
				file.content
			}
			Self::Artifact {
				workspace_id,
				version,
			} if version.version > 0 => {
				by.within(*workspace_id)?;
				let artifact = files.artifact(*version).await?;
				by.within(artifact.workspace_id)?;
				if artifact.reference() != *version {
					return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
				}
				FileContent {
					sha256: artifact.sha256,
					size_bytes: artifact.size_bytes,
					media_type: artifact.media_type,
				}
			}
			_ => return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible)),
		};
		if !(0..=MAX_PAGE_BYTES as i64).contains(&content.size_bytes) {
			return Err(Error::Refused("preview_size_limit".into()));
		}
		Ok(content)
	}
}

/// A persisted Preview: one random subdomain per viewable thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
	pub id: Uuid,
	pub label: PreviewLabel,
	pub kind: Target,
}

/// Only the ticket digest is persisted alongside the viewer and expiration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketIssue {
	pub preview_id: Uuid,
	pub credential_id: Uuid,
	pub digest: String,
	pub ticket: Ticket,
}

/// A session is bound to the origin's pinned resource and the viewer
/// whose dashboard requested it. Store it atomically with ticket consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewingSession {
	pub id: Uuid,
	pub preview: Preview,
	pub credential_id: Uuid,
	pub session: Session,
	pub frame_ancestor: String,
}

impl TicketIssue {
	/// Supply the preview resolved from the request's host, and recheck
	/// membership and the dashboard credential in the same transaction.
	pub fn exchange(
		&mut self,
		preview: Preview,
		secret: &PreviewSecret,
		by: Access,
		credential_id: Uuid,
		dashboard_origin: &str,
		now: DateTime<Utc>,
	) -> Result<ViewingSession> {
		use subtle::ConstantTimeEq;
		if self.preview_id != preview.id
			|| self.credential_id != credential_id
			|| !bool::from(self.digest.as_bytes().ct_eq(secret.digest().as_bytes()))
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		let session = self.ticket.accept(now, by, &origin(dashboard_origin)?)?;
		Ok(ViewingSession {
			id: Uuid::new_v4(),
			preview,
			credential_id,
			session,
			frame_ancestor: self.ticket.origin.clone(),
		})
	}
}

/// What the dashboard opens: the Preview's ticket URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issued {
	pub url: String,
	pub expires_at: DateTime<Utc>,
}

/// The authority and persistence the ticket use case needs.
#[async_trait]
pub trait Scope: Files {
	/// `None` means this Deployment offers no Previews.
	fn preview_domain(&self) -> Option<&str>;
	fn public_port(&self) -> Option<u16>;
	/// The dashboard origin that requested this ticket.
	fn origin(&self) -> &str;

	fn credential_id(&self) -> Uuid;
	/// Check membership and target liveness in the transaction that stores
	/// the ticket. The gateway exchanges it once using [`Ticket::accept`].
	async fn ticket(&mut self, ticket: TicketIssue) -> Result<()>;
	/// Resolve an authorized resource to its pinned random origin.
	async fn preview(&mut self, kind: &Target) -> Result<Preview>;
	/// The screen of one open Browser Handover (ADR 0163), for the person the
	/// request asks and only while it is unanswered and before its deadline.
	/// `port` is the Pod port the gateway forwards it to.
	/// `pod_host` is the Pod's address as the Runner just reported it; the
	/// adapter records it with the screen for the gateway.
	async fn handover_screen(
		&mut self,
		request: Uuid,
		port: u16,
		pod_host: &str,
	) -> Result<HandoverScreen>;
}

/// A Browser Handover's Preview and the page its ticket exchange lands on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoverScreen {
	pub preview: Preview,
	/// An absolute path on the Preview's own origin.
	pub landing: String,
}

/// A Preview response for one URL path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
	pub workspace_id: WorkspaceId,
	pub session: Uuid,
	pub frame_ancestor: String,
	pub media_type: String,
	pub content_disposition: Option<String>,
	pub bytes: Vec<u8>,
}

/// Verify the session against fresh membership and bind the response to
/// the exact digest and length. Call this after fetching the bounded bytes.
pub async fn file_page(
	files: &mut dyn Files,
	view: &ViewingSession,
	bytes: Vec<u8>,
	now: DateTime<Utc>,
) -> Result<Page> {
	use sha2::{Digest as _, Sha256};
	let access = files.access();
	view.session.accept(now, access)?;
	let content = view.preview.kind.content(files).await?;
	let digest = content
		.sha256
		.strip_prefix("sha256:")
		.unwrap_or(&content.sha256);
	if bytes.len() as i64 != content.size_bytes || format!("{:x}", Sha256::digest(&bytes)) != digest
	{
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(Page {
		workspace_id: access.workspace_id(),
		session: view.id,
		frame_ancestor: origin(&view.frame_ancestor)?,
		media_type: content.media_type,
		content_disposition: None,
		bytes,
	})
}

/// The ticket the gateway exchanges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
	pub cookie: PreviewSecret,
	pub max_age: i64,
}

/// A Live preview the gateway proxies to: its Pod, which never reaches the
/// browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
	pub preview_id: Uuid,
	pub workspace_id: WorkspaceId,
	pub session: Uuid,
	pub frame_ancestor: String,
	/// `<pod address>:<declared port>`; only the gateway reaches it.
	pub upstream: String,
	/// For a Browser Handover screen, the token the Pod's screen router must be asked
	/// for; the gateway refuses requests naming any other (ADR 0163). `None` for a
	/// Live preview.
	pub screen_token: Option<String>,
}

/// The gateway's authority: exchange a ticket once, then recheck every request.
#[async_trait]
pub trait Authority: Send + Sync {
	async fn exchange(&self, host: &str, ticket: &str) -> Result<Exchange>;
	async fn view(&self, host: &str, cookie: &str, path: &str) -> Result<Page>;
	/// A Live preview request: recheck authority, refresh the idle timer only
	/// when `activity` is true, and return where to proxy it. A silent socket
	/// probes authority without extending the idle deadline.
	/// It stops the preview when authority is gone.
	async fn live(&self, host: &str, cookie: &str, activity: bool) -> Result<Option<Proxy>>;
	/// Adds the bytes actually sent to the viewing session's record.
	async fn served(&self, workspace_id: WorkspaceId, session: Uuid, bytes: u64) -> Result<()>;
}

/// Issue a one-time ticket for one exact version, after rechecking it.
pub async fn issue_file(scope: &mut dyn Scope, file_id: FileId, version: i32) -> Result<Issued> {
	let target = Target::Preview(PreviewKind::File {
		workspace_id: scope.access().workspace_id(),
		file_id,
		version,
	});
	target.content(scope).await?;
	issue(scope, target).await
}

pub async fn issue_artifact(scope: &mut dyn Scope, version: ArtifactVersionRef) -> Result<Issued> {
	let target = Target::Artifact {
		workspace_id: scope.access().workspace_id(),
		version,
	};
	target.content(scope).await?;
	issue(scope, target).await
}

/// Issue a one-time ticket under the current Run's read authority.
pub async fn issue_live(scope: &mut dyn Scope, live_preview_id: Uuid) -> Result<Issued> {
	let target = Target::Preview(PreviewKind::Live {
		workspace_id: scope.access().workspace_id(),
		live_preview_id,
	});
	issue(scope, target).await
}

async fn issue(scope: &mut dyn Scope, target: Target) -> Result<Issued> {
	// Resolve before checking deployment configuration so an invisible
	// resource reports the same error in every profile.
	let preview = scope.preview(&target).await?;
	if preview.kind != target {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	issue_ticket(scope, preview, None).await
}

/// Issue a one-time ticket for the screen of a Browser Handover. The ticket
/// opens the Agent Browser's screen only for the person the request asks.
pub async fn issue_handover(
	scope: &mut dyn Scope,
	request: Uuid,
	port: u16,
	pod_host: &str,
) -> Result<Issued> {
	let screen = scope.handover_screen(request, port, pod_host).await?;
	let target = Target::Preview(PreviewKind::Handover {
		workspace_id: scope.access().workspace_id(),
		request_id: request,
	});
	if screen.preview.kind != target || !landing_path_is_safe(&screen.landing) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	issue_ticket(scope, screen.preview, Some(&screen.landing)).await
}

/// The URL a ticket opens: the exchange path, the secret and, optionally, the
/// path the exchange lands on.
pub fn ticket_url(
	host: &str,
	port: Option<u16>,
	secret: &PreviewSecret,
	landing: Option<&str>,
) -> String {
	let port = port.map(|port| format!(":{port}")).unwrap_or_default();
	let mut url = format!("https://{host}{port}{TICKET_PATH}?t={}", secret.expose());
	if let Some(landing) = landing {
		let next: String = url::form_urlencoded::byte_serialize(landing.as_bytes()).collect();
		url.push_str(&format!("&next={next}"));
	}
	url
}

async fn issue_ticket(
	scope: &mut dyn Scope,
	preview: Preview,
	landing: Option<&str>,
) -> Result<Issued> {
	let origin = origin(scope.origin())?;
	let domain = scope
		.preview_domain()
		.ok_or_else(|| Error::Conflict("PREVIEW_UNAVAILABLE".into()))?;
	refuse_shared_registrable_domain(domain, &origin)?;
	let host = preview.label.host(domain);
	let secret = PreviewSecret::generate()?;
	let expires_at = Utc::now() + TimeDelta::seconds(TICKET_SECONDS);
	scope
		.ticket(TicketIssue {
			preview_id: preview.id,
			credential_id: scope.credential_id(),
			digest: secret.digest(),
			ticket: Ticket {
				viewer: scope.access().into(),
				expires_at,
				origin,
				used_at: None,
			},
		})
		.await?;
	Ok(Issued {
		url: ticket_url(&host, scope.public_port(), &secret, landing),
		expires_at,
	})
}

pub mod live;

#[cfg(test)]
mod tests;
