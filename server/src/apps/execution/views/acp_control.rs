//! Internal HTTP endpoints for trusted ACP Pods authenticated by a
//! short-lived, single-Operation bearer token (ADR 0279).

use std::time::Duration;

use aidash_domain::external_agent::sign_in::Challenge;
use bytes::Bytes;
use reinhardt::{Path, Request, Response, StatusCode, get, http::ViewResult, post, put};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use super::super::services::acp_control::{self, AcpOperationClaims, PermissionAskInput};
use crate::{Error, federation::Federation, http::json::Json};

/// Absolute deadline for streaming an admitted input blob to an ACP Pod,
/// matching the ACP client's own 300 s request timeout for `/inputs/{file_id}`
/// (`crates/aidash-integrations/acp/src/bin/helpers/control.rs:272`).
const INPUT_STREAM_DEADLINE: Duration = Duration::from_secs(300);

async fn drive_input_stream(
	mut writer: tokio::io::DuplexStream,
	status_tx: tokio::sync::oneshot::Sender<crate::Result<u64>>,
	timeout: Duration,
	work: impl AsyncFnOnce(&mut tokio::io::DuplexStream) -> crate::Result<u64>,
) {
	let deadline = tokio::time::Instant::now() + timeout;
	let result = tokio::time::timeout_at(deadline, work(&mut writer))
		.await
		.unwrap_or_else(|_| {
			Err(Error::Unavailable(
				"ACP input stream deadline exceeded".into(),
			))
		});
	let _ = status_tx.send(result);
	drop(writer);
}

fn input_body_stream(
	reader: tokio::io::DuplexStream,
	status_rx: tokio::sync::oneshot::Receiver<crate::Result<u64>>,
	expected_size: u64,
) -> impl futures_util::Stream<
	Item = std::result::Result<Bytes, Box<dyn std::error::Error + Send + Sync>>,
> + Send
+ 'static {
	futures_util::stream::try_unfold(
		(reader, Some(status_rx), false, expected_size),
		|(mut reader, mut status_rx, done, remaining)| async move {
			if done {
				return Ok(None);
			}
			let mut data = vec![0; 128 * 1024];
			let count = reader
				.read(&mut data)
				.await
				.map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
			if count > 0 {
				data.truncate(count);
				return Ok(Some((
					Bytes::from(data),
					(
						reader,
						status_rx,
						false,
						remaining.saturating_sub(count as u64),
					),
				)));
			}
			if let Some(rx) = status_rx.take() {
				match rx.await {
					Ok(Ok(_)) if remaining == 0 => Ok(None),
					Ok(Ok(_)) => Err(Box::new(std::io::Error::new(
						std::io::ErrorKind::UnexpectedEof,
						format!(
							"ACP input stream closed before completion ({remaining} bytes remaining)"
						),
					)) as Box<dyn std::error::Error + Send + Sync>),
					Ok(Err(err)) => Err(Box::new(std::io::Error::other(err.to_string()))
						as Box<dyn std::error::Error + Send + Sync>),
					Err(_) => Err(Box::new(std::io::Error::other(
						"ACP input stream task terminated unexpectedly",
					)) as Box<dyn std::error::Error + Send + Sync>),
				}
			} else {
				Ok(None)
			}
		},
	)
}

fn claims_of(request: &Request, expected: Uuid) -> crate::Result<AcpOperationClaims> {
	let claims = request
		.extensions
		.get::<AcpOperationClaims>()
		.ok_or(Error::Unauthorized)?;
	if claims.operation_id != expected {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(claims)
}

async fn run_outside<T>(
	work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> crate::Result<T>,
) -> crate::Result<T> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(work)).await
}

#[get(
	"/internal/acp/v1/jobs/{id}/manifest",
	name = "acp-control-manifest",
	auth = "protected"
)]
pub async fn manifest(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::manifest(outside, &runtime, &claims).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/internal/acp/v1/jobs/{id}/profile",
	name = "acp-control-profile-get",
	auth = "protected"
)]
pub async fn profile_get(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::get_profile_stream(outside, &runtime, &claims).await
	})
	.await;
	match result {
		Ok(Some((size, stream))) => Ok(Response::new(StatusCode::OK)
			.with_stream(stream)
			.with_header("Content-Type", "application/gzip")
			.with_header("Content-Length", &size.to_string())
			.with_header("Cache-Control", "no-store")),
		Ok(None) => {
			Ok(Response::new(StatusCode::NO_CONTENT).with_header("Cache-Control", "no-store"))
		}
		Err(error) => crate::http::json::<Value>(Err(error)),
	}
}

