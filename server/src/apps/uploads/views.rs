//! The tus 1.0 endpoints (core, creation, termination, expiration; ADR 0168).
//!
//! `POST /api/uploads` creates an upload, `HEAD /api/uploads/{id}` reports its
//! offset, `PATCH` appends at that offset and `DELETE` terminates it. Every
//! request is authorised as the calling person of their Tenant, and an upload
//! is visible only to the person who started it. Consumers take a finished
//! upload by its id through their own endpoints.
use super::service::{self, Upload};
use crate::apps::identity::services::credential_cells::{Beside, Issuer, Routes};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::capabilities::multipart::{self, TUS_EXTENSIONS, TUS_VERSION};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::core::endpoint::EndpointInfo;
use reinhardt::http::{Handler, ViewResult};
use reinhardt::{Path, Request, Response, StatusCode, delete, get, patch, post};
use uuid::Uuid;

/// The resource path of an upload, relative to the API origin.
pub(crate) fn location(id: Uuid) -> String {
	format!("/api/uploads/{id}")
}

fn http_date(at: DateTime<Utc>) -> String {
	at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
	request
		.headers
		.get(name)
		.and_then(|value| value.to_str().ok())
}

/// A tus response: every one names the protocol version.
fn tus(response: Response) -> Response {
	response.with_header("Tus-Resumable", TUS_VERSION)
}

fn refusal(status: StatusCode, code: &str) -> Response {
	let mut response = Error::Invalid(code.to_owned()).http_response();
	response.status = status;
	tus(response).with_header("Tus-Version", TUS_VERSION)
}

/// 412 for a client of another tus version; every request except OPTIONS
/// must name the version it speaks.
#[allow(
	clippy::result_large_err,
	reason = "the refusal is the response itself and is built once per rejected request"
)]
fn version(request: &Request) -> std::result::Result<(), Response> {
	if header(request, "Tus-Resumable") == Some(TUS_VERSION) {
		Ok(())
	} else {
		Err(refusal(
			StatusCode::PRECONDITION_FAILED,
			"TUS_VERSION_UNSUPPORTED: this server speaks tus 1.0.0",
		))
	}
}

fn answer(result: Result<Response>) -> ViewResult<Response> {
	Ok(match result {
		Ok(response) => tus(response),
		Err(error) => tus(error.http_response()),
	})
}

/// Uploads stay on the original database. Hold the policy at Tenant home
/// and the credential on its serving Node until the upload operation ends.
async fn with_upload<T>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	actor: &Actor,
	operation: impl AsyncFnOnce(Access) -> Result<T>,
) -> Result<T> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	let routes = Routes::load(outside, f, actor, &identity.tenant).await?;
	// `issuer` keeps the credential's own Cell open until the operation ends. When
	// that Cell is the original database, the upload's transaction holds it.
	let mut issuer = routes.issuer(outside, identity, Beside::Directory).await?;
	if routes.home_is_default() {
		let Issuer { access, cells, .. } = issuer;
		let result = operation(access).await;
		drop(cells);
		return result;
	}
	let source =
		Access::under_lease_with(&issuer.access, &f.store.pool, issuer.cells.take("default")?)?;
	operation(source).await
}

fn progress(upload: &Upload, status: StatusCode) -> Response {
	let response = Response::new(status)
		.with_header("Upload-Offset", &upload.received.to_string())
		.with_header("Upload-Length", &upload.length.to_string());
	if upload.received < upload.length {
		response.with_header("Upload-Expires", &http_date(upload.expires_at))
	} else {
		response
	}
}

/// Assembles a fully received upload of the person's outside the request,
/// waiting a short while for it (`UPLOAD_ASSEMBLING` after that). The caller
/// has found the upload under the person's own authority.
async fn assemble(f: &Federation, actor: &Actor, id: Uuid) -> Result<Upload> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	service::assemble(&f.store, &identity.tenant, id).await
}

