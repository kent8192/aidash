//! HTTP client for the out-of-process `aidash-inspection/1` inspection service (ADR 0295).

pub mod wire;

use crate::{Error, Result, response};
use aidash_application::{
	OutsideTx,
	ports::inspection::{
		FileInspectionResult, ImageBlobs, ImageInspectionResult, ImageInspector,
		InspectImageRequest, InspectorStatus, RematchResult,
	},
	upstream::Service,
};
use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet},
	time::Duration,
};
use wire::{
	FileInspectionResponse, InspectionPollResponse, PROTOCOL_VERSION, RematchResponse,
	StartInspectionRequest, StatusResponse, file_inspection_to_domain, image_result_to_domain,
	platform_to_wire, rematch_to_domain, status_to_domain,
};

const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SBOM_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct InspectorConfig {
	pub endpoint: String,
	pub bearer_token: Option<SecretString>,
	pub poll_interval: Duration,
	pub max_wait: Duration,
}

impl InspectorConfig {
	pub fn new(endpoint: String) -> Self {
		Self {
			endpoint,
			bearer_token: None,
			poll_interval: Duration::from_secs(2),
			max_wait: Duration::from_secs(900),
		}
	}
}

/// `ImageInspector` adapter talking the frozen `aidash-inspection/1` HTTP wire protocol.
#[derive(Clone)]
pub struct HttpInspector {
	endpoint: String,
	bearer_token: Option<SecretString>,
	client: Client,
	poll_interval: Duration,
	max_wait: Duration,
}

impl HttpInspector {
	pub fn new(config: InspectorConfig) -> Result<Self> {
		crate::validate_endpoint(&config.endpoint)?;
		let client = Client::builder()
			.timeout(Duration::from_secs(120))
			.connect_timeout(Duration::from_secs(5))
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.user_agent(crate::USER_AGENT)
			.build()
			.map_err(crate::http_error)?;
		Ok(Self {
			endpoint: config.endpoint.trim_end_matches('/').to_owned(),
			bearer_token: config.bearer_token,
			client,
			poll_interval: config.poll_interval,
			max_wait: config.max_wait,
		})
	}

	pub fn with_client(config: InspectorConfig, client: Client) -> Result<Self> {
		crate::validate_endpoint(&config.endpoint)?;
		Ok(Self {
			endpoint: config.endpoint.trim_end_matches('/').to_owned(),
			bearer_token: config.bearer_token,
			client,
			poll_interval: config.poll_interval,
			max_wait: config.max_wait,
		})
	}

	fn request(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
		if let Some(token) = &self.bearer_token {
			builder.bearer_auth(token.expose_secret())
		} else {
			builder
		}
	}

	fn url(&self, path: &str) -> String {
		format!("{}{path}", self.endpoint)
	}

	fn map_status(status: StatusCode, op: &'static str, body: &str) -> Error {
		match status {
			StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
				Error::Unavailable(format!("Inspector is busy ({status}): {body}"))
			}
			StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
				Error::Invalid(format!("Inspector rejected {op}: {body}"))
			}
			_ => Error::upstream(Service::Web, op, format!("HTTP {status}: {body}")),
		}
	}

	async fn delete_operation(&self, operation: uuid::Uuid) {
		let url = self.url(&format!("/v1/inspections/{operation}"));
		let _ = self.request(self.client.delete(url)).send().await;
	}
}

fn bare_sha256(digest: &str) -> Result<&str> {
	let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
	if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
		return Err(Error::Invalid(format!(
			"Invalid sha256 digest for inspection: {digest}"
		)));
	}
	Ok(hex)
}

#[async_trait]
impl ImageInspector for HttpInspector {
	async fn status(&self, outside: &mut OutsideTx) -> Result<InspectorStatus> {
		outside
			.exclusive(async || {
				let reply = self
					.request(self.client.get(self.url("/v1/status")))
					.send()
					.await
					.map_err(|e| crate::upstream_http(Service::Web, "inspector status", e))?;
				let status = reply.status();
				if !status.is_success() {
					let text = String::from_utf8_lossy(
						&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
					)
					.into_owned();
					return Err(Self::map_status(status, "inspector status", &text));
				}
				let wire: StatusResponse = response::json(reply, MAX_RESPONSE_BYTES).await?;
				if wire.protocol != PROTOCOL_VERSION {
					return Err(Error::upstream(
						Service::Web,
						"inspector status",
						format!(
							"unexpected inspector protocol '{}', expected '{PROTOCOL_VERSION}'",
							wire.protocol
						),
					));
				}
				Ok(status_to_domain(wire))
			})
			.await
	}

