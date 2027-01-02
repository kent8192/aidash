//! Both binaries use the same migration, startup and shutdown paths.
pub mod build;
pub use build::{Build, Extension};
mod configurator_model;
pub(crate) mod dependency_policy;
pub(crate) mod image;
pub mod management;
pub mod migrations;
mod workload;

use crate::{
	Error, Result, Store,
	config::settings,
	database::{self, runtime::ProcessPools},
	http,
};
use aidash_application::{packages::PackageObjects, ports::blob_store::BlobStore};
use aidash_integrations::blob_store::{LocalBlobStore, ObjectBlobStore, ObjectPackageObjects};
use aidash_integrations::nats::{SignalBus, SignalDriver, SignalRole, SignalScope, WakeEvent};
use std::{env, path::PathBuf, sync::Arc};
use tokio::{
	net::TcpListener,
	sync::{mpsc, watch},
};

pub(crate) async fn next_wake(rx: &mut Option<mpsc::Receiver<WakeEvent>>) -> Option<WakeEvent> {
	match rx {
		Some(rx) => rx.recv().await,
		None => std::future::pending().await,
	}
}

fn signals(role: SignalRole) -> Option<(SignalBus, mpsc::Receiver<WakeEvent>, SignalDriver)> {
	let url = env::var("NATS_URL").ok().filter(|s| !s.is_empty())?;
	let deployment = env::var("AIDASH_DEPLOYMENT_ID").unwrap_or_else(|_| "aidash://local".into());
	let namespace = env::var("AIDASH_ACTIVATION_NAMESPACE").unwrap_or_else(|_| "default".into());
	let cell = env::var("AIDASH_CELL").unwrap_or_else(|_| "default".into());
	SignalScope::new(&deployment, &namespace, &cell)
		.and_then(|scope| SignalBus::new(&url, scope, role))
		.inspect_err(
			|error| tracing::warn!(%error,"Core NATS unavailable, using PostgreSQL recovery"),
		)
		.ok()
}

async fn drive_signals(driver: SignalDriver, mut stop: watch::Receiver<bool>) -> Result<()> {
	tokio::select! {
		_ = stop.changed() => {},
		_ = driver.run() => {},
	}
	Ok(())
}

fn roots() -> Vec<PathBuf> {
	let base = env::var_os("AIDASH_BASE_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
	std::iter::once(base.join("migrations"))
		.chain(build::current().migrations.iter().map(|dir| base.join(dir)))
		.collect()
}
pub async fn migrate(url: &str, args: &[String]) -> Result<()> {
	let mut context = reinhardt::commands::CommandContext::default();
	context.set_option("database".into(), url.into());
	let tree = migrations::Tree::stage(&roots())?;
	context.set_option(
		"migrations-dir".into(),
		tree.path().to_string_lossy().into_owned(),
	);
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--database" | "--migrations-dir" => context.set_option(
				arg[2..].to_owned(),
				args.next()
					.ok_or_else(|| Error::Invalid(format!("missing value for {arg}")))?
					.clone(),
			),
			"--fake" | "--fake-initial" | "--plan" => {
				context.set_option(arg[2..].to_owned(), "true".into())
			}
			_ if arg.starts_with('-') => {
				return Err(Error::Invalid(format!("unsupported migrate option {arg}")));
			}
			_ => context.add_arg(arg.clone()),
		}
	}
	migrations::run(&context).await
}

