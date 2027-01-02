//! HTTP API and slot-scheduled execution engine for `aidash-inspector serve`.
use crate::{
	archive, auth, clamd,
	config::InspectorConfig,
	feeds::FeedsStatusFile,
	tools::{self, normalize_sha256},
};
use aidash_runner_protocol::inspection::{
	FeedInfo, FileInspectRequest, FileInspectResponse, FileScanResultWire, FileScanVerdictWire,
	INSPECTION_PROTOCOL, InspectPollResponse, InspectRequest, InspectResult, InspectedComponent,
	InspectorProviderInfo, InspectorSlots, InspectorStatus, PlatformInspectResult, RematchResponse,
	UNKNOWN_LICENSE,
};
use anyhow::{Context, Result};
use axum::{
	Json, Router,
	body::Body,
	extract::{DefaultBodyLimit, Path as AxumPath, Query, State},
	http::{HeaderMap, StatusCode, header},
	response::{IntoResponse, Response},
	routing::{get, post, put},
};
use http_body_util::BodyExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU32, Ordering},
	},
	time::Duration,
};
use tokio::{fs, io::AsyncWriteExt, net::TcpListener, sync::RwLock, task::AbortHandle};
use uuid::Uuid;

pub struct SlotPool {
	total: u32,
	reserved: u32,
	busy: AtomicU32,
	guard: Mutex<()>,
}

impl SlotPool {
	pub fn new(total: u32, reserved: u32) -> Self {
		Self {
			total,
			reserved,
			busy: AtomicU32::new(0),
			guard: Mutex::new(()),
		}
	}

	pub fn total(&self) -> u32 {
		self.total
	}

	pub fn busy(&self) -> u32 {
		self.busy.load(Ordering::Acquire)
	}

	/// Acquire one slot. Only `priority == 0` (emergency) may use reserved slots;
	/// `priority > 0` is capped at `total - reserved`.
	pub fn try_acquire(self: &Arc<Self>, priority: u8) -> Option<SlotGuard> {
		let _lock = self.guard.lock().expect("slot pool lock poisoned");
		let limit = if priority == 0 {
			self.total
		} else {
			self.total.saturating_sub(self.reserved)
		};
		let current = self.busy.load(Ordering::Acquire);
		if current >= limit {
			return None;
		}
		self.busy.store(current + 1, Ordering::Release);
		Some(SlotGuard {
			pool: Arc::clone(self),
		})
	}
}

pub struct SlotGuard {
	pool: Arc<SlotPool>,
}

impl Drop for SlotGuard {
	fn drop(&mut self) {
		let _lock = self.pool.guard.lock().expect("slot pool lock poisoned");
		let current = self.pool.busy.load(Ordering::Acquire);
		if current > 0 {
			self.pool.busy.store(current - 1, Ordering::Release);
		}
	}
}

#[derive(Clone, Debug)]
enum OperationState {
	Staging,
	Running,
	Done(InspectResult),
	Failed(String),
}

struct OperationRecord {
	state: OperationState,
	request: Option<InspectRequest>,
	blobs: HashMap<String, u64>,
	abort: Option<AbortHandle>,
}

impl OperationRecord {
	fn new_staging() -> Self {
		Self {
			state: OperationState::Staging,
			request: None,
			blobs: HashMap::new(),
			abort: None,
		}
	}

	fn total_uploaded_bytes(&self) -> u64 {
		self.blobs.values().copied().sum()
	}
}

pub struct InspectorService {
	cfg: InspectorConfig,
	slots: Arc<SlotPool>,
	operations: RwLock<HashMap<String, OperationRecord>>,
	feed_status: RwLock<FeedsStatusFile>,
	http: reqwest::Client,
}

impl InspectorService {
	pub fn new(cfg: InspectorConfig) -> Result<Arc<Self>> {
		cfg.validate()?;
		std::fs::create_dir_all(cfg.work_dir.join("ops"))
			.context("create inspector ops work directory")?;
		std::fs::create_dir_all(cfg.work_dir.join("files"))
			.context("create inspector files work directory")?;
		let slots = Arc::new(SlotPool::new(cfg.slots, cfg.reserved_slots));
		let http = reqwest::Client::builder()
			.timeout(Duration::from_secs(15))
			.build()
			.context("build inspector feed status HTTP client")?;
		Ok(Arc::new(Self {
			cfg,
			slots,
			operations: RwLock::new(HashMap::new()),
			feed_status: RwLock::new(FeedsStatusFile::default()),
			http,
		}))
	}

