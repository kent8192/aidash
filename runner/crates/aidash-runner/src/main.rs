use aidash_runner::{Auth, Controller, kube_transport::Pods, serve, telemetry};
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
	let root = PathBuf::from(config["journal"].as_str().context("missing journal")?);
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
	let controller = Arc::new(Controller::new(Arc::new(kube), root, config));
	controller.initialize().await?;
	let watcher = controller.clone();
	tokio::spawn(async move { watcher.monitor().await });
	let dir = env::var_os("AIDASH_WORKLOAD_DIR").unwrap_or_else(|| "/run/aidash/workload".into());
	serve(listener, Auth::Workload(dir.into()), controller).await
}

fn main() -> Result<std::process::ExitCode> {
	if env::args_os().len() > 1 {
		return Ok(cli::run());
	}
	telemetry::initialize()?;
	let result = tokio::runtime::Runtime::new()?.block_on(run());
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