pub(crate) fn blobs() -> Result<Arc<dyn BlobStore>> {
	if let Some(path) = env::var_os("AIDASH_CAPABILITY_PROFILE") {
		let profile: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
		if let Some(config) = profile.get("blob_storage").filter(|value| !value.is_null()) {
			let bucket = config["bucket"]
				.as_str()
				.filter(|b| !b.is_empty() && b.trim() == *b && !b.contains('/'))
				.ok_or_else(|| Error::Invalid("invalid blob_storage bucket".into()))?;
			let store = match config["type"].as_str() {
				Some("gcs") => ObjectBlobStore::gcs(bucket)?,
				Some("s3") => ObjectBlobStore::s3(bucket)?,
				_ => return Err(Error::Invalid("blob_storage type must be gcs or s3".into())),
			};
			return Ok(Arc::new(store));
		}
		if let Some(storage) = profile
			.get("storage")
			.and_then(serde_json::Value::as_str)
			.filter(|path| !path.is_empty())
		{
			let dir = PathBuf::from(storage);
			std::fs::create_dir_all(&dir)?;
			return Ok(Arc::new(LocalBlobStore::new(&dir)?));
		}
		if profile["admission"] == true {
			return Err(Error::Invalid("Runner requires shared blob storage".into()));
		}
	}
	if let Ok(bucket) = env::var("AIDASH_BLOB_GCS_BUCKET") {
		return Ok(Arc::new(ObjectBlobStore::gcs(&bucket)?));
	}
	if let Ok(bucket) = env::var("AIDASH_BLOB_S3_BUCKET") {
		return Ok(Arc::new(ObjectBlobStore::s3(&bucket)?));
	}
	let dir = env::var_os("AIDASH_BLOB_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("private/workspace-blobs"));
	std::fs::create_dir_all(&dir)?;
	Ok(Arc::new(LocalBlobStore::new(&dir)?))
}

/// Build the Tenant-scoped package cache object store alongside [`blobs`] for GCS, S3, or local storage.
pub(crate) fn package_objects() -> Result<Arc<dyn PackageObjects>> {
	if let Some(path) = env::var_os("AIDASH_CAPABILITY_PROFILE") {
		let profile: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
		if let Some(config) = profile.get("blob_storage").filter(|value| !value.is_null()) {
			let bucket = config["bucket"]
				.as_str()
				.filter(|b| !b.is_empty() && b.trim() == *b && !b.contains('/'))
				.ok_or_else(|| Error::Invalid("invalid blob_storage bucket".into()))?;
			let store = match config["type"].as_str() {
				Some("gcs") => ObjectPackageObjects::gcs(bucket)?,
				Some("s3") => ObjectPackageObjects::s3(bucket)?,
				_ => return Err(Error::Invalid("blob_storage type must be gcs or s3".into())),
			};
			return Ok(Arc::new(store));
		}
		if let Some(storage) = profile
			.get("storage")
			.and_then(serde_json::Value::as_str)
			.filter(|path| !path.is_empty())
		{
			let dir = PathBuf::from(storage);
			std::fs::create_dir_all(&dir)?;
			return Ok(Arc::new(ObjectPackageObjects::local(&dir)?));
		}
		if profile["admission"] == true {
			return Err(Error::Invalid("Runner requires shared blob storage".into()));
		}
	}
	if let Ok(bucket) = env::var("AIDASH_BLOB_GCS_BUCKET") {
		return Ok(Arc::new(ObjectPackageObjects::gcs(&bucket)?));
	}
	if let Ok(bucket) = env::var("AIDASH_BLOB_S3_BUCKET") {
		return Ok(Arc::new(ObjectPackageObjects::s3(&bucket)?));
	}
	let dir = env::var_os("AIDASH_BLOB_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("private/workspace-blobs"));
	std::fs::create_dir_all(&dir)?;
	Ok(Arc::new(ObjectPackageObjects::local(&dir)?))
}
async fn stop(sender: watch::Sender<bool>) {
	let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
		.expect("SIGTERM handler");
	tokio::select! {
		_=term.recv()=>{},
		_=tokio::signal::ctrl_c()=>{},
	}
	sender.send_replace(true);
}
async fn execute() -> Result<()> {
	let mut args = env::args().skip(1);
	let command = args.next().unwrap_or_default();
	let args = args.collect::<Vec<_>>();
	let dep_policy_cmd = (command == dependency_policy::NAME)
		.then(|| dependency_policy::Command::parse(&args))
		.transpose()?;
	if let Some(cmd) = &dep_policy_cmd
		&& cmd.is_offline_export()
	{
		println!("{}", dep_policy_cmd.unwrap().run_offline()?);
		return Ok(());
	}
	let image_cmd = (command == image::NAME)
		.then(|| image::Command::parse(&args))
		.transpose()?;
	let settings = settings::load()?;
	let url = &settings.core.databases["default"];
	match command.as_str() {
		"openapi" => {
			println!(
				"{}",
				serde_json::to_string_pretty(&crate::api_schema::document())?
			);
			return Ok(());
		}
		"setup-roles" => {
			use reinhardt::commands::CapabilityCommand;
			let opts = database::setup_roles::Command
				.cli()
				.try_get_matches_from(std::iter::once(&command).chain(&args))
				.map_err(|e| Error::Invalid(e.to_string()))?;
			let source = opts
				.get_one::<String>("superuser-url")
				.cloned()
				.or_else(|| env::var("AIDASH_SUPERUSER_DATABASE_URL").ok())
				.ok_or_else(|| Error::Invalid("superuser URL required".into()))?;
			return database::setup_roles::provision(
				&source,
				opts.get_many::<String>("iam-role-map")
					.unwrap_or_default()
					.map(String::as_str),
			)
			.await
			.map_err(|e| Error::Invalid(e.to_string()));
		}
		"migrate" => {
			let _issuer = workload::prepare_migration(&settings).await?;
			return migrate(url, &args).await;
		}
		"server" | "serve" | "worker" | "preview-gateway" | "egress-gateway" | "issuer-only"
		| configurator_model::NAME | dependency_policy::NAME | image::NAME => {}
		_ => return Err(Error::Invalid(
			"expected server, worker, preview-gateway, egress-gateway, issuer-only, migrate, setup-roles, configurator-model, dependency-policy, image or openapi"
				.into(),
		)),
	}
	if matches!(command.as_str(), "serve" | "server" | "issuer-only")
		&& let Some(option) = args.first()
	{
		return Err(Error::Invalid(format!(
			"unsupported {command} option {option}"
		)));
	}
	// Wrong arguments are told before anything connects.
	let lending = (command == configurator_model::NAME)
		.then(|| configurator_model::Command::parse(&args))
		.transpose()?;
	let issuer = if matches!(command.as_str(), "server" | "serve" | "issuer-only") {
		workload::start(&settings).await?
	} else {
		None
	};
	if command == "issuer-only" {
		let _issuer =
			issuer.ok_or_else(|| Error::Invalid("issuer-only requires issuer file".into()))?;
		stop(watch::channel(false).0).await;
		return Ok(());
	}
	workload::wait_for_database(url, &issuer).await?;
	if command == "preview-gateway" {
		let (sender, receiver) = watch::channel(false);
		tokio::spawn(stop(sender));
		return crate::preview::serve(url, receiver).await;
	}
	let gateway = command == "egress-gateway";
	let mut store = if gateway {
		Store::new(database::runtime::connect_egress(url).await?, blobs()?)
	} else {
		Store::from_pools(ProcessPools::connect(url).await?, blobs()?)?
	};
	store.package_objects = Some(package_objects()?);
	store.receipt_keys = crate::tasks::ReceiptKeys::from_env()?;
	if matches!(
		command.as_str(),
		"server" | "serve" | "worker" | dependency_policy::NAME | image::NAME
	) {
		store.runner = crate::registry::Runner::configured().await?;
		store.cache_salt = settings::cache_salt()?;
		store.inspector =
			crate::registry::Runner::configured_inspector(store.runner.as_ref()).await?;
		if let Some(inspector) = &store.inspector {
			store.package_inspector = Some(Arc::new(crate::inspection::HttpPackageInspector {
				store: store.clone(),
				inspector: inspector.clone(),
			}));
		}
	}
	if command == "worker" && store.cache_salt.is_none() {
		// Every call would pay for its whole prompt again, and nobody would be told.
		return Err(Error::Invalid(
			"A worker needs REINHARDT_SECRET_KEY or [cache_salt] to cache prompts".into(),
		));
	}
	let extension = build::current().extension;
	store.sign_in = extension.sign_in()?;
	extension.install(&mut store)?;
	if let Some(runner) = store.runner.clone() {
		let creds = Arc::new(crate::inspection::StoreRegistryCredentials {
			store: store.clone(),
		});
		store.image_registry = runner.build_image_registry(creds)?;
	}
	let cli_result = database::run_owner(database::run_root(async |outside| {
		crate::identity::configure(&mut store, outside).await?;
		if let Some(lending) = lending {
			return lending
				.run(&store, outside, std::io::stdin())
				.await
				.map(Some);
		}
		if let Some(cmd) = dep_policy_cmd {
			return cmd.run(&store, outside, std::io::stdin()).await.map(Some);
		}
		if let Some(cmd) = image_cmd {
			return cmd.run(&store, outside).await.map(Some);
		}
		Ok(None)
	}))
	.await?;
	if let Some(told) = cli_result {
		println!("{told}");
		return Ok(());
	}
	let (sender, stop_rx) = watch::channel(false);
	let mut background = tokio::task::JoinSet::new();
	let role = match command.as_str() {
		"worker" => SignalRole::Worker,
		"egress-gateway" => SignalRole::Egress,
		_ => SignalRole::Server,
	};
	let (bus, mut events) = if let Some((bus, events, driver)) = signals(role) {
		store.signals = Some(Arc::new(crate::tasks_db::signals::Publisher(bus.clone())));
		background.spawn(drive_signals(driver, stop_rx.clone()));
		(Some(bus), Some(events))
	} else {
		(None, None)
	};
	if role == SignalRole::Egress
		&& let Some(events) = events.take()
	{
		background.spawn(crate::egress::enforce(
			store.revocations.clone(),
			events,
			stop_rx.clone(),
		));
	}
	if role == SignalRole::Server {
		let listener = match env::var("AIDASH_SCALING_GRPC_LISTEN") {
			Ok(address) => Some(TcpListener::bind(address).await?),
			Err(env::VarError::NotPresent) => None,
			Err(error) => return Err(Error::Invalid(error.to_string())),
		};
		let service = crate::scaling::serve(
			store.for_recovery(),
			listener,
			events.take(),
			stop_rx.clone(),
		);
		let shutdown = sender.clone();
		background.spawn(async move {
			let result = service.await;
			if result.is_err() {
				shutdown.send_replace(true);
			}
			result
		});
		let pods_service = crate::execution_pods::serve(store.for_recovery(), stop_rx.clone());
		let pods_shutdown = sender.clone();
		background.spawn(async move {
			let result = pods_service.await;
			if result.is_err() {
				pods_shutdown.send_replace(true);
			}
			result
		});
		let refresher_service =
			crate::inspection::serve_refresher(store.for_recovery(), stop_rx.clone());
		let refresher_shutdown = sender.clone();
		background.spawn(async move {
			let result = refresher_service.await;
			if result.is_err() {
				refresher_shutdown.send_replace(true);
			}
			result
		});
		let upkeep_service =
			crate::inspection::serve_image_upkeep(store.for_recovery(), stop_rx.clone());
		let upkeep_shutdown = sender.clone();
		background.spawn(async move {
			let result = upkeep_service.await;
			if result.is_err() {
				upkeep_shutdown.send_replace(true);
			}
			result
		});
	}
	for (name, service) in extension.services(&store, stop_rx.clone()) {
		let shutdown = sender.clone();
		background.spawn(async move {
			let result = service.await;
			if let Err(error) = &result {
				tracing::error!(name,%error,"Service failed");
				shutdown.send_replace(true);
			}
			result
		});
	}
	if let Ok(addr) = env::var("AIDASH_PROBE_LISTEN") {
		let probes = TcpListener::bind(addr).await?;
		tokio::spawn(http::serve(store.clone(), probes, stop_rx.clone(), true));
	}
	let result = async {
		if command == "worker" {
			return crate::worker::run_with_signals(store, sender.clone(), bus, events).await;
		}
		tokio::spawn(stop(sender.clone()));
		if gateway {
			let addr = env::var("AIDASH_EGRESS_LISTEN").unwrap_or_else(|_| "0.0.0.0:8950".into());
			return crate::egress::serve(store, TcpListener::bind(addr).await?, stop_rx).await;
		}
		crate::preview::register(store.clone());
		let addr = env::var("AIDASH_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
		let listener = TcpListener::bind(addr).await?;
		if env::var("AIDASH_PREVIEW_IN_PROCESS").as_deref() == Ok("true") {
			tokio::try_join!(
				crate::preview::serve_with(store.clone(), stop_rx.clone()),
				http::serve(store, listener, stop_rx, false)
			)?;
			Ok(())
		} else {
			http::serve(store, listener, stop_rx, false).await
		}
	}
	.await;
	sender.send_replace(true);
	while let Some(completed) = background.join_next().await {
		completed.map_err(|_| Error::Unavailable("Background service terminated".into()))??;
	}
	result
}

pub async fn run(distribution: &'static Build) -> Result<()> {
	management::install(distribution)?;
	let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
	if matches!(
		env::args().nth(1).as_deref(),
		Some("openapi" | dependency_policy::NAME | image::NAME)
	) {
		return execute().await;
	}
	crate::telemetry::initialize();
	let result = execute().await;
	crate::telemetry::shutdown();
	result
}

#[cfg(test)]
mod blob_tests;
