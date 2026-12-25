//! Native migration and HTTP launch paths used by the compatibility binary.
use super::{ProcessRole, RuntimeTasks, initialize_process};
use crate::apps::execution::services::accept::ListenerAcceptFailures;
use crate::apps::execution::services::lifecycle::{ProbeServer, ProcessLifecycle};
use crate::{
	Error, Result,
	config::{Config, settings::ProjectSettings},
};
use reinhardt::commands::CommandContext;
use reinhardt::server::{HttpServer, ShutdownCoordinator, server::shutdown::shutdown_signal};
use reinhardt::{InjectionContext, SingletonScope};
use std::{sync::Arc, time::Duration};

pub async fn migrate(settings: &ProjectSettings) -> Result<()> {
	let _issuer = super::workload::prepare_migration(settings).await?;
	let config = Config::from_settings(settings)?;
	let tree = super::migrations::Tree::stage(
		&super::build::current().migration_roots(&settings.core.base_dir),
	)?;
	let mut context = CommandContext::default();

	context.set_option(
		"migrations-dir".into(),
		tree.path().to_string_lossy().into_owned(),
	);
	for (alias, url) in cell_databases(settings, config.database_url)? {
		context.set_option("database".into(), url);
		super::migrations::run(&context)
			.await
			.map_err(|error| Error::Unavailable(format!("migration on {alias}: {error}")))?;
	}
	Ok(())
}

/// Refuse to start against a database whose native history is not fully applied.
pub async fn require_migrated(settings: &ProjectSettings) -> Result<()> {
	let config = Config::from_settings(settings)?;
	let roots = super::build::current().migration_roots(&settings.core.base_dir);
	for (alias, url) in cell_databases(settings, config.database_url)? {
		super::migrations::ledger_status(&url, &roots)
			.await?
			.require_current()
			.map_err(|error| {
				Error::Unavailable(format!("migration history on {alias}: {error}"))
			})?;
	}
	Ok(())
}

pub(super) fn cell_databases(
	settings: &ProjectSettings,
	default_url: String,
) -> Result<Vec<(&str, String)>> {
	let databases = &settings.core.databases;
	let mut cells = vec![("default", default_url)];
	for alias in super::migrations::cell_aliases(databases.keys())? {
		cells.push((alias, databases[alias].to_url()));
	}
	Ok(cells)
}