	pub fn config(&self) -> &InspectorConfig {
		&self.cfg
	}

	pub fn router(self: Arc<Self>) -> Router {
		Router::new()
			.route("/v1/status", get(handle_status))
			.route(
				"/v1/inspections/{operation}/blobs/{sha256}",
				put(handle_put_blob).layer(DefaultBodyLimit::disable()),
			)
			.route(
				"/v1/inspections/{operation}",
				post(handle_start_inspection)
					.get(handle_poll_inspection)
					.delete(handle_delete_inspection),
			)
			.route(
				"/v1/inspections/{operation}/sbom/{platform}",
				get(handle_get_sbom),
			)
			.route(
				"/v1/matches",
				post(handle_rematch).layer(DefaultBodyLimit::disable()),
			)
			.route(
				"/v1/files/{sha256}",
				put(handle_put_file)
					.post(handle_inspect_file)
					.layer(DefaultBodyLimit::disable()),
			)
			.with_state(self)
	}

	/// Fetch feed metadata (`checked_at`, versions) from the configured `feeds` service.
	pub async fn refresh_feed_status_once(&self) {
		let Some(base) = &self.cfg.feeds_url else {
			return;
		};
		let url = format!("{base}/feeds/status.json");
		if let Ok(resp) = self.http.get(&url).send().await
			&& resp.status().is_success()
			&& let Ok(parsed) = resp.json::<FeedsStatusFile>().await
		{
			*self.feed_status.write().await = parsed;
		}
	}

	pub async fn current_feeds(&self) -> (FeedInfo, FeedInfo) {
		let cached = self.feed_status.read().await.clone();

		let mut advisories = tools::query_grype_db_status(&self.cfg)
			.await
			.unwrap_or_else(|| FeedInfo {
				version: cached
					.grype
					.version
					.clone()
					.unwrap_or_else(|| "unknown".into()),
				built_at: cached.grype.built_at.clone(),
				checked_at: cached.grype.checked_at.clone(),
			});
		if advisories.checked_at.is_none() {
			advisories.checked_at = cached.grype.checked_at.clone();
		}
		if advisories.built_at.is_none() {
			advisories.built_at = cached.grype.built_at.clone();
		}

		let mut rules = clamd::query_version(&self.cfg.clamd_socket, Duration::from_secs(5))
			.await
			.or_else(|| clamd::read_db_dir_info(&self.cfg.clamav_db_dir))
			.unwrap_or_else(|| FeedInfo {
				version: cached
					.clamav
					.version
					.clone()
					.unwrap_or_else(|| "unknown".into()),
				built_at: cached.clamav.built_at.clone(),
				checked_at: cached.clamav.checked_at.clone(),
			});
		if rules.checked_at.is_none() {
			rules.checked_at = cached.clamav.checked_at.clone();
		}
		if rules.built_at.is_none() {
			rules.built_at = cached.clamav.built_at.clone();
		}

		(advisories, rules)
	}

	fn op_dir(&self, operation: &str) -> PathBuf {
		self.cfg.work_dir.join("ops").join(operation)
	}

	fn op_blobs_dir(&self, operation: &str) -> PathBuf {
		self.op_dir(operation).join("blobs")
	}

	fn op_sboms_dir(&self, operation: &str) -> PathBuf {
		self.op_dir(operation).join("sboms")
	}

	fn staged_file_path(&self, sha256_hex: &str) -> PathBuf {
		self.cfg.work_dir.join("files").join(sha256_hex)
	}
}

pub async fn serve_inspector(
	listener: TcpListener,
	auth: auth::Auth,
	service: Arc<InspectorService>,
) -> Result<()> {
	let router = service.router();
	auth::serve(listener, auth, router).await
}

