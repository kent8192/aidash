use aidash_inspector::{
	Auth, FeedsConfig, FeedsService, InspectorConfig, InspectorService, clamd, config, feeds,
	serve_feeds, serve_inspector,
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{env, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::process::{Child, Command};

#[path = "../../../cli.rs"]
mod cli;
const HAS_MANIFEST_COMMAND: bool = false;

fn manifest() -> Value {
	aidash_inspector::inspector_manifest()
}

fn init_tracing() {
	let filter = tracing_subscriber::EnvFilter::try_from_default_env()
		.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
	let _ = tracing_subscriber::fmt()
		.with_env_filter(filter)
		.json()
		.try_init();
}

fn resolve_serve_auth() -> Result<Auth> {
	let mode = env::var("AIDASH_INSPECTOR_AUTH").unwrap_or_else(|_| "workload".into());
	match mode.as_str() {
		"workload" => {
			let dir = env::var_os("AIDASH_WORKLOAD_DIR")
				.map(PathBuf::from)
				.unwrap_or_else(|| PathBuf::from("/run/aidash/workload"));
			Ok(Auth::Workload(dir))
		}
		"bearer" => {
			let token = env::var("AIDASH_INSPECTOR_TOKEN")
				.context("AIDASH_INSPECTOR_TOKEN required when AIDASH_INSPECTOR_AUTH=bearer")?;
			Ok(Auth::Bearer(token))
		}
		"loopback" => Ok(Auth::Loopback),
		"http" => Ok(Auth::Http),
		other => bail!("unknown AIDASH_INSPECTOR_AUTH mode: {other}"),
	}
}

async fn sync_local_feeds_once(cfg: &InspectorConfig, svc: &InspectorService) {
	let Some(feeds_url) = &cfg.feeds_url else {
		return;
	};
	if let Err(err) = tokio::fs::create_dir_all(&cfg.clamav_db_dir).await {
		tracing::warn!(%err, "create clamav db dir failed");
	}
	let conf_path = cfg.work_dir.join("freshclam-client.conf");
	let clamav_mirror = format!("{feeds_url}/clamav");
	let conf = feeds::render_freshclam_conf(&cfg.clamav_db_dir, Some(&clamav_mirror));
	if let Ok(()) = tokio::fs::write(&conf_path, conf).await {
		let status = Command::new(&cfg.freshclam_bin)
			.arg(format!("--config-file={}", conf_path.display()))
			.arg("--stdout")
			.stdin(Stdio::null())
			.kill_on_drop(true)
			.status()
			.await;
		match status {
			Ok(st) if st.success() => {
				let _ = clamd::send_reload(&cfg.clamd_socket, Duration::from_secs(10)).await;
			}
			Ok(st) => tracing::warn!(%st, "freshclam client refresh exited non-zero"),
			Err(err) => tracing::warn!(%err, "freshclam client refresh spawn failed"),
		}
	}

	let grype_url = format!("{feeds_url}/grype/v6/latest.json");
	let mut cmd = Command::new(&cfg.grype_bin);
	cmd.args(["db", "update"])
		.env("GRYPE_DB_UPDATE_URL", &grype_url)
		.env("GRYPE_DB_AUTO_UPDATE", "false")
		.env("GRYPE_CHECK_FOR_APP_UPDATE", "false")
		.stdin(Stdio::null())
		.kill_on_drop(true);
	if let Some(dir) = &cfg.grype_db_dir {
		let _ = tokio::fs::create_dir_all(dir).await;
		cmd.env("GRYPE_DB_CACHE_DIR", dir);
	}
	match cmd.status().await {
		Ok(st) if st.success() => {}
		Ok(st) => tracing::warn!(%st, "grype db update exited non-zero"),
		Err(err) => tracing::warn!(%err, "grype db update spawn failed"),
	}

	svc.refresh_feed_status_once().await;
}

async fn start_managed_clamd(cfg: &InspectorConfig) -> Result<Child> {
	tokio::fs::create_dir_all(&cfg.clamav_db_dir).await?;
	if let Some(parent) = cfg.clamd_socket.parent() {
		tokio::fs::create_dir_all(parent).await?;
	}
	let _ = tokio::fs::remove_file(&cfg.clamd_socket).await;
	let conf_path = cfg.work_dir.join("clamd.conf");
	let conf = clamd::render_clamd_conf(&cfg.clamd_socket, &cfg.clamav_db_dir);
	tokio::fs::write(&conf_path, conf).await?;

	let child = Command::new(&cfg.clamd_bin)
		.arg(format!("--config-file={}", conf_path.display()))
		.stdin(Stdio::null())
		.kill_on_drop(true)
		.spawn()
		.context("spawn clamd")?;
	Ok(child)
}

async fn run_serve() -> Result<()> {
	let cfg = InspectorConfig::from_env()?;
	let listen = env::var("AIDASH_INSPECTOR_LISTEN")
		.ok()
		.filter(|s| !s.trim().is_empty())
		.unwrap_or_else(|| config::DEFAULT_SERVE_LISTEN.to_owned());
	let auth = resolve_serve_auth()?;
	let service = InspectorService::new(cfg.clone())?;

	if cfg.feeds_url.is_some() {
		sync_local_feeds_once(&cfg, &service).await;
	}

	let _clamd_child = if cfg.manage_clamd {
		match start_managed_clamd(&cfg).await {
			Ok(child) => Some(child),
			Err(err) => {
				tracing::warn!(%err, "failed to launch managed clamd; will rely on configured socket");
				None
			}
		}
	} else {
		None
	};

	if cfg.feeds_url.is_some() {
		let cfg_bg = cfg.clone();
		let svc_bg = Arc::clone(&service);
		tokio::spawn(async move {
			loop {
				tokio::time::sleep(cfg_bg.feed_refresh_interval).await;
				sync_local_feeds_once(&cfg_bg, &svc_bg).await;
			}
		});
	}

	let listener = tokio::net::TcpListener::bind(&listen)
		.await
		.with_context(|| format!("bind inspector serve listener on {listen}"))?;
	tracing::info!(%listen, "aidash-inspector serve listening");
	serve_inspector(listener, auth, service).await
}

async fn run_feeds() -> Result<()> {
	let cfg = FeedsConfig::from_env()?;
	let listen = env::var("AIDASH_FEEDS_LISTEN")
		.ok()
		.filter(|s| !s.trim().is_empty())
		.unwrap_or_else(|| config::DEFAULT_FEEDS_LISTEN.to_owned());
	let service = FeedsService::new(cfg)?;
	let _sync_task = service.spawn_sync_loop();
	let listener = tokio::net::TcpListener::bind(&listen)
		.await
		.with_context(|| format!("bind inspector feeds listener on {listen}"))?;
	tracing::info!(%listen, "aidash-inspector feeds listening");
	serve_feeds(listener, Auth::Http, service).await
}

fn main() -> Result<std::process::ExitCode> {
	let args: Vec<String> = env::args().skip(1).collect();
	if matches!(
		args.first().map(String::as_str),
		Some("--version" | "--capabilities")
	) {
		return Ok(cli::run());
	}
	init_tracing();
	let mode = args.first().map(String::as_str).unwrap_or("serve");
	let runtime = tokio::runtime::Runtime::new()?;
	let result = match mode {
		"serve" => runtime.block_on(run_serve()),
		"feeds" => runtime.block_on(run_feeds()),
		other => {
			eprintln!(
				"usage: aidash-inspector [serve | feeds | --version | --capabilities] (got {other})"
			);
			return Ok(std::process::ExitCode::from(2));
		}
	};
	runtime.shutdown_timeout(Duration::from_secs(5));
	result.map(|()| std::process::ExitCode::SUCCESS)
}

#[test]
fn reports_only_supported_capabilities() {
	cli::check_commands(
		"aidash-inspector",
		r#"{"capabilities":["image_inspect","file_inspect","sbom_rematch","feeds_mirror"],"protocol_version":"aidash-inspection/1"}"#,
		false,
	);
}