#[put(
	"/internal/acp/v1/jobs/{id}/profile",
	name = "acp-control-profile-put",
	auth = "protected"
)]
pub async fn profile_put(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		// Drop `request` before converting `Bytes` -> `Vec<u8>` so a uniquely
		// owned body buffer is reused without copying.
		let body = request.body().clone();
		drop(request);
		let bytes = zeroize::Zeroizing::new(Vec::from(body));
		acp_control::put_profile(outside, &runtime, &claims, bytes).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/internal/acp/v1/jobs/{id}/session",
	name = "acp-control-session-get",
	auth = "protected"
)]
pub async fn session_get(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::get_session_stream(outside, &runtime, &claims).await
	})
	.await;
	match result {
		Ok(Some((size, stream))) => Ok(Response::new(StatusCode::OK)
			.with_stream(stream)
			.with_header("Content-Type", "application/gzip")
			.with_header("Content-Length", &size.to_string())
			.with_header("Cache-Control", "no-store")),
		Ok(None) => {
			Ok(Response::new(StatusCode::NO_CONTENT).with_header("Cache-Control", "no-store"))
		}
		Err(error) => crate::http::json::<Value>(Err(error)),
	}
}

#[put(
	"/internal/acp/v1/jobs/{id}/session",
	name = "acp-control-session-put",
	auth = "protected"
)]
pub async fn session_put(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		let body = request.body().clone();
		drop(request);
		acp_control::put_session(outside, &runtime, &claims, Vec::from(body)).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/internal/acp/v1/jobs/{id}/inputs/{file_id}",
	name = "acp-control-input-get",
	auth = "protected"
)]
pub async fn input_get(
	#[inject] runtime: Federation,
	Path((id, file_id)): Path<(Uuid, Uuid)>,
	request: Request,
) -> ViewResult<Response> {
	let resolved = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		let (size, entry) =
			acp_control::resolve_input_blob(outside, &runtime, &claims, file_id).await?;
		Ok((claims.tenant, size, entry))
	})
	.await;
	let (tenant, size, entry) = match resolved {
		Ok(found) => found,
		Err(error) => return crate::http::json::<Value>(Err(error)),
	};
	let (writer, reader) = tokio::io::duplex(128 * 1024);
	let (status_tx, status_rx) = tokio::sync::oneshot::channel::<crate::Result<u64>>();
	let stream_runtime = runtime.clone();
	let spawned = crate::database::provider_io::spawn_detached_root_under(
		runtime.store.run_drains.service_slot("acp_input_stream"),
		move |outside| {
			Box::pin(async move {
				drive_input_stream(writer, status_tx, INPUT_STREAM_DEADLINE, async |writer| {
					acp_control::stream_blob_entry(
						outside,
						&stream_runtime.store,
						&tenant,
						&entry,
						writer,
					)
					.await
				})
				.await;
			})
		},
	);
	if let Err(error) = spawned {
		return crate::http::json::<Value>(Err(Error::Unavailable(error.to_string())));
	}
	let stream = input_body_stream(reader, status_rx, size);
	Ok(Response::new(StatusCode::OK)
		.with_stream(stream)
		.with_header("Content-Type", "application/octet-stream")
		.with_header("Content-Length", &size.to_string())
		.with_header("Cache-Control", "no-store"))
}

