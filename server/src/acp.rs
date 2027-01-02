//! External Agents behind ACP (ADR 0291): the internal API that the Pod of a job talks to, the
//! accounts that people sign in to, and the money side of the model gateway.
//!
//! A Pod holds one token for one operation. What it may do is read from the Run, or from the
//! sign-in, on every call.
use crate::database::admission::{HttpMemoryPermit, HttpMemoryRefusal, acquire_http_memory};
use crate::{
	Store,
	database::{self, provider_io::try_isolated_root},
	http::ResponseBody,
	registry::Runner,
	store::tenants,
};
use aidash_application::{
	self as app, OutsideTx, coordination::WorkspaceState, ports::WorkspaceRepository,
};
use aidash_domain::{
	RunAuthority, TenantId, WorkspaceId,
	external_agent::{ExternalAgentAuthMode, Harness},
	ids::{AttemptId, OperationId},
};
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use http::{
	HeaderValue, StatusCode,
	header::{CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
	request::Parts,
};
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Body, Frame};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll, ready},
	time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use uuid::Uuid;

mod accounts;
mod archives;
mod gateway;
mod jobs;
mod manifest;
pub(crate) mod profiles;
#[cfg(test)]
mod required_checks_tests;
#[cfg(test)]
mod tests;
mod tokens;

pub(crate) use archives::purge;
pub(crate) use gateway::authority;
pub(crate) use jobs::{cancel_turn, take_turn};

/// A digest in what this module keeps as JSON, written as it is everywhere else.
mod digest_text {
	use aidash_domain::capabilities::Digest;
	use serde::{Deserialize, Deserializer, Serializer, de::Error};

	pub(super) fn serialize<S: Serializer>(digest: &Digest, to: S) -> Result<S::Ok, S::Error> {
		to.collect_str(digest)
	}

	pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Digest, D::Error> {
		String::deserialize(from)?.parse().map_err(D::Error::custom)
	}
}

/// Where the routes of this module begin.
pub(crate) const ROUTES: &str = "/internal/acp/v1/";
/// A tool call can carry a file of 64 MiB in Base64.
const TOOL_BYTES: usize = 90 << 20;
const RECORD_BYTES: usize = 5 << 20;
const SMALL_BYTES: usize = 1 << 20;
/// How long one archive may take to arrive.
const UPLOAD_TIME: Duration = Duration::from_secs(600);
const BODY_TIME: Duration = Duration::from_secs(90);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The body of a request, as the network or a test gives it.
pub(crate) trait Upload:
	Body<Data = Bytes, Error: Into<BoxError>> + Send + Unpin + 'static
{
}
impl<T> Upload for T where T: Body<Data = Bytes, Error: Into<BoxError>> + Send + Unpin + 'static {}

/// Reads a body as a file that has at most `left` more bytes.
struct BodyReader<B> {
	body: B,
	chunk: Bytes,
	left: u64,
}

impl<B> BodyReader<B> {
	fn new(body: B, limit: u64) -> Self {
		Self {
			body,
			chunk: Bytes::new(),
			left: limit,
		}
	}
}

impl<B: Upload> AsyncRead for BodyReader<B> {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buffer: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		while self.chunk.is_empty() {
			let Some(frame) = ready!(Pin::new(&mut self.body).poll_frame(cx)) else {
				return Poll::Ready(Ok(()));
			};
			let Ok(chunk) = frame.map_err(io::Error::other)?.into_data() else {
				continue;
			};
			self.left = self
				.left
				.checked_sub(chunk.len() as u64)
				.ok_or_else(|| io::Error::other("The archive is too large"))?;
			self.chunk = chunk;
		}
		let count = self.chunk.len().min(buffer.remaining());
		buffer.put_slice(&self.chunk.split_to(count));
		Poll::Ready(Ok(()))
	}
}

fn unreadable(error: impl std::fmt::Display) -> app::Error {
	app::Error::Invalid(format!("The archive did not arrive: {error}"))
}

fn no_route() -> crate::Error {
	crate::Error::NotFound("External Agent route".into())
}

fn reply(status: StatusCode, value: &Value) -> ResponseBody {
	let mut response =
		http::Response::new(Full::new(Bytes::from(value.to_string())).boxed_unsync());
	*response.status_mut() = status;
	response
		.headers_mut()
		.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
	response
}

fn nothing() -> ResponseBody {
	let mut response = http::Response::new(Full::new(Bytes::new()).boxed_unsync());
	*response.status_mut() = StatusCode::NO_CONTENT;
	response
}