fn is_safe_segment(value: &str) -> bool {
	!value.is_empty()
		&& value.len() <= 128
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_safe_platform_part(value: &str) -> bool {
	!value.is_empty()
		&& value.len() <= 64
		&& value
			.bytes()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
	let msg = message.into();
	(status, Json(serde_json::json!({ "error": msg }))).into_response()
}

async fn handle_status(State(svc): State<Arc<InspectorService>>) -> Response {
	let (advisories, rules) = svc.current_feeds().await;
	let status = InspectorStatus {
		protocol: INSPECTION_PROTOCOL.into(),
		provider: InspectorProviderInfo {
			name: svc.cfg.provider_name.clone(),
			version: svc.cfg.provider_version.clone(),
		},
		advisories,
		rules,
		slots: InspectorSlots {
			total: svc.slots.total(),
			busy: svc.slots.busy(),
		},
	};
	(StatusCode::OK, Json(status)).into_response()
}

enum StreamWriteError {
	PayloadTooLarge(String),
	DigestMismatch { expected: String, actual: String },
	Io(String),
}

async fn stream_body_verified(
	mut body: Body,
	dest_dir: &Path,
	dest_path: &Path,
	expected_hex: &str,
	single_limit: u64,
	remaining_budget: u64,
) -> std::result::Result<u64, StreamWriteError> {
	fs::create_dir_all(dest_dir)
		.await
		.map_err(|e| StreamWriteError::Io(format!("create directory failed: {e}")))?;
	let tmp_path = dest_dir.join(format!(".tmp-{}", Uuid::new_v4()));
	let mut file = fs::File::create(&tmp_path)
		.await
		.map_err(|e| StreamWriteError::Io(format!("create temp file failed: {e}")))?;

	let effective_limit = single_limit.min(remaining_budget);
	let mut hasher = Sha256::new();
	let mut written: u64 = 0;

	while let Some(frame_res) = body.frame().await {
		let frame = match frame_res {
			Ok(frame) => frame,
			Err(err) => {
				let _ = fs::remove_file(&tmp_path).await;
				return Err(StreamWriteError::Io(format!("stream read error: {err}")));
			}
		};
		let Ok(chunk) = frame.into_data() else {
			continue;
		};
		written = written.saturating_add(chunk.len() as u64);
		if written > effective_limit {
			let _ = fs::remove_file(&tmp_path).await;
			return Err(StreamWriteError::PayloadTooLarge(format!(
				"blob exceeds compressed size limit ({effective_limit} bytes)"
			)));
		}
		hasher.update(&chunk);
		if let Err(err) = file.write_all(&chunk).await {
			let _ = fs::remove_file(&tmp_path).await;
			return Err(StreamWriteError::Io(format!(
				"write temp file failed: {err}"
			)));
		}
	}

	if let Err(err) = file.flush().await {
		let _ = fs::remove_file(&tmp_path).await;
		return Err(StreamWriteError::Io(format!(
			"flush temp file failed: {err}"
		)));
	}
	drop(file);

	let actual = hex::encode(hasher.finalize());
	if actual != expected_hex {
		let _ = fs::remove_file(&tmp_path).await;
		return Err(StreamWriteError::DigestMismatch {
			expected: expected_hex.to_owned(),
			actual,
		});
	}

	if let Err(err) = fs::rename(&tmp_path, dest_path).await {
		let _ = fs::remove_file(&tmp_path).await;
		return Err(StreamWriteError::Io(format!("commit blob failed: {err}")));
	}
	Ok(written)
}

async fn handle_put_blob(
	State(svc): State<Arc<InspectorService>>,
	AxumPath((operation, sha256)): AxumPath<(String, String)>,
	body: Body,
) -> Response {
	if !is_safe_segment(&operation) {
		return error_response(StatusCode::BAD_REQUEST, "invalid operation id");
	}
	let expected_hex = match normalize_sha256(&sha256) {
		Ok(hex) => hex,
		Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
	};

	// Allow up to 2x per-platform compressed cap across an operation (amd64 + arm64),
	// while capping every individual blob at the per-platform compressed cap.
	let op_cap = svc.cfg.max_compressed_bytes_per_platform.saturating_mul(2);
	let existing_bytes = {
		let ops = svc.operations.read().await;
		ops.get(&operation).map_or(0, |op| {
			op.total_uploaded_bytes()
				.saturating_sub(op.blobs.get(&expected_hex).copied().unwrap_or(0))
		})
	};
	if existing_bytes >= op_cap {
		return error_response(
			StatusCode::PAYLOAD_TOO_LARGE,
			"operation compressed blob budget exceeded",
		);
	}
	let remaining = op_cap.saturating_sub(existing_bytes);

	let blobs_dir = svc.op_blobs_dir(&operation);
	let dest_path = blobs_dir.join(&expected_hex);

	let written = match stream_body_verified(
		body,
		&blobs_dir,
		&dest_path,
		&expected_hex,
		svc.cfg.max_compressed_bytes_per_platform,
		remaining,
	)
	.await
	{
		Ok(written) => written,
		Err(StreamWriteError::PayloadTooLarge(msg)) => {
			return error_response(StatusCode::PAYLOAD_TOO_LARGE, msg);
		}
		Err(StreamWriteError::DigestMismatch { expected, actual }) => {
			return error_response(
				StatusCode::UNPROCESSABLE_ENTITY,
				format!("sha256 mismatch: expected {expected}, got {actual}"),
			);
		}
		Err(StreamWriteError::Io(msg)) => {
			return error_response(StatusCode::INTERNAL_SERVER_ERROR, msg);
		}
	};

	let mut ops = svc.operations.write().await;
	let record = ops
		.entry(operation)
		.or_insert_with(OperationRecord::new_staging);
	record.blobs.insert(expected_hex, written);

	StatusCode::NO_CONTENT.into_response()
}

async fn handle_start_inspection(
	State(svc): State<Arc<InspectorService>>,
	AxumPath(operation): AxumPath<String>,
	Json(req): Json<InspectRequest>,
) -> Response {
	if !is_safe_segment(&operation) {
		return error_response(StatusCode::BAD_REQUEST, "invalid operation id");
	}
	if normalize_sha256(&req.image_digest).is_err() {
		return error_response(StatusCode::BAD_REQUEST, "invalid image_digest");
	}
	if req.platforms.is_empty() {
		return error_response(StatusCode::BAD_REQUEST, "platforms must not be empty");
	}
	for platform in &req.platforms {
		if !is_safe_platform_part(&platform.os) || !is_safe_platform_part(&platform.arch) {
			return error_response(StatusCode::BAD_REQUEST, "invalid platform os/arch");
		}
		if normalize_sha256(&platform.manifest_digest).is_err() {
			return error_response(StatusCode::BAD_REQUEST, "invalid manifest_digest");
		}
		for layer in &platform.layer_digests {
			if normalize_sha256(layer).is_err() {
				return error_response(StatusCode::BAD_REQUEST, "invalid layer_digest");
			}
		}
	}

	let mut ops = svc.operations.write().await;
	if let Some(existing) = ops.get(&operation)
		&& let Some(prev_req) = &existing.request
	{
		if prev_req == &req {
			return StatusCode::ACCEPTED.into_response();
		}
		return error_response(
			StatusCode::CONFLICT,
			"operation already started with different parameters",
		);
	}

	let Some(slot_guard) = svc.slots.try_acquire(req.priority) else {
		return error_response(
			StatusCode::TOO_MANY_REQUESTS,
			"no inspection slots available for requested priority",
		);
	};

	let record = ops
		.entry(operation.clone())
		.or_insert_with(OperationRecord::new_staging);
	record.request = Some(req.clone());
	record.state = OperationState::Running;

	let svc_bg = Arc::clone(&svc);
	let op_bg = operation.clone();
	let handle = tokio::spawn(async move {
		let _slot = slot_guard;
		let outcome = execute_inspection(&svc_bg, &op_bg, &req).await;
		let mut ops = svc_bg.operations.write().await;
		if let Some(entry) = ops.get_mut(&op_bg) {
			entry.abort = None;
			entry.state = match outcome {
				Ok(result) => OperationState::Done(result),
				Err(err) => OperationState::Failed(err.to_string()),
			};
		}
	});
	record.abort = Some(handle.abort_handle());

	StatusCode::ACCEPTED.into_response()
}

async fn execute_inspection(
	svc: &InspectorService,
	operation: &str,
	req: &InspectRequest,
) -> Result<InspectResult> {
	let blobs_dir = svc.op_blobs_dir(operation);
	let sboms_dir = svc.op_sboms_dir(operation);
	fs::create_dir_all(&sboms_dir).await?;

	let mut platform_results = Vec::with_capacity(req.platforms.len());
	let mut observed_advisory_db: Option<FeedInfo> = None;

	for platform in &req.platforms {
		let manifest_hex = normalize_sha256(&platform.manifest_digest)?;
		let manifest_path = blobs_dir.join(&manifest_hex);

		let mut missing: Vec<String> = Vec::new();
		if !manifest_path.is_file() {
			missing.push(format!("manifest {manifest_hex}"));
		}
		let mut layer_paths = Vec::with_capacity(platform.layer_digests.len());
		let mut compressed_total: u64 = manifest_path.metadata().map(|m| m.len()).unwrap_or(0);

		if manifest_path.is_file()
			&& let Ok(bytes) = fs::read(&manifest_path).await
			&& let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes)
			&& let Some(cfg_digest) = json
				.get("config")
				.and_then(|c| c.get("digest"))
				.and_then(serde_json::Value::as_str)
			&& let Ok(cfg_hex) = normalize_sha256(cfg_digest)
		{
			let cfg_path = blobs_dir.join(&cfg_hex);
			if let Ok(meta) = cfg_path.metadata() {
				compressed_total = compressed_total.saturating_add(meta.len());
			}
		}

		for layer in &platform.layer_digests {
			let hex = normalize_sha256(layer)?;
			let path = blobs_dir.join(&hex);
			if !path.is_file() {
				missing.push(format!("layer {hex}"));
			} else {
				compressed_total =
					compressed_total.saturating_add(path.metadata().map(|m| m.len()).unwrap_or(0));
				layer_paths.push(path);
			}
		}

		if !missing.is_empty() {
			platform_results.push(PlatformInspectResult {
				os: platform.os.clone(),
				arch: platform.arch.clone(),
				sbom_sha256: None,
				sbom_bytes: None,
				components: Vec::new(),
				matches: Vec::new(),
				scan: FileScanResultWire {
					verdict: FileScanVerdictWire::Incomplete {
						reason: format!("missing platform blobs: {}", missing.join(", ")),
					},
					files: 0,
					bytes: 0,
				},
			});
			continue;
		}

		if compressed_total > svc.cfg.max_compressed_bytes_per_platform {
			platform_results.push(PlatformInspectResult {
				os: platform.os.clone(),
				arch: platform.arch.clone(),
				sbom_sha256: None,
				sbom_bytes: None,
				components: Vec::new(),
				matches: Vec::new(),
				scan: FileScanResultWire {
					verdict: FileScanVerdictWire::Incomplete {
						reason: format!(
							"compressed platform size ({compressed_total}) exceeds limit ({})",
							svc.cfg.max_compressed_bytes_per_platform
						),
					},
					files: 0,
					bytes: 0,
				},
			});
			continue;
		}

		let mut sbom_sha256 = None;
		let mut sbom_bytes = None;
		let mut components = Vec::new();
		let mut matches = Vec::new();

		if req.inventory {
			let oci_tmp =
				tempfile::tempdir_in(svc.op_dir(operation)).context("create temporary oci-dir")?;
			tools::build_platform_oci_dir(&blobs_dir, platform, oci_tmp.path())?;
			let syft_bytes = tools::run_syft_oci_dir(&svc.cfg, oci_tmp.path()).await?;
			let digest = hex::encode(Sha256::digest(&syft_bytes));
			let sbom_file = sboms_dir.join(format!("{}-{}.json", platform.os, platform.arch));
			write_atomic(&sbom_file, &syft_bytes).await?;
			components = tools::parse_syft_json(&syft_bytes)?;
			sbom_sha256 = Some(digest);
			sbom_bytes = Some(syft_bytes.len() as u64);

			let grype_bytes = tools::run_grype_sbom(&svc.cfg, &sbom_file).await?;
			let (parsed_matches, db_info) = tools::parse_grype_json(&grype_bytes)?;
			matches = parsed_matches;
			if db_info.is_some() {
				observed_advisory_db = db_info;
			}
		}

		let scan = if req.files {
			let socket = svc.cfg.clamd_socket.clone();
			let max_uncompressed = svc.cfg.max_uncompressed_bytes_per_platform;
			let max_file = svc.cfg.max_file_bytes;
			let timeout = svc.cfg.clamd_timeout;
			tokio::task::spawn_blocking(move || {
				archive::scan_platform_layers(
					&layer_paths,
					&socket,
					max_uncompressed,
					max_file,
					timeout,
				)
			})
			.await
			.context("layer file scan task panicked")?
		} else {
			FileScanResultWire {
				verdict: FileScanVerdictWire::NotScanned,
				files: 0,
				bytes: 0,
			}
		};

		platform_results.push(PlatformInspectResult {
			os: platform.os.clone(),
			arch: platform.arch.clone(),
			sbom_sha256,
			sbom_bytes,
			components,
			matches,
			scan,
		});
	}

	let (mut advisories, rules) = svc.current_feeds().await;
	if let Some(obs) = observed_advisory_db {
		advisories.version = obs.version;
		if obs.built_at.is_some() {
			advisories.built_at = obs.built_at;
		}
	}

	Ok(InspectResult {
		platforms: platform_results,
		advisories,
		rules,
	})
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
	let parent = path.parent().context("missing parent directory")?;
	fs::create_dir_all(parent).await?;
	let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
	let mut file = fs::File::create(&tmp).await?;
	file.write_all(bytes).await?;
	file.sync_all().await?;
	drop(file);
	fs::rename(&tmp, path).await?;
	Ok(())
}