	async fn inspect_image(
		&self,
		outside: &mut OutsideTx,
		request: InspectImageRequest,
		blobs: &dyn ImageBlobs,
	) -> Result<ImageInspectionResult> {
		let operation = request.operation;
		// Collect unique digests needed across platforms (manifests + layers).
		let mut needed = BTreeSet::new();
		for platform in &request.platforms {
			needed.insert(platform.manifest_digest.clone());
			for layer in &platform.layer_digests {
				needed.insert(layer.clone());
			}
		}

		// Upload every required blob from stored registry bytes.
		for digest in &needed {
			let hex = bare_sha256(digest)?;
			let data = blobs.read_blob(outside, digest).await?;
			let upload_result: Result<()> = outside
				.exclusive(async || {
					let url = self.url(&format!("/v1/inspections/{operation}/blobs/{hex}"));
					let reply = self
						.request(
							self.client
								.put(url)
								.header("content-type", "application/octet-stream")
								.body(data),
						)
						.send()
						.await
						.map_err(|e| {
							crate::upstream_http(Service::Web, "upload inspection blob", e)
						})?;
					let status = reply.status();
					if status == StatusCode::NO_CONTENT || status.is_success() {
						Ok(())
					} else {
						let text = String::from_utf8_lossy(
							&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
						)
						.into_owned();
						Err(Self::map_status(status, "upload inspection blob", &text))
					}
				})
				.await;
			if let Err(err) = upload_result {
				let _ = outside
					.exclusive(async || self.delete_operation(operation).await)
					.await;
				return Err(err);
			}
		}

		// Start the inspection job (`POST /v1/inspections/{operation}`).
		let priority = u8::try_from(request.priority.clamp(0, 255)).unwrap_or(2);
		let start_body = StartInspectionRequest {
			image_digest: request.image_digest,
			platforms: request
				.platforms
				.into_iter()
				.map(platform_to_wire)
				.collect(),
			files: request.files,
			inventory: request.inventory,
			priority,
		};
		let started: Result<()> = outside
			.exclusive(async || {
				let url = self.url(&format!("/v1/inspections/{operation}"));
				let reply = self
					.request(self.client.post(url).json(&start_body))
					.send()
					.await
					.map_err(|e| crate::upstream_http(Service::Web, "start inspection", e))?;
				let status = reply.status();
				if status == StatusCode::ACCEPTED || status.is_success() {
					Ok(())
				} else {
					let text = String::from_utf8_lossy(
						&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
					)
					.into_owned();
					Err(Self::map_status(status, "start inspection", &text))
				}
			})
			.await;
		if let Err(err) = started {
			let _ = outside
				.exclusive(async || self.delete_operation(operation).await)
				.await;
			return Err(err);
		}

		// Poll until done/failed or deadline exceeded, then download SBOMs and DELETE operation.
		let deadline = tokio::time::Instant::now() + self.max_wait;
		let outcome: Result<ImageInspectionResult> = async {
			let result_wire = loop {
				let poll: InspectionPollResponse = outside
					.exclusive(async || {
						let url = self.url(&format!("/v1/inspections/{operation}"));
						let reply =
							self.request(self.client.get(url))
								.send()
								.await
								.map_err(|e| {
									crate::upstream_http(Service::Web, "poll inspection", e)
								})?;
						let status = reply.status();
						if !status.is_success() {
							let text = String::from_utf8_lossy(
								&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
							)
							.into_owned();
							return Err(Self::map_status(status, "poll inspection", &text));
						}
						response::json(reply, MAX_RESPONSE_BYTES).await
					})
					.await?;
				match poll.state.as_str() {
					"done" => {
						break poll.result.ok_or_else(|| {
							Error::upstream(
								Service::Web,
								"poll inspection",
								"inspector returned state=done without result",
							)
						})?;
					}
					"failed" => {
						return Err(Error::upstream(
							Service::Web,
							"inspect image",
							poll.error
								.unwrap_or_else(|| "inspector reported failure".into()),
						));
					}
					"running" => {
						if tokio::time::Instant::now() >= deadline {
							return Err(Error::Unavailable(
								"Image inspection timed out waiting for completion".into(),
							));
						}
						tokio::time::sleep(self.poll_interval).await;
					}
					other => {
						return Err(Error::upstream(
							Service::Web,
							"poll inspection",
							format!("unknown inspector state '{other}'"),
						));
					}
				}
			};

			let mut sboms = BTreeMap::new();
			if request.inventory {
				for platform in &result_wire.platforms {
					let Some(expected_sha) = platform.sbom_sha256.clone() else {
						continue;
					};
					let os = platform.os.clone();
					let arch = platform.arch.clone();
					let sbom = outside
						.exclusive(async || {
							let url =
								self.url(&format!("/v1/inspections/{operation}/sbom/{os}-{arch}"));
							let reply = self
								.request(self.client.get(url))
								.send()
								.await
								.map_err(|e| crate::upstream_http(Service::Web, "fetch sbom", e))?;
							let status = reply.status();
							if !status.is_success() {
								let text = String::from_utf8_lossy(
									&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
								)
								.into_owned();
								return Err(Self::map_status(status, "fetch sbom", &text));
							}
							response::bytes(reply, MAX_SBOM_BYTES).await
						})
						.await?;
					let actual_sha = format!("{:x}", Sha256::digest(&sbom));
					let expected_bare = expected_sha
						.strip_prefix("sha256:")
						.unwrap_or(&expected_sha);
					if !actual_sha.eq_ignore_ascii_case(expected_bare) {
						return Err(Error::upstream(
							Service::Web,
							"fetch sbom",
							"downloaded SBOM sha256 mismatch",
						));
					}
					sboms.insert((platform.os.clone(), platform.arch.clone()), sbom);
				}
			}
			Ok(image_result_to_domain(result_wire, sboms))
		}
		.await;

		let _ = outside
			.exclusive(async || self.delete_operation(operation).await)
			.await;
		outcome
	}