#[post("/api/uploads", name = "upload-create", auth = "protected")]
pub async fn create(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(response) = version(&request) {
			return Ok(response);
		}
		if header(&request, "Upload-Defer-Length").is_some() {
			return Ok(refusal(
				StatusCode::BAD_REQUEST,
				"UPLOAD_LENGTH_REQUIRED: creation-defer-length is not supported",
			));
		}
		let Some(length) =
			header(&request, "Upload-Length").and_then(|value| value.parse::<u64>().ok())
		else {
			return Ok(refusal(
				StatusCode::BAD_REQUEST,
				"UPLOAD_LENGTH_REQUIRED: Upload-Length must be a non-negative integer",
			));
		};
		// The length is stored as a signed 64-bit integer; no storage holds more.
		if i64::try_from(length).is_err() {
			return Ok(refusal(
				StatusCode::PAYLOAD_TOO_LARGE,
				"UPLOAD_LENGTH_TOO_LARGE: Upload-Length passes what can be stored",
			));
		}
		// Refuse remote-backend uploads larger than this Pod's spool ceiling at
		// creation instead of failing only after all parts have been uploaded.
		if let Err(error) = f.store.capabilities.check_spool_ceiling(length) {
			return Ok(refusal(
				StatusCode::PAYLOAD_TOO_LARGE,
				&format!("UPLOAD_LENGTH_TOO_LARGE: {error}"),
			));
		}
		if !request.body().is_empty() {
			return Ok(refusal(
				StatusCode::BAD_REQUEST,
				"UPLOAD_BODY_UNSUPPORTED: send the bytes with PATCH after creation",
			));
		}
		let metadata = match multipart::metadata(header(&request, "Upload-Metadata").unwrap_or(""))
		{
			Ok(metadata) => metadata,
			Err(error) => return answer(Err(error.into())),
		};
		let expiry = f.config.upload_expiry_seconds;
		answer(
			with_upload(outside, &f, &actor, async |mut access| {
				let result = service::create(&mut access, length, metadata, expiry).await;
				let mut upload = access.finish(result).await?;
				// An empty upload is assembled at once; one still assembling
				// after the wait is created all the same, and the client's
				// empty PATCH at the end waits for it. Failing here would make
				// a retried POST create a second upload.
				if length == 0 {
					match assemble(&f, &actor, upload.id).await {
						Ok(assembled) => upload = assembled,
						Err(Error::Conflict(code)) if code.starts_with("UPLOAD_ASSEMBLING") => {}
						Err(error) => return Err(error),
					}
				}
				Ok(Response::new(StatusCode::CREATED)
					.with_header("Location", &location(upload.id))
					.with_header("Upload-Offset", "0")
					.with_header("Upload-Expires", &http_date(upload.expires_at)))
			})
			.await,
		)
	}))
	.await
}

/// `HEAD` reaches this handler through [`status_head`], and is answered
/// without a body.
#[get("/api/uploads/{id}", name = "upload-status", auth = "protected")]
pub async fn status(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(response) = version(&request) {
			return Ok(response);
		}
		answer(
			with_upload(outside, &f, &actor, async |mut access| {
				let result = service::status(&mut access, id).await;
				let upload = access.finish(result).await?;
				Ok(progress(&upload, StatusCode::OK).with_header("Cache-Control", "no-store"))
			})
			.await,
		)
	}))
	.await
}

/// `HEAD /api/uploads/{id}`, the request tus clients resume with. It is
/// registered explicitly: the dashboard's catch-all HEAD route for bundle
/// assets would otherwise answer it before HEAD falls back to GET.
pub fn status_head() -> impl Handler + EndpointInfo {
	Head(status())
}

/// Reuses the GET endpoint's extractors and dependencies for HEAD.
struct Head<E>(E);

impl<E: EndpointInfo> EndpointInfo for Head<E> {
	fn path() -> &'static str {
		E::path()
	}
	fn method() -> reinhardt::Method {
		reinhardt::Method::HEAD
	}
	fn name() -> &'static str {
		"upload-status-head"
	}
}

#[async_trait]
impl<E: Handler> Handler for Head<E> {
	async fn handle(&self, request: Request) -> ViewResult<Response> {
		self.0.handle(request).await
	}
}

#[patch("/api/uploads/{id}", name = "upload-append", auth = "protected")]
pub async fn append(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(response) = version(&request) {
			return Ok(response);
		}
		if header(&request, "Content-Type") != Some("application/offset+octet-stream") {
			return Ok(refusal(
				StatusCode::UNSUPPORTED_MEDIA_TYPE,
				"UPLOAD_CONTENT_TYPE: PATCH bodies are application/offset+octet-stream",
			));
		}
		let Some(offset) =
			header(&request, "Upload-Offset").and_then(|value| value.parse::<u64>().ok())
		else {
			return Ok(refusal(
				StatusCode::BAD_REQUEST,
				"UPLOAD_OFFSET_REQUIRED: Upload-Offset must be a non-negative integer",
			));
		};
		let expiry = f.config.upload_expiry_seconds;
		answer(
			async {
				let body = request.body().clone();
				let (mut upload, plan) = with_upload(outside, &f, &actor, async |mut access| {
					let result =
						service::begin_append(&f.store, &mut access, id, offset, body).await;
					access.finish(result).await
				})
				.await?;
				if let Some(plan) = plan {
					// Sending user data requires a live issuer lease. Reopen the
					// normal route for adoption, including when the issuer moved.
					let started = std::time::Instant::now();
					let (stored, transport) =
						with_upload(outside, &f, &actor, async |mut access| {
							let result = plan.transfer(&f.store, &mut access).await;
							access.finish(result).await
						})
						.await?;
					let authorized_transfer = started.elapsed();
					let publication = std::time::Instant::now();
					let (committed, locked) =
						with_upload(outside, &f, &actor, async |mut access| {
							let result = plan.publish(&mut access, stored, expiry).await;
							access.finish(result).await
						})
						.await?;
					upload = committed;
					plan.committed();
					tracing::debug!(
						%id, ?transport, ?authorized_transfer, publication = ?publication.elapsed(),
						row_held = ?locked.elapsed(), "upload part committed"
					);
				}
				// The final PATCH waits for assembly with no request transaction.
				if upload.received == upload.length && !upload.assembled {
					upload = assemble(&f, &actor, id).await?;
				}
				Ok(progress(&upload, StatusCode::NO_CONTENT))
			}
			.await,
		)
	}))
	.await
}