async fn handle_poll_inspection(
	State(svc): State<Arc<InspectorService>>,
	AxumPath(operation): AxumPath<String>,
) -> Response {
	if !is_safe_segment(&operation) {
		return error_response(StatusCode::BAD_REQUEST, "invalid operation id");
	}
	let ops = svc.operations.read().await;
	let Some(record) = ops.get(&operation) else {
		return error_response(StatusCode::NOT_FOUND, "operation not found");
	};
	let response = match &record.state {
		OperationState::Staging => {
			return error_response(StatusCode::NOT_FOUND, "inspection not started");
		}
		OperationState::Running => InspectPollResponse {
			state: "running".into(),
			result: None,
			error: None,
		},
		OperationState::Done(result) => InspectPollResponse {
			state: "done".into(),
			result: Some(result.clone()),
			error: None,
		},
		OperationState::Failed(err) => InspectPollResponse {
			state: "failed".into(),
			result: None,
			error: Some(err.clone()),
		},
	};
	(StatusCode::OK, Json(response)).into_response()
}

async fn handle_get_sbom(
	State(svc): State<Arc<InspectorService>>,
	AxumPath((operation, platform)): AxumPath<(String, String)>,
) -> Response {
	if !is_safe_segment(&operation) || !is_safe_segment(&platform) {
		return error_response(StatusCode::BAD_REQUEST, "invalid operation or platform");
	}
	let path = svc
		.op_sboms_dir(&operation)
		.join(format!("{platform}.json"));
	match fs::read(&path).await {
		Ok(bytes) => (
			StatusCode::OK,
			[(header::CONTENT_TYPE, "application/json")],
			bytes,
		)
			.into_response(),
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
			error_response(StatusCode::NOT_FOUND, "sbom not found")
		}
		Err(err) => error_response(
			StatusCode::INTERNAL_SERVER_ERROR,
			format!("failed to read sbom: {err}"),
		),
	}
}

