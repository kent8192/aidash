use aidash_runner::{
	Auth, Controller, PostgresJournal, PostgresJournalConfig, kube_transport::Pods, serve,
	telemetry,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{env, fs, path::PathBuf, sync::Arc};

#[path = "../../../cli.rs"]
mod cli;
const HAS_MANIFEST_COMMAND: bool = false;

fn manifest() -> Value {
	serde_json::json!(aidash_runner::runner_manifest())
}

fn configuration() -> Result<Value> {
	let mut config: Value = serde_json::from_slice(&fs::read(
		env::var_os("AIDASH_CAPABILITY_PROFILE").context("missing capability profile")?,
	)?)?;
	let runner = config["runner"]
		.as_object()
		.context("missing runner profile")?
		.clone();
	config
		.as_object_mut()
		.context("invalid profile")?
		.extend(runner);
	if let Some(path) = env::var_os("AIDASH_EXECUTION_POD_CONFIG") {
		let extra: serde_json::Map<String, Value> = serde_json::from_slice(&fs::read(path)?)?;
		for key in [
			"namespace",
			"runtime_class",
			"processes",
			"host_tasks",
			"node_selector",
			"tolerations",
			"journal",
			"listen_host",
			"listen_port",
		] {
			ensure!(!extra.contains_key(key), "reserved setting {key}");
		}
		config
			.as_object_mut()
			.context("invalid profile")?
			.extend(extra);
	}
	Ok(config)
}

async fn run() -> Result<()> {
	let config = configuration()?;
	let pg_config = PostgresJournalConfig::from_env()?;
	let root = match config["journal"].as_str() {
		Some(path) if !path.is_empty() => PathBuf::from(path),
		_ if pg_config.is_some() => PathBuf::from("/tmp/aidash-runner-journal"),
		_ => anyhow::bail!("missing journal (or DATABASE_URL for PostgreSQL Runner journal)"),
	};
	let host = config["listen_host"]
		.as_str()
		.context("missing listen_host")?;
	let port = u16::try_from(
		config["listen_port"]
			.as_u64()
			.context("missing listen_port")?,
	)?;
	let namespace = config["namespace"].as_str().context("missing namespace")?;
	let kube = Pods::new(kube::Client::try_default().await?, namespace);
	let listener = tokio::net::TcpListener::bind((host, port)).await?;
	let mut controller = Controller::new(Arc::new(kube), root, config);
	let pg_store = match pg_config {
		Some(pg_cfg) => {
			let store = PostgresJournal::start(pg_cfg)?;
			controller = controller.with_postgres_journal(store.clone());
			Some(store)
		}
		None => None,
	};
	let controller = Arc::new(controller);
	controller.initialize().await?;
	let watcher = controller.clone();
	let (monitor_tx, mut monitor_rx) = tokio::sync::oneshot::channel();
	tokio::spawn(async move {
		let _ = monitor_tx.send(watcher.monitor().await);
	});
	let dir = env::var_os("AIDASH_WORKLOAD_DIR").unwrap_or_else(|| "/run/aidash/workload".into());
	let outcome = tokio::select! {
		served = serve(listener, Auth::Workload(dir.into()), controller) => served,
		res = &mut monitor_rx => match res {
			Ok(Err(err)) => {
				tracing::error!(%err, "aidash-runner exiting after losing leader lease");
				Err(err)
			}
			Ok(Ok(())) => {
				let err = anyhow::anyhow!("Runner monitor task exited unexpectedly while serving");
				tracing::error!(%err, "aidash-runner exiting");
				Err(err)
			}
			Err(join_err) => {
				let err = anyhow::anyhow!("Runner monitor task terminated abnormally: {join_err}");
				tracing::error!(%err, "aidash-runner exiting");
				Err(err)
			}
		},
	};
	if let Some(store) = pg_store {
		store.release_lease();
	}
	outcome
}

fn main() -> Result<std::process::ExitCode> {
	if env::args_os().len() > 1 {
		return Ok(cli::run());
	}
	telemetry::initialize()?;
	let runtime = tokio::runtime::Runtime::new()?;
	let result = runtime.block_on(run());
	// Bound shutdown so wedged spawn_blocking work cannot hang Pod exit forever.
	runtime.shutdown_timeout(std::time::Duration::from_secs(5));
	telemetry::shutdown();
	result.map(|()| std::process::ExitCode::SUCCESS)
}

#[test]
fn reports_only_supported_capabilities() {
	cli::check_commands(
		"aidash-runner",
		r#"{"capabilities":["activity","allocation_receipts","app_pods","document_jobs","external_agent_jobs","journal_eval","task_pods"],"protocol_version":"1.0.0"}"#,
		false,
	);
}
