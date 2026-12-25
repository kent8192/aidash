//! Streaming read-only Drive file content endpoint for the App API (#1866 d9).
//!
//! Shares the exact authentication, Declared Effects, Placement scope, audit,
//! and Run Read dependency checks as `POST /api/app`, while streaming bytes
//! directly from the BlobStore with HTTP `Range` support and no 16 MiB cap.
use super::aidash_audit::{record_app_read, record_run_aidash_read};
use super::aidash_data::{audit_denial, record_drive_entry_read};
use super::service::open_app_access;
use crate::{
	Error,
	apps::drives::{repository as drive_repo, transfer},
	authorization::identity::Actor,
	federation::Federation,
};
use aidash_domain::{
	app_api::{AidashDataKind, AppCallerScope},
	nodes::NodeName,
};
use bytes::Bytes;
use reinhardt::{Query, Request, Response, get, http::ViewResult};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AppDriveContentQuery")]
pub struct AppDriveContentQuery {
	pub node: String,
	pub path: String,
	pub version: Option<i64>,
}

/// Streams a readable Drive file version for the acting person with Range support.
#[get(
	"/api/app/drive/content",
	name = "app-drive-content",
	auth = "protected"
)]
pub async fn drive_content(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Query(input): Query<AppDriveContentQuery>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let result = async {
			let Actor::Subject(identity) = actor else {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			};
			let scope = request
				.extensions
				.get::<AppCallerScope>()
				.unwrap_or_else(AppCallerScope::browser_session);
			let node_name = NodeName::parse(&input.node)?;
			let mut access = crate::database::native::Open::with(outside, async |opening| {
				open_app_access(&opening, &f.store, &identity).await
			})
			.await?;
			let tenant = access.identity.tenant.clone();
			let subject = access.identity.subject.clone();
			let policy_revision = access.snapshot.revision;

			if scope.require_aidash(AidashDataKind::Drive).is_err() {
				let _ = access
					.finish::<()>(Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					)))
					.await;
				audit_denial(
					outside,
					&f.store,
					&tenant,
					policy_revision,
					&subject,
					scope.app_version_id,
					AidashDataKind::Drive.as_str(),
					node_name.as_str(),
					"undeclared_effect",
				)
				.await;
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			if scope.require_node(&node_name).is_err() {
				let _ = access
					.finish::<()>(Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					)))
					.await;
				audit_denial(
					outside,
					&f.store,
					&tenant,
					policy_revision,
					&subject,
					scope.app_version_id,
					AidashDataKind::Drive.as_str(),
					node_name.as_str(),
					"placement_scope",
				)
				.await;
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}

			let inner = async {
				let resource = access.node_resource(&node_name).await?;
				if !access
					.decide(
						&resource,
						aidash_domain::identity::tenant_administration::NODE_READ,
					)
					.await?
				{
					return Ok(Err("node_read_denied"));
				}
				let (drive, grant) = match drive_repo::drive(&mut access, &node_name, false).await {
					Ok(pair) => pair,
					Err(Error::ForbiddenBecause(_)) => {
						return Ok(Err("forbidden"));
					}
					Err(err) => return Err(err),
				};
				let entry =
					match drive_repo::file(&mut access, &drive, &grant, &input.path, input.version)
						.await
					{
						Ok(entry) => entry,
						Err(Error::ForbiddenBecause(_)) => {
							return Ok(Err("forbidden"));
						}
						Err(err) => return Err(err),
					};
				let size = entry.file.size as u64;
				let range = request.headers.get("range").map(|header| {
					header
						.to_str()
						.ok()
						.and_then(|value| transfer::byte_range(value, size))
				});
				if range == Some(None) {
					return Ok(Ok(Err(size)));
				}
				record_app_read(
					access.tx.as_mut(),
					&tenant,
					policy_revision,
					&subject,
					scope.app_version_id,
					AidashDataKind::Drive.as_str(),
					node_name.as_str(),
					true,
					None,
				)
				.await?;
				if let Some(run_id) = scope.run_id {
					record_drive_entry_read(access.tx.as_mut(), &tenant, run_id, entry.id).await?;
					record_run_aidash_read(
						access.tx.as_mut(),
						&tenant,
						run_id,
						Some(node_name.as_str()),
						AidashDataKind::Drive.as_str(),
					)
					.await?;
				}
				Ok(Ok(Ok((entry, range.flatten()))))
			}
			.await;

			let outcome = match inner {
				Ok(Ok(value)) => access.finish(Ok(value)).await?,
				Ok(Err(reason)) => {
					let _ = access
						.finish::<()>(Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						)))
						.await;
					audit_denial(
						outside,
						&f.store,
						&tenant,
						policy_revision,
						&subject,
						scope.app_version_id,
						AidashDataKind::Drive.as_str(),
						node_name.as_str(),
						reason,
					)
					.await;
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				Err(err) => {
					let _ = access
						.finish::<()>(Err(Error::Invalid("aborted".into())))
						.await;
					return Err(err);
				}
			};

			let (entry, range) = match outcome {
				Ok(value) => value,
				Err(size) => {
					return Ok(Response::new(::http::StatusCode::RANGE_NOT_SATISFIABLE)
						.with_header("Content-Range", &format!("bytes */{size}"))
						.with_header("Cache-Control", "private, no-store"));
				}
			};
			// The read is recorded and its transaction ended before a byte is read.
			let reader = transfer::open(&f.store, outside, &tenant, &entry, range.clone()).await?;
			let stream = futures_util::stream::try_unfold(reader, |mut reader| async move {
				let mut data = vec![0; 128 * 1024];
				let count = reader
					.read(&mut data)
					.await
					.map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
				data.truncate(count);
				Ok((count > 0).then(|| (Bytes::from(data), reader)))
			});
			let filename = entry.file.path.rsplit('/').next().unwrap_or("file");
			let encoded_filename: String = filename
				.bytes()
				.map(|byte| format!("%{byte:02X}"))
				.collect();
			let mut response = Response::ok();
			let (length, content_range): (u64, Option<String>) = if let Some(range) = range {
				response = Response::new(::http::StatusCode::PARTIAL_CONTENT);
				(
					range.end - range.start,
					Some(format!(
						"bytes {}-{}/{}",
						range.start,
						range.end - 1,
						entry.file.size
					)),
				)
			} else {
				(entry.file.size as u64, None)
			};
			response = response
				.with_stream(stream)
				.with_header("Content-Type", "application/octet-stream")
				.with_header(
					"Content-Disposition",
					&format!("attachment; filename*=UTF-8''{encoded_filename}"),
				)
				.with_header("Content-Length", &length.to_string())
				.with_header("Accept-Ranges", "bytes")
				.with_header("Cache-Control", "private, no-store")
				.with_header("X-Content-Type-Options", "nosniff");
			if let Some(value) = content_range {
				response = response.with_header("Content-Range", &value);
			}
			Ok(response)
		}
		.await;
		crate::http::response(result)
	}))
	.await
}