#[put(
	"/internal/acp/v1/jobs/{id}/outputs/{file_id}",
	name = "acp-control-output-put",
	auth = "protected"
)]
pub async fn output_put(
	#[inject] runtime: Federation,
	Path((id, file_id)): Path<(Uuid, Uuid)>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		let body = request.body().clone();
		drop(request);
		acp_control::put_output(outside, &runtime, &claims, file_id, Vec::from(body)).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[derive(serde::Deserialize)]
pub struct OutputCommitBody {
	size: u64,
	digest: String,
}

#[put(
	"/internal/acp/v1/jobs/{id}/outputs/{file_id}/chunks/{offset}",
	name = "acp-control-output-chunk-put",
	auth = "protected"
)]
pub async fn output_chunk_put(
	#[inject] runtime: Federation,
	request: Request,
) -> ViewResult<Response> {
	let id = request
		.path_params
		.get("id")
		.and_then(|value| value.parse::<Uuid>().ok())
		.ok_or_else(|| {
			reinhardt::core::exception::Error::Validation("invalid ACP job id path".into())
		})?;
	let file_id = request
		.path_params
		.get("file_id")
		.and_then(|value| value.parse::<Uuid>().ok())
		.ok_or_else(|| {
			reinhardt::core::exception::Error::Validation("invalid ACP file_id path".into())
		})?;
	let offset = request
		.path_params
		.get("offset")
		.and_then(|value| value.parse::<u64>().ok())
		.ok_or_else(|| {
			reinhardt::core::exception::Error::Validation("invalid ACP offset path".into())
		})?;
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		let body = request.body().clone();
		drop(request);
		acp_control::put_output_chunk(outside, &runtime, &claims, file_id, offset, Vec::from(body))
			.await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[post(
	"/internal/acp/v1/jobs/{id}/outputs/{file_id}/commit",
	name = "acp-control-output-commit",
	auth = "protected"
)]
pub async fn output_commit_post(
	#[inject] runtime: Federation,
	Path((id, file_id)): Path<(Uuid, Uuid)>,
	request: Request,
	Json(body): Json<OutputCommitBody>,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::commit_output(outside, &runtime, &claims, file_id, body.size, &body.digest)
			.await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[post(
	"/internal/acp/v1/jobs/{id}/history",
	name = "acp-control-history",
	auth = "protected"
)]
pub async fn history_post(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
	Json(payload): Json<Value>,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::append_history(outside, &runtime, &claims, payload).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[post(
	"/internal/acp/v1/jobs/{id}/permissions/{permission_id}",
	name = "acp-control-permission",
	auth = "protected"
)]
pub async fn permission_post(
	#[inject] runtime: Federation,
	Path((id, permission_id)): Path<(Uuid, String)>,
	request: Request,
	Json(input): Json<PermissionAskInput>,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::request_permission(outside, &runtime, &claims, permission_id, input).await
	})
	.await;
	match result {
		Ok(Some(answer)) => crate::http::json(Ok(json!({ "answer": answer })))
			.map(|r| r.with_header("Cache-Control", "no-store")),
		Ok(None) => Ok(Response::new(StatusCode::ACCEPTED)
			.with_header("Content-Type", "application/json")
			.with_header("Cache-Control", "no-store")
			.with_body(b"{\"pending\":true}".to_vec())),
		Err(error) => crate::http::json::<Value>(Err(error)),
	}
}

#[post(
	"/internal/acp/v1/jobs/{id}/auth/challenge",
	name = "acp-control-auth-challenge",
	auth = "protected"
)]
pub async fn auth_challenge_post(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
	Json(challenge): Json<Challenge>,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::publish_sign_in_challenge(outside, &runtime, &claims, challenge).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/internal/acp/v1/jobs/{id}/auth/callback",
	name = "acp-control-auth-callback",
	auth = "protected"
)]
pub async fn auth_callback_get(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::poll_sign_in_callback(outside, &runtime, &claims).await
	})
	.await;
	match result {
		Ok(Some(url)) => crate::http::json(Ok(json!({ "callback_url": url })))
			.map(|r| r.with_header("Cache-Control", "no-store")),
		Ok(None) => {
			Ok(Response::new(StatusCode::NO_CONTENT).with_header("Cache-Control", "no-store"))
		}
		Err(error) => crate::http::json::<Value>(Err(error)),
	}
}

#[post(
	"/internal/acp/v1/jobs/{id}/auth/callback/ack",
	name = "acp-control-auth-callback-ack",
	auth = "protected"
)]
pub async fn auth_callback_ack_post(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::ack_sign_in_callback(outside, &runtime, &claims).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[post(
	"/internal/acp/v1/jobs/{id}/complete",
	name = "acp-control-complete",
	auth = "protected"
)]
pub async fn complete_post(
	#[inject] runtime: Federation,
	Path(id): Path<Uuid>,
	request: Request,
	Json(payload): Json<Value>,
) -> ViewResult<Response> {
	let result = run_outside(async |outside| {
		let claims = claims_of(&request, id)?;
		acp_control::complete_job(outside, &runtime, &claims, payload).await
	})
	.await;
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_util::StreamExt as _;
	use tokio::io::AsyncWriteExt as _;

	#[tokio::test(start_paused = true)]
	async fn input_body_stream_deadline_ends_with_error_and_drops_writer() {
		let (writer, reader) = tokio::io::duplex(16);
		let (status_tx, status_rx) = tokio::sync::oneshot::channel::<crate::Result<u64>>();
		let total: u64 = 1024;
		let producer = tokio::spawn(drive_input_stream(
			writer,
			status_tx,
			Duration::from_secs(5),
			async |writer| {
				// First write fills the tiny duplex buffer; the second stalls
				// until the absolute deadline fires because nobody reads.
				writer.write_all(&vec![0x5Au8; 16]).await.unwrap();
				writer.write_all(&vec![0x5Au8; 1008]).await.unwrap();
				Ok(total)
			},
		));

		for _ in 0..16 {
			tokio::task::yield_now().await;
		}
		assert!(!producer.is_finished());

		tokio::time::advance(Duration::from_secs(5)).await;
		producer.await.unwrap();

		let mut stream = Box::pin(input_body_stream(reader, status_rx, total));
		let first = stream.next().await.unwrap().unwrap();
		assert_eq!(first.len(), 16);
		let err = stream
			.next()
			.await
			.expect("cut input stream must yield an error")
			.expect_err("cut input stream must not report clean EOF");
		assert!(
			err.to_string().contains("deadline exceeded"),
			"unexpected error: {err}"
		);
		assert!(stream.next().await.is_none());
	}
}