pub async fn serve(settings: ProjectSettings, workers: bool) -> Result<()> {
	// The server's login cannot change the schema; `migrate` runs first as its owner.
	crate::telemetry::initialize();
	if settings.provider_credentials.store.is_some() {
		crate::capabilities::Runtime::from_env()?.require_egress_isolation(true)?;
	}
	let issuer = super::workload::start(&settings).await?;
	super::workload::wait_for_database(&settings, &issuer).await?;
	let address: std::net::SocketAddr = std::env::var("AIDASH_LISTEN")
		.unwrap_or_else(|_| "127.0.0.1:8080".into())
		.parse()
		.map_err(|_| Error::Invalid("invalid AIDASH_LISTEN".into()))?;
	let context = Arc::new(InjectionContext::builder(SingletonScope::new()).build());
	let coordinator = ShutdownCoordinator::new(Duration::from_secs(20));
	let mut stopped = coordinator.subscribe();
	ProcessLifecycle::register(&context, coordinator.clone());
	let federation = initialize_process(
		&context,
		&settings,
		if workers {
			ProcessRole::Serve
		} else {
			ProcessRole::Server
		},
	)
	.await?;
	let _attacher = super::workload::attachment::start(&settings, &federation).await?;
	let protection =
		reinhardt::Depends::<crate::http::Protection>::resolve_from_registry(&context, true)
			.await
			.map_err(|error| Error::Unavailable(error.to_string()))?;
	let event_streams =
		(*reinhardt::Depends::<crate::sse::Service>::resolve_from_registry(&context, true)
			.await
			.map_err(|error| Error::Unavailable(error.to_string()))?)
		.clone();
	let probes = match settings.deployment.probe_listen {
		Some(address) => {
			Some(ProbeServer::start(address, context.clone(), coordinator.clone()).await?)
		}
		None => None,
	};
	let listener = super::listener::bind(address, std::env::var_os("AIDASH_LISTEN_FD")).await?;
	let tasks = RuntimeTasks::start(
		federation,
		if workers {
			settings.deployment.worker_count
		} else {
			0
		},
		coordinator.clone(),
		Some(event_streams),
	)
	.await?;
	let server = HttpServer::new(crate::routes().into_server())
		.with_request_admission(Arc::new((*protection).clone()))
		.with_accept_error_handler(ListenerAcceptFailures::new("api listener"))
		.with_di_context(context);
	let serving = async {
		server
			.listen_on_with_shutdown(listener, coordinator.clone())
			.await
			.map_err(|error| Error::Unavailable(format!("HTTP listener: {error}")))
	};
	tokio::pin!(serving);
	// allow-same-task-mux: top-level HTTP listener racing OS shutdown signal; no DB tx, provider, or Runner work
	let finished = tokio::select! {
		result = &mut serving => Some(result),
		_ = shutdown_signal() => None,
		_ = stopped.recv() => None,
	};
	coordinator.shutdown();
	let close_http = async {
		match finished {
			Some(result) => result,
			None => tokio::time::timeout(Duration::from_secs(20), serving)
				.await
				.map_err(|_| Error::Unavailable("HTTP drain deadline reached".into()))?,
		}
	};
	let close_probes = async {
		match probes {
			Some(probes) => probes.shutdown().await,
			None => Ok(()),
		}
	};
	// allow-same-task-mux: top-level shutdown drain joining runtime supervisor, HTTP listener, and probe listener; no DB tx, provider, or Runner work
	let (runtime, http, probes) = tokio::join!(tasks.shutdown(), close_http, close_probes);
	runtime?;
	http?;
	probes
}

/// A standalone Preview gateway: its own process and workload, sharing only the
/// database, the capability storage and the preview domain with the API server.
pub async fn preview_gateway(settings: ProjectSettings) -> Result<()> {
	crate::database::workload::require_single_database(&settings)?;
	require_migrated(&settings).await?;
	let config = Config::from_settings(&settings)?;
	let preview = config.preview.clone().ok_or_else(|| {
		Error::Invalid("preview.domain is required for the preview-gateway role".into())
	})?;
	crate::telemetry::initialize();
	crate::apps::collections::scope_token::warn_without_dedicated_key();
	let coordinator = ShutdownCoordinator::new(Duration::from_secs(20));
	let mut stopped = coordinator.subscribe();
	let pool = crate::database::runtime::connect_preview(&config.database_url).await?;
	let store = crate::store::Store::from_gateway_pool(pool, config.deployment.clone())
		.await?
		.with_dashboard_policy(config.dashboard_policy())
		.with_preview_limits(settings.preview_limits.limits()?)
		.with_preview(Some(preview.domain.clone()), Some(preview.pod_port))
		.with_capacity(settings.deployment.capacity()?);
	let federation = crate::federation::Federation {
		registry: crate::registry::Registry::new(store.pool.clone(), &store.deployment)?,
		store,
		config,
		client: reqwest::Client::builder()
			.timeout(Duration::from_secs(120))
			.connect_timeout(Duration::from_secs(10))
			.redirect(reqwest::redirect::Policy::none())
			.build()?,
		sandbox: Default::default(),
		notify: Default::default(),
	}
	.bind_in_process();
	let listener = tokio::net::TcpListener::bind(preview.listen).await?;
	let authority = Arc::new(crate::apps::execution::repositories::previews::Gateway {
		store: federation.store.clone(),
		domain: preview.domain.clone(),
		runtime: Some(federation.clone()),
	});
	let (stopping, stop) = tokio::sync::watch::channel(false);
	let serving = aidash_integrations::preview::serve(listener, authority, stop);
	tokio::pin!(serving);
	// allow-same-task-mux: top-level preview gateway listener racing OS shutdown signal; no DB tx, provider, or Runner work
	let finished = tokio::select! {
		result = &mut serving => Some(result),
		_ = shutdown_signal() => None,
		_ = stopped.recv() => None,
	};
	stopping.send_replace(true);
	coordinator.shutdown();
	let result = match finished {
		Some(result) => result,
		None => tokio::time::timeout(Duration::from_secs(20), serving)
			.await
			.map_err(|_| Error::Unavailable("preview gateway drain deadline reached".into()))?,
	};
	result.map_err(Into::into)
}

