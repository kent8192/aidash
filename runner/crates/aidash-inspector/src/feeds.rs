//! Upstream signature and advisory feed mirror (`aidash-inspector feeds`, port 8952).
//!
//! Mirrors ClamAV databases under `/clamav/*` and Grype v6 databases under `/grype/v6/*`.
//! Grype archives are always checksum-verified and durably written *before* atomically
//! updating `/grype/v6/latest.json` (`notes/adr0295/IN.md` §1b).
use crate::{auth, clamd, config::FeedsConfig, tools::normalize_sha256};
use anyhow::{Context, Result, bail, ensure};
use axum::{
	Json, Router,
	body::Body,
	extract::{Path as AxumPath, State},
	http::{StatusCode, header},
	response::{IntoResponse, Response},
	routing::get,
};
use chrono::Utc;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
	path::{Component, Path, PathBuf},
	process::Stdio,
	sync::Arc,
};
use tokio::{
	fs,
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
	process::Command,
	sync::RwLock,
};
use url::Url;
use uuid::Uuid;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedSyncEntry {
	#[serde(default)]
	pub version: Option<String>,
	#[serde(default)]
	pub built_at: Option<String>,
	#[serde(default)]
	pub checked_at: Option<String>,
	#[serde(default)]
	pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedsStatusFile {
	pub clamav: FeedSyncEntry,
	pub grype: FeedSyncEntry,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct GrypeLatestJson {
	#[serde(default)]
	status: Option<String>,
	#[serde(rename = "schemaVersion", default)]
	schema_version: Option<String>,
	#[serde(default)]
	built: Option<String>,
	path: String,
	checksum: String,
}

pub struct FeedsService {
	cfg: FeedsConfig,
	status: RwLock<FeedsStatusFile>,
	http: reqwest::Client,
}

impl FeedsService {
	pub fn new(cfg: FeedsConfig) -> Result<Arc<Self>> {
		std::fs::create_dir_all(cfg.data_dir.join("clamav"))
			.context("create clamav mirror directory")?;
		std::fs::create_dir_all(cfg.data_dir.join("grype").join("v6"))
			.context("create grype v6 mirror directory")?;
		let initial_status = std::fs::read(cfg.data_dir.join("status.json"))
			.ok()
			.and_then(|bytes| serde_json::from_slice::<FeedsStatusFile>(&bytes).ok())
			.unwrap_or_default();
		let http = reqwest::Client::builder()
			.timeout(cfg.request_timeout)
			.build()
			.context("build feeds HTTP client")?;
		Ok(Arc::new(Self {
			cfg,
			status: RwLock::new(initial_status),
			http,
		}))
	}

	pub fn router(self: Arc<Self>) -> Router {
		Router::new()
			.route("/clamav/{*path}", get(handle_clamav_file))
			.route("/grype/v6/{*path}", get(handle_grype_file))
			.route("/feeds/status.json", get(handle_feeds_status))
			.route("/healthz", get(handle_healthz))
			.with_state(self)
	}

	pub async fn sync_all_once(&self) {
		if self.cfg.enable_clamav
			&& let Err(err) = self.sync_clamav_once().await
		{
			tracing::warn!(%err, "ClamAV feed sync failed");
		}
		if self.cfg.enable_grype
			&& let Err(err) = self.sync_grype_once().await
		{
			tracing::warn!(%err, "Grype v6 feed sync failed");
		}
	}

	/// Mirror upstream Grype v6 `latest.json` and its checksum-verified archive.
	/// Never updates `latest.json` until the archive matches its declared SHA-256 and
	/// is durably placed on disk.
	pub async fn sync_grype_once(&self) -> Result<()> {
		let res = self.sync_grype_inner().await;
		if let Err(err) = &res {
			let mut st = self.status.write().await;
			st.grype.last_error = Some(err.to_string());
			let snapshot = st.clone();
			drop(st);
			let _ = self.persist_status(&snapshot).await;
		}
		res
	}

	async fn sync_grype_inner(&self) -> Result<()> {
		let upstream_url =
			Url::parse(&self.cfg.grype_upstream_url).context("parse grype upstream URL")?;
		let resp = self
			.http
			.get(upstream_url.clone())
			.send()
			.await
			.context("fetch grype latest.json")?;
		ensure!(
			resp.status().is_success(),
			"upstream grype latest.json returned {}",
			resp.status()
		);
		let latest_bytes = resp.bytes().await.context("read grype latest.json body")?;
		let latest: GrypeLatestJson =
			serde_json::from_slice(&latest_bytes).context("parse grype latest.json")?;

		let rel_archive = validate_relative_path(&latest.path)?;
		let expected_hex =
			normalize_sha256(&latest.checksum).context("invalid grype archive checksum")?;

		let grype_root = self.cfg.data_dir.join("grype").join("v6");
		let archive_dest = grype_root.join(&rel_archive);

		let already_valid = if archive_dest.is_file() {
			sha256_file(&archive_dest)
				.await
				.map(|actual| actual == expected_hex)
				.unwrap_or(false)
		} else {
			false
		};

		if !already_valid {
			let archive_url = upstream_url
				.join(&latest.path)
				.context("resolve grype archive URL relative to latest.json")?;
			let archive_resp = self
				.http
				.get(archive_url)
				.send()
				.await
				.context("fetch grype archive")?;
			ensure!(
				archive_resp.status().is_success(),
				"upstream grype archive returned {}",
				archive_resp.status()
			);

			let parent = archive_dest
				.parent()
				.context("invalid grype archive destination")?;
			fs::create_dir_all(parent).await?;
			let tmp_archive = parent.join(format!(".tmp-{}", Uuid::new_v4()));
			let mut file = fs::File::create(&tmp_archive).await?;
			let mut hasher = Sha256::new();
			let mut stream = archive_resp.bytes_stream();
			while let Some(chunk_res) = stream.next().await {
				let chunk = match chunk_res {
					Ok(c) => c,
					Err(err) => {
						let _ = fs::remove_file(&tmp_archive).await;
						return Err(err).context("stream grype archive chunk");
					}
				};
				hasher.update(&chunk);
				if let Err(err) = file.write_all(&chunk).await {
					let _ = fs::remove_file(&tmp_archive).await;
					return Err(err).context("write grype archive temp file");
				}
			}
			file.sync_all().await?;
			drop(file);

			let actual_hex = hex::encode(hasher.finalize());
			if actual_hex != expected_hex {
				let _ = fs::remove_file(&tmp_archive).await;
				bail!("grype archive sha256 mismatch: expected {expected_hex}, got {actual_hex}");
			}

			// Step 1: commit verified archive first.
			fs::rename(&tmp_archive, &archive_dest)
				.await
				.context("commit verified grype archive")?;
		}

		// Step 2: atomically publish latest.json only after the verified archive is in place.
		let latest_dest = grype_root.join("latest.json");
		write_atomic(&latest_dest, &latest_bytes)
			.await
			.context("commit grype latest.json")?;

		// Prune older sibling archives to prevent unbounded growth in the mirror volume.
		prune_stale_grype_archives(&grype_root, &archive_dest).await;

		let checked_at = Utc::now().to_rfc3339();
		let version = format!("sha256:{expected_hex}");
		let built_at = latest.built.clone();

		let snapshot = {
			let mut st = self.status.write().await;
			st.grype = FeedSyncEntry {
				version: Some(version),
				built_at,
				checked_at: Some(checked_at),
				last_error: None,
			};
			st.clone()
		};
		self.persist_status(&snapshot).await?;
		Ok(())
	}

	/// Mirror ClamAV signature databases into `<data_dir>/clamav` via `freshclam`.
	pub async fn sync_clamav_once(&self) -> Result<()> {
		let res = self.sync_clamav_inner().await;
		if let Err(err) = &res {
			let mut st = self.status.write().await;
			st.clamav.last_error = Some(err.to_string());
			let snapshot = st.clone();
			drop(st);
			let _ = self.persist_status(&snapshot).await;
		}
		res
	}

	async fn sync_clamav_inner(&self) -> Result<()> {
		let clamav_dir = self.cfg.data_dir.join("clamav");
		fs::create_dir_all(&clamav_dir).await?;
		let conf_path = self.cfg.data_dir.join("freshclam.conf");
		let conf = render_freshclam_conf(&clamav_dir, self.cfg.clamav_mirror.as_deref());
		write_atomic(&conf_path, conf.as_bytes()).await?;

		let mut cmd = Command::new(&self.cfg.freshclam_bin);
		cmd.arg(format!("--config-file={}", conf_path.display()))
			.arg("--stdout")
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true);
		let child = cmd.spawn().context("spawn freshclam")?;
		let output = tokio::time::timeout(self.cfg.request_timeout, child.wait_with_output())
			.await
			.context("freshclam timed out")??;
		if !output.status.success() {
			let stderr = String::from_utf8_lossy(&output.stderr);
			let stdout = String::from_utf8_lossy(&output.stdout);
			bail!(
				"freshclam failed ({}): {} {}",
				output.status,
				stderr.trim(),
				stdout.trim()
			);
		}

		let info = clamd::read_db_dir_info(&clamav_dir);
		let checked_at = Utc::now().to_rfc3339();
		let snapshot = {
			let mut st = self.status.write().await;
			st.clamav = FeedSyncEntry {
				version: info.as_ref().map(|i| i.version.clone()),
				built_at: info.and_then(|i| i.built_at),
				checked_at: Some(checked_at),
				last_error: None,
			};
			st.clone()
		};
		self.persist_status(&snapshot).await?;
		Ok(())
	}

	async fn persist_status(&self, snapshot: &FeedsStatusFile) -> Result<()> {
		let bytes = serde_json::to_vec_pretty(snapshot)?;
		write_atomic(&self.cfg.data_dir.join("status.json"), &bytes).await
	}

	pub fn spawn_sync_loop(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
		let svc = Arc::clone(self);
		let interval = svc.cfg.sync_interval;
		tokio::spawn(async move {
			loop {
				svc.sync_all_once().await;
				tokio::time::sleep(interval).await;
			}
		})
	}
}

pub fn render_freshclam_conf(db_dir: &Path, private_mirror: Option<&str>) -> String {
	let mut conf = format!(
		"DatabaseDirectory {}\n\
Checks 24\n\
ScriptedUpdates yes\n\
Foreground yes\n\
LogTime yes\n",
		db_dir.display()
	);
	if let Some(mirror) = private_mirror {
		conf.push_str(&format!("PrivateMirror {mirror}\n"));
		conf.push_str("DNSDatabaseInfo no\n");
	} else {
		conf.push_str("DatabaseMirror database.clamav.net\n");
	}
	conf
}

pub async fn serve_feeds(
	listener: TcpListener,
	auth: auth::Auth,
	service: Arc<FeedsService>,
) -> Result<()> {
	let router = service.router();
	auth::serve(listener, auth, router).await
}

fn validate_relative_path(raw: &str) -> Result<PathBuf> {
	ensure!(!raw.is_empty(), "empty feed path");
	ensure!(
		!raw.contains('\\') && !raw.contains('\0'),
		"invalid feed path: {raw}"
	);
	let mut out = PathBuf::new();
	for comp in Path::new(raw).components() {
		match comp {
			Component::Normal(part) => {
				let s = part.to_str().context("non-utf8 feed path")?;
				ensure!(!s.starts_with('.'), "hidden feed path forbidden: {raw}");
				out.push(part);
			}
			_ => bail!("unsafe feed path: {raw}"),
		}
	}
	ensure!(!out.as_os_str().is_empty(), "empty relative feed path");
	Ok(out)
}

async fn sha256_file(path: &Path) -> Result<String> {
	let mut file = fs::File::open(path).await?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0u8; 64 * 1024];
	loop {
		let n = file.read(&mut buf).await?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
	}
	Ok(hex::encode(hasher.finalize()))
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

async fn prune_stale_grype_archives(root: &Path, keep: &Path) {
	let Ok(mut entries) = fs::read_dir(root).await else {
		return;
	};
	while let Ok(Some(entry)) = entries.next_entry().await {
		let path = entry.path();
		if path == keep || path.file_name().is_some_and(|n| n == "latest.json") {
			continue;
		}
		if path
			.file_name()
			.and_then(|n| n.to_str())
			.is_some_and(|n| n.starts_with(".tmp-"))
		{
			continue;
		}
		if path.is_file() {
			let _ = fs::remove_file(&path).await;
		}
	}
}

async fn serve_static_file(root: &Path, rel: &str) -> Response {
	let rel_path = match validate_relative_path(rel) {
		Ok(p) => p,
		Err(_) => return (StatusCode::BAD_REQUEST, "invalid path").into_response(),
	};
	let full = root.join(rel_path);
	let file = match fs::File::open(&full).await {
		Ok(f) => f,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
			return (StatusCode::NOT_FOUND, "not found").into_response();
		}
		Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response(),
	};
	let content_type = if full.extension().is_some_and(|ext| ext == "json") {
		"application/json"
	} else {
		"application/octet-stream"
	};
	let stream = futures::stream::try_unfold(file, |mut file| async move {
		let mut buf = vec![0u8; 64 * 1024];
		let n = file.read(&mut buf).await?;
		if n == 0 {
			Ok::<Option<(bytes::Bytes, fs::File)>, std::io::Error>(None)
		} else {
			buf.truncate(n);
			Ok(Some((bytes::Bytes::from(buf), file)))
		}
	});
	(
		StatusCode::OK,
		[(header::CONTENT_TYPE, content_type)],
		Body::from_stream(stream),
	)
		.into_response()
}

async fn handle_clamav_file(
	State(svc): State<Arc<FeedsService>>,
	AxumPath(path): AxumPath<String>,
) -> Response {
	serve_static_file(&svc.cfg.data_dir.join("clamav"), &path).await
}

async fn handle_grype_file(
	State(svc): State<Arc<FeedsService>>,
	AxumPath(path): AxumPath<String>,
) -> Response {
	serve_static_file(&svc.cfg.data_dir.join("grype").join("v6"), &path).await
}

async fn handle_feeds_status(State(svc): State<Arc<FeedsService>>) -> Response {
	let status = svc.status.read().await.clone();
	(StatusCode::OK, Json(status)).into_response()
}

async fn handle_healthz() -> Response {
	(StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))).into_response()
}
