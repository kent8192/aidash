//! A disposable native worker using the same isolated database as its HTTP fixture.
use aidash_server::{config::settings::ProjectSettings, federation::Federation};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use reinhardt::test::fixtures::temp_dir;
use rstest::fixture;
use std::{
	fs::File,
	process::{Child, Command, Stdio},
};
use tempfile::TempDir;

use aidash_server_test_support::fixtures::{self as common, process_settings, settings_for};

pub type ConfigurationFuture =
	Shared<BoxFuture<'static, (Federation, String, String, Option<std::path::PathBuf>)>>;

#[fixture]
pub fn worker_configuration(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> ConfigurationFuture {
	async move {
		let (runtime, url, schema) = runtime.await.parts();
		(runtime, url, schema, None)
	}
	.boxed()
	.shared()
}

pub struct WorkerCommand {
	command: Command,
	directory: TempDir,
}

fn worker_settings(runtime: &Federation, url: &str) -> ProjectSettings {
	let mut settings = settings_for(url);
	settings.deployment.id = runtime.config.deployment.to_string();
	settings.deployment.endpoint = runtime.config.endpoint.clone();

	settings.deployment.nats_url = runtime.config.nats_url.clone();
	settings.deployment.lease_seconds = runtime.config.lease_seconds;
	settings.deployment.background_enabled = true;
	settings.deployment.worker_count = 1;
	// The process signs with the Deployment's own key.
	common::peering::configure_process(&mut settings, runtime);
	// A worker process must reach the same Keyless fixtures (ADR 0036).
	settings.keyless_endpoints.permitted_private_origins =
		runtime.store.keyless.permitted_origins();
	settings.deployment.hosted_model_origins = runtime.store.keyless.hosted_origins();
	settings
}

impl WorkerCommand {
	fn new(mut settings: ProjectSettings, schema: &str, directory: TempDir) -> Self {
		settings
			.core
			.databases
			.get_mut("default")
			.unwrap()
			.options
			.insert("options".into(), format!("-c application_name={schema}"));
		std::fs::write(
			directory.path().join("base.toml"),
			process_settings(&settings),
		)
		.unwrap();
		let log = File::create(directory.path().join("worker.log")).unwrap();
		// The database fixture already applied migrations. Exercise worker recovery directly.
		let mut command = Command::new(env!("CARGO_BIN_EXE_aidash"));
		command
			.args(["runworker"])
			.env_clear()
			.env("PATH", std::env::var_os("PATH").unwrap_or_default())
			.env("REINHARDT_SETTINGS_DIR", directory.path())
			.env("REINHARDT_ENV", "test")
			.env("RUST_BACKTRACE", "0")
			.current_dir(env!("CARGO_MANIFEST_DIR"))
			.stdin(Stdio::null())
			.stdout(log.try_clone().unwrap())
			.stderr(log);
		Self { command, directory }
	}
}

#[fixture]
pub fn worker_command(
	worker_configuration: ConfigurationFuture,
	temp_dir: TempDir,
) -> BoxFuture<'static, WorkerCommand> {
	async move {
		let (runtime, url, schema, memory) = worker_configuration.await;
		let mut settings = worker_settings(&runtime, &url);
		// A runtime with a Secret Store gives its worker a self-hosted
		// Store, so the worker admits definitions that use Tenant credentials.
		let provider_store = runtime.store.provider_credentials.is_some();
		if provider_store {
			use aidash_server::apps::identity::serializers::provider_credentials::{
				KeySource, StoreConfig,
			};
			let key = |env: &str| KeySource {
				file: None,
				env: Some(env.into()),
			};
			settings.provider_credentials.fingerprint_key =
				Some(key("AIDASH_TEST_PROVIDER_FINGERPRINT_KEY"));
			settings.provider_credentials.store = Some(StoreConfig::Postgres {
				master_key: key("AIDASH_TEST_PROVIDER_STORE_MASTER_KEY"),
				retired_master_keys: vec![],
			});
		}
		let mut prepared = WorkerCommand::new(settings, &schema, temp_dir);
		if let Some(memory) = memory {
			prepared.command.env("AIDASH_MEMORY_RECOVERY_DIR", memory);
		}
		if provider_store {
			prepared
				.command
				.env(
					"AIDASH_TEST_PROVIDER_FINGERPRINT_KEY",
					"worker-process-fingerprint-key-of-32-bytes",
				)
				.env("AIDASH_TEST_PROVIDER_STORE_MASTER_KEY", "1f".repeat(32));
		}
		prepared
	}
	.boxed()
}

#[fixture]
pub async fn worker_process(
	#[from(worker_configuration)] _configuration: ConfigurationFuture,
	#[future(awt)]
	#[with(_configuration.clone())]
	worker_command: WorkerCommand,
) -> WorkerProcess {
	WorkerProcess::spawn(worker_command)
}

pub struct WorkerProcess {
	pub process: Child,
	_directory: TempDir,
}

impl WorkerProcess {
	pub fn spawn(mut prepared: WorkerCommand) -> Self {
		Self {
			process: prepared.command.spawn().unwrap(),
			_directory: prepared.directory,
		}
	}
	#[allow(dead_code)] // Process suites use this when startup or execution stalls.
	pub fn log(&self) -> String {
		std::fs::read_to_string(self._directory.path().join("worker.log")).unwrap()
	}

	#[allow(dead_code)] // This shared fixture is compiled by suites with different startup paths.
	pub fn start(runtime: &Federation, url: &str, schema: &str, directory: TempDir) -> Self {
		Self::spawn(WorkerCommand::new(
			worker_settings(runtime, url),
			schema,
			directory,
		))
	}
}

impl Drop for WorkerProcess {
	fn drop(&mut self) {
		let _ = self.process.kill();
		let _ = self.process.wait();
	}
}