	async fn rematch(&self, outside: &mut OutsideTx, sbom_json: Vec<u8>) -> Result<RematchResult> {
		outside
			.exclusive(async || {
				let reply = self
					.request(
						self.client
							.post(self.url("/v1/matches"))
							.header("content-type", "application/json")
							.body(sbom_json),
					)
					.send()
					.await
					.map_err(|e| crate::upstream_http(Service::Web, "rematch sbom", e))?;
				let status = reply.status();
				if !status.is_success() {
					let text = String::from_utf8_lossy(
						&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
					)
					.into_owned();
					return Err(Self::map_status(status, "rematch sbom", &text));
				}
				let wire: RematchResponse = response::json(reply, MAX_RESPONSE_BYTES).await?;
				Ok(rematch_to_domain(wire))
			})
			.await
	}

	async fn inspect_file(
		&self,
		outside: &mut OutsideTx,
		sha256: &str,
		bytes: Vec<u8>,
	) -> Result<FileInspectionResult> {
		let hex = bare_sha256(sha256)?.to_owned();
		outside
			.exclusive(async || {
				let reply = self
					.request(
						self.client
							.post(self.url(&format!("/v1/files/{hex}")))
							.header("content-type", "application/octet-stream")
							.body(bytes),
					)
					.send()
					.await
					.map_err(|e| crate::upstream_http(Service::Web, "inspect file", e))?;
				let status = reply.status();
				if !status.is_success() {
					let text = String::from_utf8_lossy(
						&response::bytes(reply, 64 * 1024).await.unwrap_or_default(),
					)
					.into_owned();
					return Err(Self::map_status(status, "inspect file", &text));
				}
				let wire: FileInspectionResponse =
					response::json(reply, MAX_RESPONSE_BYTES).await?;
				Ok(file_inspection_to_domain(wire))
			})
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::ports::inspection::PlatformTarget;
	use aidash_domain::dependency_policy::{FileVerdict, Severity};
	use axum::{
		Json, Router,
		body::Bytes,
		extract::{Path, State},
		http::StatusCode,
		routing::{get, post, put},
	};
	use chrono::Utc;
	use serde_json::json;
	use std::sync::{Arc, Mutex};
	use tokio::net::TcpListener;
	use uuid::Uuid;

	#[derive(Default)]
	struct FakeState {
		blobs: BTreeMap<(Uuid, String), Vec<u8>>,
		polls: u32,
		deleted: Vec<Uuid>,
		busy: bool,
		sbom_bytes: Vec<u8>,
	}

	struct MapBlobs(BTreeMap<String, Vec<u8>>);

	#[async_trait]
	impl ImageBlobs for MapBlobs {
		async fn read_blob(&self, _: &mut OutsideTx, digest: &str) -> Result<Vec<u8>> {
			self.0
				.get(digest)
				.cloned()
				.ok_or_else(|| Error::NotFound(digest.into()))
		}
	}

	async fn start_fake(state: Arc<Mutex<FakeState>>) -> String {
		let app = Router::new()
			.route(
				"/v1/status",
				get(|| async {
					let now = Utc::now();
					Json(json!({
						"protocol": PROTOCOL_VERSION,
						"provider": {"name": "aidash-inspector", "version": "1.0.0"},
						"advisories": {"version": "adv-1", "built_at": now, "checked_at": now},
						"rules": {"version": "rules-1", "built_at": now, "checked_at": now},
						"slots": {"total": 4, "busy": 1}
					}))
				}),
			)
			.route(
				"/v1/inspections/{op}/blobs/{sha}",
				put(
					|State(s): State<Arc<Mutex<FakeState>>>,
					 Path((op, sha)): Path<(Uuid, String)>,
					 body: Bytes| async move {
						s.lock().unwrap().blobs.insert((op, sha), body.to_vec());
						StatusCode::NO_CONTENT
					},
				),
			)
			.route(
				"/v1/inspections/{op}",
				post(
					|State(s): State<Arc<Mutex<FakeState>>>, Path(_op): Path<Uuid>| async move {
						if s.lock().unwrap().busy {
							(StatusCode::TOO_MANY_REQUESTS, "slots full")
						} else {
							(StatusCode::ACCEPTED, "")
						}
					},
				)
				.get(
					|State(s): State<Arc<Mutex<FakeState>>>, Path(_op): Path<Uuid>| async move {
						let mut st = s.lock().unwrap();
						st.polls += 1;
						if st.polls == 1 {
							return Json(json!({ "state": "running" }));
						}
						let now = Utc::now();
						let sbom_sha = format!("{:x}", Sha256::digest(&st.sbom_bytes));
						Json(json!({
							"state": "done",
							"result": {
								"platforms": [{
									"os": "linux",
									"arch": "amd64",
									"sbom_sha256": sbom_sha,
									"sbom_bytes": st.sbom_bytes.len(),
									"components": [{
										"ecosystem": "pypi",
										"name": "requests",
										"version": "2.31.0",
										"purl": "pkg:pypi/requests@2.31.0",
										"licenses": ["Apache-2.0"]
									}],
									"matches": [{
										"id": "CVE-2026-0001",
										"severity": "high",
										"component_purl": "pkg:pypi/requests@2.31.0",
										"component_name": "requests",
										"component_version": "2.31.0",
										"fixed_in": "2.32.0"
									}],
									"scan": {
										"verdict": { "status": "clean" },
										"files": 120,
										"bytes": 4096
									}
								}],
								"advisories": {"version": "adv-1", "built_at": now, "checked_at": now},
								"rules": {"version": "rules-1", "built_at": now, "checked_at": now}
							}
						}))
					},
				)
				.delete(
					|State(s): State<Arc<Mutex<FakeState>>>, Path(op): Path<Uuid>| async move {
						s.lock().unwrap().deleted.push(op);
						StatusCode::NO_CONTENT
					},
				),
			)
			.route(
				"/v1/inspections/{op}/sbom/{plat}",
				get(
					|State(s): State<Arc<Mutex<FakeState>>>,
					 Path((_op, _plat)): Path<(Uuid, String)>| async move {
						s.lock().unwrap().sbom_bytes.clone()
					},
				),
			)
			.route(
				"/v1/matches",
				post(|body: Bytes| async move {
					assert!(!body.is_empty());
					let now = Utc::now();
					Json(json!({
						"matches": [{
							"id": "CVE-2026-9999",
							"severity": "critical",
							"component_name": "openssl",
							"component_version": "3.0.0"
						}],
						"advisories": {"version": "adv-2", "built_at": now, "checked_at": now}
					}))
				}),
			)
			.route(
				"/v1/files/{sha}",
				post(|Path(_sha): Path<String>, body: Bytes| async move {
					assert!(!body.is_empty());
					let now = Utc::now();
					Json(json!({
						"components": [],
						"matches": [],
						"scan": {
							"verdict": { "status": "malware", "signatures": ["Eicar-Signature"] },
							"files": 1,
							"bytes": body.len()
						},
						"advisories": {"version": "adv-2", "built_at": now, "checked_at": now},
						"rules": {"version": "rules-2", "built_at": now, "checked_at": now}
					}))
				}),
			)
			.with_state(state);

		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		});
		format!("http://{addr}")
	}

	#[tokio::test]
	async fn inspector_client_handles_status_image_poll_sbom_rematch_file_and_429() {
		let sbom = br#"{"artifacts":[]}"#.to_vec();
		let state = Arc::new(Mutex::new(FakeState {
			sbom_bytes: sbom.clone(),
			..Default::default()
		}));
		let endpoint = start_fake(state.clone()).await;
		let mut cfg = InspectorConfig::new(endpoint);
		cfg.poll_interval = Duration::from_millis(10);
		let inspector = HttpInspector::new(cfg).unwrap();

		OutsideTx::test_root(async |outside| {
			let st = inspector.status(outside).await.unwrap();
			assert_eq!(st.protocol, PROTOCOL_VERSION);
			assert_eq!(st.advisories.version, "adv-1");

			let manifest = b"{}".to_vec();
			let layer = b"tarbytes".to_vec();
			let m_sha = format!("sha256:{:x}", Sha256::digest(&manifest));
			let l_sha = format!("sha256:{:x}", Sha256::digest(&layer));
			let blobs = MapBlobs(BTreeMap::from([
				(m_sha.clone(), manifest),
				(l_sha.clone(), layer),
			]));
			let op = Uuid::new_v4();
			let result = inspector
				.inspect_image(
					outside,
					InspectImageRequest {
						operation: op,
						image_digest: m_sha.clone(),
						platforms: vec![PlatformTarget {
							os: "linux".into(),
							arch: "amd64".into(),
							manifest_digest: m_sha.clone(),
							layer_digests: vec![l_sha.clone()],
						}],
						files: true,
						inventory: true,
						priority: 1,
					},
					&blobs,
				)
				.await
				.unwrap();
			assert_eq!(result.platforms.len(), 1);
			assert_eq!(
				result.platforms[0].sbom_json.as_deref(),
				Some(sbom.as_slice())
			);
			assert_eq!(result.platforms[0].matches[0].severity, Severity::High);
			assert!(state.lock().unwrap().deleted.contains(&op));

			// Rematch uses SBOM only without uploading blobs.
			let rematch = inspector.rematch(outside, sbom.clone()).await.unwrap();
			assert_eq!(rematch.advisories.version, "adv-2");
			assert_eq!(rematch.matches[0].id, "CVE-2026-9999");

			// File scan detects malware.
			let payload = b"eicar".to_vec();
			let f_sha = format!("{:x}", Sha256::digest(&payload));
			let file_res = inspector
				.inspect_file(outside, &f_sha, payload)
				.await
				.unwrap();
			assert!(matches!(file_res.scan.verdict, FileVerdict::Malware { .. }));

			// 429 maps to Unavailable and cleans up operation.
			state.lock().unwrap().busy = true;
			let op2 = Uuid::new_v4();
			let err = inspector
				.inspect_image(
					outside,
					InspectImageRequest {
						operation: op2,
						image_digest: m_sha.clone(),
						platforms: vec![PlatformTarget {
							os: "linux".into(),
							arch: "amd64".into(),
							manifest_digest: m_sha,
							layer_digests: vec![l_sha],
						}],
						files: true,
						inventory: true,
						priority: 1,
					},
					&blobs,
				)
				.await
				.unwrap_err();
			assert!(matches!(err, Error::Unavailable(_)));
			assert!(state.lock().unwrap().deleted.contains(&op2));
		})
		.await;
	}
}