/// The Pod repeats what failed on this side, and gives up on what was refused.
fn refusal(error: crate::Error) -> ResponseBody {
	if !matches!(error, crate::Error::Unauthorized) && !error.is_forbidden() {
		tracing::warn!(%error, "An External Agent request failed");
	}
	let answer = error.http_response();
	let mut response = http::Response::new(Full::new(answer.body).boxed_unsync());
	*response.status_mut() = answer.status;
	*response.headers_mut() = answer.headers;
	if answer.status.is_server_error() {
		response
			.headers_mut()
			.insert(RETRY_AFTER, HeaderValue::from_static("2"));
	}
	response
}

/// Finish `work` even if the client goes away meanwhile: it repeats the request and finds the
/// result.
async fn detached<T: Send + 'static>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> BoxFuture<'a, app::Result<T>> + Send + 'static,
) -> app::Result<T> {
	tokio::spawn(try_isolated_root(work))
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))?
		.map_err(|_| app::Error::Unavailable("The server is stopping".into()))?
}

/// Only authenticated ACP routes buffer more than the ordinary HTTP limit of 16 MiB.
/// Wait before reading any of the body and outside all database transactions.
async fn reserve_memory(
	store: &Store,
	tenant: TenantId,
	cost: u64,
	reason: &'static str,
) -> app::Result<HttpMemoryPermit> {
	acquire_http_memory(
		store.admission.http_memory(),
		store.admission.memory(),
		&tenant.to_string(),
		cost,
		Duration::from_secs(5),
		reason,
	)
	.await
	.map_err(|error| match error {
		HttpMemoryRefusal::Refused(reason) => reason.into(),
		HttpMemoryRefusal::TimedOut => app::Error::Unavailable("Server memory budget busy".into()),
	})
}

async fn read_tool_body<T: DeserializeOwned>(
	store: &Store,
	tenant: TenantId,
	body: impl Upload,
) -> app::Result<(T, HttpMemoryPermit)> {
	// Received chunks may coexist with the contiguous buffer.
	let bytes = body
		.size_hint()
		.upper()
		.unwrap_or(u64::MAX)
		.min(TOOL_BYTES as u64);
	let permit = reserve_memory(store, tenant, 2 * bytes, "acp_large_body").await?;
	Ok((read_json(body, TOOL_BYTES).await?, permit))
}

async fn collect(body: impl Upload, limit: usize) -> app::Result<Bytes> {
	let invalid = || app::Error::Invalid("invalid or oversized request body".into());
	Ok(
		tokio::time::timeout(BODY_TIME, Limited::new(body, limit).collect())
			.await
			.map_err(|_| app::Error::Unavailable("The request took too long".into()))?
			.map_err(|_| invalid())?
			.to_bytes(),
	)
}

async fn read_json<T: DeserializeOwned>(body: impl Upload, limit: usize) -> app::Result<T> {
	Ok(serde_json::from_slice(&collect(body, limit).await?)?)
}

/// Answer one request of a Pod or of the gateway. The body is still on its way.
pub(crate) async fn respond(store: Store, head: &Parts, body: impl Upload) -> ResponseBody {
	Box::pin(route(store, head, body))
		.await
		.unwrap_or_else(refusal)
}

async fn route(store: Store, head: &Parts, body: impl Upload) -> crate::Result<ResponseBody> {
	let path = head.uri.path();
	let parts: Vec<_> = path
		.strip_prefix(ROUTES)
		.ok_or_else(no_route)?
		.split('/')
		.collect();
	let [kind, operation, tail @ ..] = parts.as_slice() else {
		return Err(no_route());
	};
	let operation: OperationId = operation.parse().map_err(|_| no_route())?;
	let method = head.method.as_str();
	if *kind == "gateway" {
		return gateway::serve(store, head, operation, tail, body).await;
	}
	let token = head
		.headers
		.get("authorization")
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.strip_prefix("Bearer "))
		.ok_or(crate::Error::Unauthorized)?;
	match *kind {
		"jobs" => {
			let claims = tokens::verify_run(&store, tokens::Purpose::Control, token, operation)?;
			let adapter = head
				.headers
				.get(aidash_runner_protocol::job::ACP_ADAPTER_HEADER)
				.and_then(|value| value.to_str().ok())
				.map(str::to_owned);
			let turn = Turn {
				store,
				tenant: claims.tenant_id,
				auth: claims.authority(),
				operation,
				adapter,
			};
			Box::pin(turn.route(method, tail, body)).await
		}
		"auth-jobs" => {
			let claims = tokens::verify_sign_in(&store, token, operation)?;
			Box::pin(profiles::serve(store, claims, method, tail, body)).await
		}
		_ => Err(no_route()),
	}
}

/// The turn that a control token is for.
struct Turn {
	store: Store,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
	adapter: Option<String>,
}