#[delete("/api/uploads/{id}", name = "upload-terminate", auth = "protected")]
pub async fn terminate(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(response) = version(&request) {
			return Ok(response);
		}
		answer(
			with_upload(outside, &f, &actor, async |mut access| {
				let result = service::terminate(&mut access, id).await;
				access.finish(result).await?;
				Ok(Response::new(StatusCode::NO_CONTENT))
			})
			.await,
		)
	}))
	.await
}

/// `OPTIONS /api/uploads`: what this server supports (tus discovery). It
/// names no upload, so it needs no credential.
pub struct Discovery;

#[async_trait]
impl Handler for Discovery {
	async fn handle(&self, _request: Request) -> ViewResult<Response> {
		Ok(tus(Response::new(StatusCode::NO_CONTENT))
			.with_header("Tus-Version", TUS_VERSION)
			.with_header("Tus-Extension", TUS_EXTENSIONS))
	}
}

/// Takes a finished upload for a consumer: assembles it first if its last
/// PATCH could not, so a client that saw its upload complete never has to
/// send it again. An assembly still running answers `UPLOAD_ASSEMBLING`.
pub(crate) async fn ensure_assembled(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	actor: Actor,
	id: Uuid,
) -> Result<()> {
	with_upload(outside, f, &actor, async |mut access| {
		let result = service::status(&mut access, id).await;
		let upload = access.finish(result).await?;
		if upload.assembled {
			return Ok(());
		}
		if upload.received < upload.length {
			return Err(Error::Conflict("UPLOAD_INCOMPLETE".into()));
		}
		assemble(f, &actor, id).await.map(|_| ())
	})
	.await
}

pub(crate) fn openapi(
	contracts: &mut crate::config::openapi::Contracts,
	document: &mut reinhardt::rest::openapi::OpenApiSchema,
) -> Result<()> {
	let tus_header = "Tus-Resumable";
	contracts.request_header::<_, String>(document, create, tus_header)?;
	contracts.request_header::<_, u64>(document, create, "Upload-Length")?;
	contracts.request_header::<_, String>(document, create, "Upload-Metadata")?;
	contracts.empty(document, create, 201)?;
	contracts.response_header::<_, String>(
		document,
		create,
		201,
		"Location",
		"The new upload, relative to the API origin",
	)?;
	contracts.response_header::<_, String>(
		document,
		create,
		201,
		"Upload-Expires",
		"When the upload is removed unless more bytes arrive",
	)?;
	contracts.path(document, status, &["Uuid"])?;
	contracts.request_header::<_, String>(document, status, tus_header)?;
	contracts.empty(document, status, 200)?;
	contracts.response_header::<_, u64>(
		document,
		status,
		200,
		"Upload-Offset",
		"Bytes received; resume with PATCH at this offset",
	)?;
	contracts.response_header::<_, u64>(
		document,
		status,
		200,
		"Upload-Length",
		"The length the upload was created with",
	)?;
	contracts.path(document, append, &["Uuid"])?;
	contracts.request_header::<_, String>(document, append, tus_header)?;
	contracts.request_header::<_, u64>(document, append, "Upload-Offset")?;
	contracts.binary_request_as(document, append, "application/offset+octet-stream")?;
	contracts.empty(document, append, 204)?;
	contracts.response_header::<_, u64>(
		document,
		append,
		204,
		"Upload-Offset",
		"Bytes received after this part",
	)?;
	contracts.path(document, terminate, &["Uuid"])?;
	contracts.request_header::<_, String>(document, terminate, tus_header)?;
	contracts.empty(document, terminate, 204)?;
	Ok(())
}