async fn handle_delete_inspection(
	State(svc): State<Arc<InspectorService>>,
	AxumPath(operation): AxumPath<String>,
) -> Response {
	if !is_safe_segment(&operation) {
		return error_response(StatusCode::BAD_REQUEST, "invalid operation id");
	}
	let removed = {
		let mut ops = svc.operations.write().await;
		ops.remove(&operation)
	};
	if let Some(record) = removed
		&& let Some(abort) = record.abort
	{
		abort.abort();
	}
	let op_dir = svc.op_dir(&operation);
	if let Err(err) = fs::remove_dir_all(&op_dir).await
		&& err.kind() != std::io::ErrorKind::NotFound
	{
		tracing::warn!(%err, operation, "failed to remove inspection workspace");
	}
	StatusCode::NO_CONTENT.into_response()
}

async fn handle_rematch(State(svc): State<Arc<InspectorService>>, mut body: Body) -> Response {
	let mut buf = Vec::new();
	while let Some(frame_res) = body.frame().await {
		let frame = match frame_res {
			Ok(frame) => frame,
			Err(err) => {
				return error_response(
					StatusCode::BAD_REQUEST,
					format!("failed to read SBOM body: {err}"),
				);
			}
		};
		let Ok(chunk) = frame.into_data() else {
			continue;
		};
		if buf.len().saturating_add(chunk.len()) > svc.cfg.max_rematch_bytes {
			return error_response(
				StatusCode::PAYLOAD_TOO_LARGE,
				format!(
					"SBOM payload exceeds {} bytes limit",
					svc.cfg.max_rematch_bytes
				),
			);
		}
		buf.extend_from_slice(&chunk);
	}

	if serde_json::from_slice::<serde_json::Value>(&buf).is_err() {
		return error_response(StatusCode::BAD_REQUEST, "body must be valid Syft SBOM JSON");
	}

	let tmp_dir = match tempfile::tempdir_in(&svc.cfg.work_dir) {
		Ok(dir) => dir,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("create rematch tempdir failed: {err}"),
			);
		}
	};
	let sbom_path = tmp_dir.path().join("sbom.json");
	if let Err(err) = fs::write(&sbom_path, &buf).await {
		return error_response(
			StatusCode::INTERNAL_SERVER_ERROR,
			format!("write rematch sbom failed: {err}"),
		);
	}

	let grype_out = match tools::run_grype_sbom(&svc.cfg, &sbom_path).await {
		Ok(out) => out,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("grype rematch failed: {err}"),
			);
		}
	};
	let (matches, db_info) = match tools::parse_grype_json(&grype_out) {
		Ok(parsed) => parsed,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("parse grype output failed: {err}"),
			);
		}
	};
	let (mut advisories, _) = svc.current_feeds().await;
	if let Some(obs) = db_info {
		advisories.version = obs.version;
		if obs.built_at.is_some() {
			advisories.built_at = obs.built_at;
		}
	}

	(
		StatusCode::OK,
		Json(RematchResponse {
			matches,
			advisories,
		}),
	)
		.into_response()
}