impl Turn {
	async fn route(
		self,
		method: &str,
		tail: &[&str],
		body: impl Upload,
	) -> crate::Result<ResponseBody> {
		let Self {
			store,
			tenant,
			auth,
			operation,
			adapter,
		} = self;
		match (method, tail) {
			("GET", ["manifest"]) => {
				let manifest = database::run_owner(database::run_root(async |outside| {
					manifest::of(&store, outside, tenant, auth, operation, adapter.as_deref()).await
				}))
				.await?;
				match manifest {
					manifest::ManifestReply::Ok(manifest) => Ok(reply(StatusCode::OK, &manifest)),
					manifest::ManifestReply::NotIsolated { expected, got } => Ok(reply(
						StatusCode::CONFLICT,
						&json!({
							"code": aidash_runner_protocol::job::HARNESS_NOT_ISOLATED_CODE,
							"message": format!(
								"Harness adapter version is not verified for credential isolation (expected {expected}, got {})",
								got.as_deref().unwrap_or("missing")
							),
						}),
					)),
				}
			}
			("GET", ["archives", kind]) => {
				let kind = archives::Kind::parse(kind).ok_or_else(no_route)?;
				let archive = database::run_owner(database::run_root(async |outside| {
					archives::restore(&store, outside, auth, operation, kind).await
				}))
				.await?;
				Ok(archive.unwrap_or_else(nothing))
			}
			("PUT", ["archives", kind]) => {
				let kind = archives::Kind::parse(kind).ok_or_else(no_route)?;
				let saved = database::run_owner(database::run_root(async |outside| {
					archives::save(&store, outside, auth, operation, kind, body).await
				}));
				tokio::time::timeout(UPLOAD_TIME, saved)
					.await
					.map_err(|_| app::Error::Unavailable("The archive took too long".into()))??;
				Ok(nothing())
			}
			("GET", ["auth", "bundle"]) => {
				let grant = detached(move |outside| {
					Box::pin(async move {
						let turn = store
							.read_workspace(outside, auth.workspace_id, move |state, now| {
								aidash_harness::acp::turn(state, auth, operation, now)
							})
							.await?;
						if turn.agent.harness != Harness::Antigravity
							|| turn.auth_mode != ExternalAgentAuthMode::SubscriptionOAuth
						{
							return Err(app::Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						accounts::get_turn_bundle(&store, outside, tenant).await
					})
				})
				.await?;
				Ok(reply(StatusCode::OK, &json!(grant)))
			}
			("PUT", ["auth", "bundle"]) => {
				let upload: aidash_runner_protocol::job::LocalAuthBundleUpload = read_json(
					body,
					aidash_runner_protocol::job::MAX_AUTH_BUNDLE_BYTES * 2 + 4096,
				)
				.await?;
				detached(move |outside| {
					Box::pin(async move {
						let turn = store
							.read_workspace(outside, auth.workspace_id, move |state, now| {
								aidash_harness::acp::turn(state, auth, operation, now)
							})
							.await?;
						if turn.agent.harness != Harness::Antigravity
							|| turn.auth_mode != ExternalAgentAuthMode::SubscriptionOAuth
						{
							return Err(app::Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						accounts::cas_update_bundle(&store, outside, tenant, upload).await
					})
				})
				.await?;
				Ok(nothing())
			}
			("POST", ["tools"]) => {
				let (call, permit) =
					read_tool_body::<aidash_harness::acp::Call>(&store, tenant, body).await?;
				let answer = detached(move |outside| {
					Box::pin(async move {
						let _permit = permit;
						let runtime = crate::worker::host(&store)?;
						aidash_harness::acp::call_tool(
							outside, &store, &runtime, auth, operation, call,
						)
						.await
					})
				})
				.await?;
				Ok(reply(StatusCode::OK, &json!(answer)))
			}
			("POST", ["events"]) => {
				#[derive(Deserialize)]
				struct Events {
					records: Vec<aidash_harness::acp::Record>,
				}
				let Events { records } = read_json(body, RECORD_BYTES).await?;
				let interrupt = detached(move |outside| {
					Box::pin(async move {
						aidash_harness::acp::observe(outside, &store, auth, operation, records)
							.await
					})
				})
				.await?;
				Ok(reply(StatusCode::OK, &json!({ "interrupt": interrupt })))
			}
			("POST", ["complete"]) => {
				let (completion, permit) = read_tool_body(&store, tenant, body).await?;
				detached(move |outside| {
					Box::pin(async move {
						let _permit = permit;
						jobs::complete(&store, outside, tenant, auth, operation, completion).await
					})
				})
				.await?;
				Ok(nothing())
			}
			_ => Err(no_route()),
		}
	}
}