/// Run only the Execution Pod proxy and its process metrics on a shared pool of eight.
/// Managed Egress resolves existing pins through its broker-signing identity.
fn configure_egress_broker(
	store: &mut crate::store::Store,
	settings: &crate::apps::identity::serializers::provider_credentials::Settings,
) -> Result<()> {
	use crate::apps::identity::serializers::provider_credentials::StoreConfig;
	if store.server_attaches_secrets() {
		if std::env::var_os("AIDASH_PROVIDER_STORE_MASTER_KEY").is_some()
			|| settings.store.is_some()
		{
			return Err(Error::Invalid("self-hosted Egress uses the server for secret attachment; remove the store configuration and key from the gateway".into()));
		}
		return Ok(());
	}
	let Some(StoreConfig::Enterprise(fields)) = &settings.store else {
		return Ok(());
	};
	if !settings.offers_tenant_secrets() {
		return Ok(());
	}
	let extension = super::build::current().extension;
	let calls = extension.tenant_secret_calls(
		settings.broker.as_ref(),
		settings.tenant_secret_broker.as_ref(),
		false,
	)?;
	let connections = extension.connection_calls(
		settings.broker.as_ref(),
		settings.tenant_secret_broker.as_ref(),
		false,
	)?;
	// Egress only resolves pins. It neither deletes secrets nor may it read the
	// names of deleted ones, so this adapter keeps none.
	let adapter = extension.provider_credential_store(fields, None)?.store;
	if calls.is_some() {
		super::install_tenant_secrets(store, adapter.clone(), None, calls, None);
	}
	if connections.is_some() {
		let oauth = std::sync::Arc::new(aidash_integrations::oauth::McpOAuth::new()?);
		super::install_oauth_connections(store, adapter, None, connections, oauth.clone(), oauth);
	}
	Ok(())
}

pub async fn egress_gateway(settings: ProjectSettings) -> Result<()> {
	crate::database::workload::require_single_database(&settings)?;
	require_migrated(&settings).await?;
	let config = Config::from_settings(&settings)?;
	let pool = crate::database::runtime::connect_egress(&config.database_url).await?;
	let mut store = crate::store::Store::from_gateway_pool(pool, config.deployment.clone())
		.await?
		.with_data_protection_floor(settings.deployment.floor())
		.with_offering(settings.deployment.offering)
		.with_capacity(settings.deployment.capacity()?);
	configure_egress_broker(&mut store, &settings.provider_credentials)?;
	let group = std::env::var("AIDASH_EGRESS_IP_GROUP").ok();
	let gateway = super::EgressGateway::bind(&store, &config, group).await?;
	crate::telemetry::initialize();
	crate::apps::collections::scope_token::warn_without_dedicated_key();
	let coordinator = ShutdownCoordinator::new(Duration::from_secs(20));
	let mut stopped = coordinator.subscribe();
	let mut tasks = aidash_runtime::Supervisor::new(Duration::from_secs(20));
	let stopping = tasks.stop_receiver();
	tasks.spawn_service(
		"egress gateway",
		super::runtime_task(|| gateway.run(stopping)),
	);
	tasks.spawn_service(
		"metrics",
		super::runtime_task(|| {
			crate::apps::execution::services::metrics::run(
				None,
				None,
				coordinator.clone(),
				vec![("egress", store.pool.clone())],
			)
		}),
	);
	tasks
		.run_with_shutdown(
			async {
				// allow-same-task-mux: top-level egress gateway shutdown signal handler; no DB tx, provider, or Runner work
				tokio::select! {
					_ = shutdown_signal() => {},
					_ = stopped.recv() => {},
				}
			},
			|| {
				coordinator.shutdown();
			},
		)
		.await
		.map_err(Into::into)
}