#[derive(Debug, Default, Deserialize)]
struct FileInspectQuery {
	ecosystem: Option<String>,
	name: Option<String>,
	version: Option<String>,
	source: Option<String>,
}

async fn handle_put_file(
	State(svc): State<Arc<InspectorService>>,
	AxumPath(sha256): AxumPath<String>,
	body: Body,
) -> Response {
	let expected_hex = match normalize_sha256(&sha256) {
		Ok(hex) => hex,
		Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
	};
	let files_dir = svc.cfg.work_dir.join("files");
	let dest_path = svc.staged_file_path(&expected_hex);
	match stream_body_verified(
		body,
		&files_dir,
		&dest_path,
		&expected_hex,
		svc.cfg.max_compressed_bytes_per_platform,
		svc.cfg.max_compressed_bytes_per_platform,
	)
	.await
	{
		Ok(_) => StatusCode::NO_CONTENT.into_response(),
		Err(StreamWriteError::PayloadTooLarge(msg)) => {
			error_response(StatusCode::PAYLOAD_TOO_LARGE, msg)
		}
		Err(StreamWriteError::DigestMismatch { expected, actual }) => error_response(
			StatusCode::UNPROCESSABLE_ENTITY,
			format!("sha256 mismatch: expected {expected}, got {actual}"),
		),
		Err(StreamWriteError::Io(msg)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, msg),
	}
}

async fn handle_inspect_file(
	State(svc): State<Arc<InspectorService>>,
	AxumPath(sha256): AxumPath<String>,
	Query(query): Query<FileInspectQuery>,
	headers: HeaderMap,
	body: Body,
) -> Response {
	let expected_hex = match normalize_sha256(&sha256) {
		Ok(hex) => hex,
		Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
	};

	let is_json = headers
		.get(header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));

	let mut cleanup_guard: Option<tempfile::TempDir> = None;
	let (target_path, meta) = if is_json {
		let bytes = match body.collect().await {
			Ok(collected) => collected.to_bytes(),
			Err(err) => {
				return error_response(
					StatusCode::BAD_REQUEST,
					format!("read request body failed: {err}"),
				);
			}
		};
		let req: FileInspectRequest = match serde_json::from_slice(&bytes) {
			Ok(req) => req,
			Err(err) => {
				return error_response(
					StatusCode::BAD_REQUEST,
					format!("invalid FileInspectRequest JSON: {err}"),
				);
			}
		};
		match normalize_sha256(&req.sha256) {
			Ok(body_hex) if body_hex == expected_hex => {}
			Ok(body_hex) => {
				return error_response(
					StatusCode::UNPROCESSABLE_ENTITY,
					format!("body sha256 ({body_hex}) does not match path ({expected_hex})"),
				);
			}
			Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
		}
		let staged = svc.staged_file_path(&expected_hex);
		if !staged.is_file() {
			return error_response(
				StatusCode::NOT_FOUND,
				format!("file blob {expected_hex} not uploaded"),
			);
		}
		(staged, req)
	} else {
		let tmp_dir = match tempfile::tempdir_in(&svc.cfg.work_dir) {
			Ok(dir) => dir,
			Err(err) => {
				return error_response(
					StatusCode::INTERNAL_SERVER_ERROR,
					format!("create file inspect tempdir failed: {err}"),
				);
			}
		};
		let dest_path = tmp_dir.path().join(&expected_hex);
		if let Err(err) = stream_body_verified(
			body,
			tmp_dir.path(),
			&dest_path,
			&expected_hex,
			svc.cfg.max_compressed_bytes_per_platform,
			svc.cfg.max_compressed_bytes_per_platform,
		)
		.await
		{
			return match err {
				StreamWriteError::PayloadTooLarge(msg) => {
					error_response(StatusCode::PAYLOAD_TOO_LARGE, msg)
				}
				StreamWriteError::DigestMismatch { expected, actual } => error_response(
					StatusCode::UNPROCESSABLE_ENTITY,
					format!("sha256 mismatch: expected {expected}, got {actual}"),
				),
				StreamWriteError::Io(msg) => error_response(StatusCode::INTERNAL_SERVER_ERROR, msg),
			};
		}
		cleanup_guard = Some(tmp_dir);
		let header_val = |name: &str| {
			headers
				.get(name)
				.and_then(|v| v.to_str().ok())
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.map(str::to_owned)
		};
		let req = FileInspectRequest {
			sha256: expected_hex.clone(),
			ecosystem: query.ecosystem.or_else(|| header_val("x-aidash-ecosystem")),
			name: query.name.or_else(|| header_val("x-aidash-name")),
			version: query.version.or_else(|| header_val("x-aidash-version")),
			source: query.source.or_else(|| header_val("x-aidash-source")),
		};
		(dest_path, req)
	};

	// Scan file with clamd.
	let scan_path = target_path.clone();
	let socket = svc.cfg.clamd_socket.clone();
	let max_uncompressed = svc.cfg.max_uncompressed_bytes_per_platform;
	let max_file = svc.cfg.max_file_bytes;
	let clamd_timeout = svc.cfg.clamd_timeout;
	let scan = match tokio::task::spawn_blocking(move || {
		archive::scan_single_file(
			&scan_path,
			&socket,
			max_uncompressed,
			max_file,
			clamd_timeout,
		)
	})
	.await
	{
		Ok(scan) => scan,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("file scan task failed: {err}"),
			);
		}
	};

	// Generate SBOM with syft and match advisories with grype.
	let syft_bytes = match tools::run_syft_file(&svc.cfg, &target_path).await {
		Ok(bytes) => bytes,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("syft file scan failed: {err}"),
			);
		}
	};
	let mut components = match tools::parse_syft_json(&syft_bytes) {
		Ok(c) => c,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("parse syft output failed: {err}"),
			);
		}
	};
	if components.is_empty()
		&& let (Some(name), Some(version)) = (meta.name.clone(), meta.version.clone())
	{
		components.push(InspectedComponent {
			ecosystem: meta.ecosystem.clone().unwrap_or_else(|| "unknown".into()),
			name,
			version,
			purl: None,
			source: meta.source.clone(),
			licenses: vec![UNKNOWN_LICENSE.to_owned()],
		});
	} else if let Some(src) = &meta.source {
		for comp in &mut components {
			if comp.source.is_none() {
				comp.source = Some(src.clone());
			}
		}
	}

	let sbom_tmp = match tempfile::tempdir_in(&svc.cfg.work_dir) {
		Ok(dir) => dir,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("create sbom tempdir failed: {err}"),
			);
		}
	};
	let sbom_path = sbom_tmp.path().join("file-sbom.json");
	if let Err(err) = fs::write(&sbom_path, &syft_bytes).await {
		return error_response(
			StatusCode::INTERNAL_SERVER_ERROR,
			format!("write file sbom failed: {err}"),
		);
	}
	let grype_bytes = match tools::run_grype_sbom(&svc.cfg, &sbom_path).await {
		Ok(bytes) => bytes,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("grype file scan failed: {err}"),
			);
		}
	};
	let (matches, db_info) = match tools::parse_grype_json(&grype_bytes) {
		Ok(parsed) => parsed,
		Err(err) => {
			return error_response(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("parse grype output failed: {err}"),
			);
		}
	};
	let (mut advisories, rules) = svc.current_feeds().await;
	if let Some(obs) = db_info {
		advisories.version = obs.version;
		if obs.built_at.is_some() {
			advisories.built_at = obs.built_at;
		}
	}

	drop(cleanup_guard);

	(
		StatusCode::OK,
		Json(FileInspectResponse {
			components,
			matches,
			scan,
			advisories,
			rules,
		}),
	)
		.into_response()
}
