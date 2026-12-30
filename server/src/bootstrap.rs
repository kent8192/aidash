//! Native application startup and background task supervision.
use crate::database::runtime::ProcessPools;
use crate::{
	Error, Result,
	bus::EventBus,
	config::{Config, settings::ProjectSettings},
	federation::Federation,
	harness::Harness,
	registry::Registry,
	store::Store,
};
use reinhardt::InjectionContext;
use reinhardt::db::backends::DatabaseConnection as BackendConnection;
use reinhardt::server::ShutdownCoordinator;
use std::{sync::Arc, time::Duration};
use tokio::{
	sync::{Notify, watch},
	task::JoinHandle,
};

/// Which build a binary belongs to and the Offerings it runs.
pub mod build;
/// Assemble management adapters before any runtime settings are resolved.
pub mod management;
pub(crate) mod workload;
pub use crate::database::cells::follow as follow_cell_policy;
pub use workload::attachment::serve as serve_secret_attachment;

pub fn management_commands() -> reinhardt::commands::CommandRegistry {
	let mut registry = reinhardt::commands::CommandRegistry::new();
	registry.register_capability(Box::new(
		crate::apps::identity::services::node_purge::copy::Command::Check,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::node_purge::copy::Command::Stage,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::node_purge::copy::Command::Move,
	));
	registry.register_capability(Box::new(crate::database::setup_roles::Command));
	registry.register_capability(Box::new(
		crate::apps::execution::services::worker::RunWorker,
	));
	registry.register_capability(Box::new(
		crate::apps::execution::services::schema::ApiContract,
	));
	registry.register_capability(Box::new(
		crate::apps::execution::services::execution_pod_command::Command,
	));
	for command in crate::apps::execution::services::node_commands::commands() {
		registry.register_capability(command);
	}
	registry.register_capability(Box::new(
		crate::apps::federation::peer::services::key_commands::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::operations::services::diagnostics::Diagnostics,
	));
	registry.register_capability(Box::new(
		crate::apps::operations::services::migration_seeds::MigrationSeeds,
	));
	registry.register_capability(Box::new(
		crate::semantic::services::memory_recovery::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::secret_store_recovery::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::bootstrap_command::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::demo_data::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::subject_credential_command::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::deployment_administrator_token::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::provider_credential_command::Command,
	));
	registry.register_capability(Box::new(
		crate::apps::identity::services::embedding_settings_command::Command,
	));
	registry.register_capability(Box::new(
		crate::authorization::execution::conductor::work_queues::judge::command::Command,
	));
	registry
}

/// Which part of a Deployment this process runs. It selects the Capability
/// Token key a Tenant Secret call signs with (ADR 0095).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessRole {
	/// HTTP and background workers in one process.
	Serve,
	/// HTTP only; no agent work runs here.
	Server,
	/// Background workers only.
	Worker,
}

enum DatabaseSource {
	Process,
	Provided(BackendConnection),
}

/// Populate the same request container used by native runserver and HTTP fixtures.
pub async fn initialize(
	context: &InjectionContext,
	settings: &ProjectSettings,
	connection: BackendConnection,
) -> Result<Federation> {
	initialize_as(
		context,
		settings,
		DatabaseSource::Provided(connection),
		ProcessRole::Serve,
	)
	.await
}

/// Open and register the fixed pools for one server or worker process.
pub(crate) async fn initialize_process(
	context: &InjectionContext,
	settings: &ProjectSettings,
	role: ProcessRole,
) -> Result<Federation> {
	initialize_as(context, settings, DatabaseSource::Process, role).await
}

async fn initialize_as(
	context: &InjectionContext,
	settings: &ProjectSettings,
	database: DatabaseSource,
	role: ProcessRole,
) -> Result<Federation> {
	// Native runserver/worker also need the application response logs. An
	// embedding host's existing subscriber keeps ownership of logging.
	crate::telemetry::initialize();
	let mut config = Config::from_settings(settings)?;
	// Page reading is configured before registry validation reads which
	// providers are available.
	crate::apps::execution::services::research::configure(
		&settings.research_providers,
		&crate::config::settings::profile(),
	)?;
	let cache_salt = settings.cache_salt.node_keys(&settings.core.secret_key)?;
	// Only availability and the current key version; never key material.
	match &cache_salt {
		Some(keys) => tracing::info!(
			current_key_version = keys.current(),
			"Tenant Cache Salt available"
		),
		None => tracing::warn!("no Cache Salt Key configured; Native Runs will be rejected"),
	}
	let mut store = match database {
		DatabaseSource::Process => {
			crate::apps::execution::repositories::task_pods::check_spool().await?;
			let pools = ProcessPools::connect(&config.database_url).await?;
			let store = Store::from_process_pools(pools, config.deployment.clone()).await?;
			let scope = aidash_application::tenancy::TenancyScope::Deployment(
				aidash_application::tenancy::DeploymentScopeReason::DeploymentAdministratorList,
			);
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							crate::apps::identity::repositories::execution_settings::validate_task_pods(
								tx.as_mut(),
								&config.scratch_policy.task_pods,
							)
							.await
						})
						.await?;
					crate::apps::execution::repositories::task_pods::storage::pin_existing(
						outside,
						&store,
						&config.scratch_policy.task_pods,
					)
					.await
				},
			))
			.await?;
			store
		}
		DatabaseSource::Provided(connection) => {
			let pool = connection
				.into_postgres()
				.ok_or_else(|| Error::Invalid("Aidash requires PostgreSQL".into()))?;
			Store::from_pool(pool, config.deployment.clone()).await?
		}
	};
	if role != ProcessRole::Worker {
		let databases = &settings.core.databases;
		store.cells = Arc::new(crate::database::cells::Cells::new(
			migrations::cell_aliases(databases.keys())?
				.into_iter()
				.map(|alias| (alias["cell_".len()..].to_owned(), databases[alias].to_url())),
		));
		store
			.capabilities
			.require_egress_isolation(settings.provider_credentials.store.is_some())?;
	}
	let keys = configure_deployment_keys(
		settings.deployment.key.as_ref(),
		&settings.core.base_dir,
		config.deployment.clone(),
		// Federation signs protocol requests while a submission holds Work.
		store.control_pool.clone(),
	)
	.await?;
	if let Some(keys) = &keys {
		use aidash_application::federation::key::DeploymentKeys;
		config.deployment_key = Some(
			keys.signing(chrono::Utc::now().timestamp().max(0) as u64)
				.await?
				.key,
		);
	}
	let mut store = store
		.with_dashboard_policy(config.dashboard_policy())
		.with_cache_salt(cache_salt)
		.with_journal_cache(Arc::new(
			crate::cache::JournalCache::from_config(&crate::cache::CacheConfig::from_settings(
				&settings.cache,
				&settings.journal_cache,
			)?)
			.await,
		))
		.with_keyless_origins(settings.keyless_endpoints.origins()?)
		.with_hosted_model_origins(settings.deployment.hosted_origins()?)
		.with_egress(aidash_integrations::federation::Egress {
			enabled: config.federation,
			key: config.deployment_key.clone(),
			keys: keys
				.map(|keys| keys as Arc<dyn aidash_application::federation::key::DeploymentKeys>),
		})
		.with_data_protection_floor(settings.deployment.floor())
		.with_offering(settings.deployment.offering)
		.with_conductor_requests(settings.deployment.conductor_requests_enabled)
		.with_image_hold_recovery(settings.deployment.image_hold_recovery_enabled)
		.with_journal_outer_edges(settings.deployment.journal_outer_edges_enabled)
		.with_test_limit_ceilings(settings.workbench_test_limits.ceilings()?)
		.with_duties(settings.duties.poll()?)
		.with_preview_limits(settings.preview_limits.limits()?)
		.with_capacity(settings.deployment.capacity()?)
		.with_preview(
			config
				.preview
				.as_ref()
				.map(|preview| preview.domain.clone()),
			config.preview.as_ref().map(|preview| preview.pod_port),
		);
	store.http_services = Arc::downgrade(context.singleton_scope());
	store.egress_prices = config.egress_prices;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		configure_provider_credentials(outside, &mut store, &settings.provider_credentials).await
	}))
	.await?;
	configure_plan_connections(&mut store, &settings.provider_credentials)?;
	build::current().extension.install(&mut store)?;
	config.tier_limits = build::current().extension.tier_limits(&store)?;
	store.schedule_tier = config.tier_limits.clone();
	let oauth = Arc::new(aidash_integrations::oauth::McpOAuth::new()?);
	configure_oauth_connections(
		&mut store,
		Some((oauth.clone(), oauth)),
		&settings.provider_credentials,
		role,
	)?;
	configure_tenant_secrets(&mut store, &settings.provider_credentials, role)?;
	configure_site_signins(&mut store);
	let registry = Registry::new(store.pool.clone(), &store.deployment)?
		.with_keyless_origins(store.keyless.clone())
		.with_provider_credentials(store.provider_credentials.is_some())
		.with_plan_connections(store.plan_connections.is_some())
		.with_tenant_secrets(store.tenant_secrets.is_some());
	crate::database::run_owner(crate::database::run_root(async |outside| {
		registry.seed_system(outside).await
	}))
	.await?;
	let client = reqwest::Client::builder()
		.timeout(Duration::from_secs(120))
		.connect_timeout(Duration::from_secs(10))
		.redirect(reqwest::redirect::Policy::none())
		.build()?;
	let federation = Federation {
		sandbox: Default::default(),
		store,
		registry,
		config,
		client,
		notify: Arc::new(Notify::new()),
	}
	.bind_in_process();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			crate::apps::workspaces::repositories::attachment_backfill::run(
				outside,
				&federation.store,
			)
			.await?;
			// Persist removed restrictions even for inactive Identities before this
			// policy can serve requests or start workers. Provider IO is unnecessary.
			crate::apps::identity::services::sign_in::check_restrictions(outside, &federation)
				.await?;
			dashboard_authority(&federation)
				.reconcile_policy(outside)
				.await?;
			if let Some(sign_in) = &federation.config.sign_in {
				sign_in.reconcile(outside, &federation).await?;
			}
			Ok::<_, Error>(())
		},
	))
	.await?;
	context.set_singleton(settings.clone());
	context.set_singleton(federation.clone());
	context.set_singleton(reinhardt::di::KeyedFactoryOutput::<
		reinhardt::di::SelfKey<crate::sse::Service>,
		crate::sse::Service,
	>::new(crate::sse::Service::new(
		crate::sse::Settings::from_env()?,
	)));
	let http_settings = crate::http::Settings::from_env()?;
	crate::database::authority_change::validate(http_settings.timeout)?;
	context.set_singleton(reinhardt::di::KeyedFactoryOutput::<
		reinhardt::di::SelfKey<crate::http::Protection>,
		crate::http::Protection,
	>::new(crate::http::Protection::with_memory_budgets(
		http_settings,
		federation.store.step_admission.memory().clone(),
		federation.store.step_admission.http_memory().clone(),
		Some(federation.config.transaction_seed_key),
	)));
	Ok(federation)
}

/// The Egress gateway keeps admission, limits, recording and package-index
/// rewriting. A Secret Manager Store seals a Tenant Secret's hosts with its
/// value, so the gateway cannot read the value and must forward a
/// secret-bearing request to the Tenant Secret broker (ADR 0095). Without one
/// it refuses to start rather than silently reading nothing.
pub fn require_egress_broker(store: &Store) -> Result<()> {
	let secret_manager = store
		.provider_credentials
		.as_ref()
		.is_some_and(|credentials| credentials.store.seals_secret_hosts());
	let brokered = store
		.tenant_secrets
		.as_ref()
		.is_some_and(|tenant_secrets| tenant_secrets.calls.is_some());
	require_egress_broker_settings(secret_manager, brokered)
}

/// The refusal decision itself, so startup coverage names both inputs.
pub fn require_egress_broker_settings(secret_manager: bool, brokered: bool) -> Result<()> {
	if secret_manager && !brokered {
		return Err(Error::Invalid(
			"the Egress gateway needs provider_credentials.settings.tenant_secret_broker \
			 {endpoint, issuer, audience, kid} on this Secret Manager Store (#310)"
				.into(),
		));
	}
	Ok(())
}

struct EgressGateway {
	listener: tokio::net::TcpListener,
	scopes: Arc<crate::apps::execution::repositories::scope_egress::DurableScopes>,
	settings: aidash_integrations::egress::GatewaySettings,
}

/// The App API the gateway forwards Script tool calls to. Unset or blank turns the
/// route off; a value that is not a plain HTTP(S) origin stops startup.
fn app_api_address(
	raw: Option<std::ffi::OsString>,
) -> Result<Option<aidash_integrations::egress::AppApiAddress>> {
	let invalid = || {
		Error::Invalid(
			"AIDASH_APP_API_URL must be an http or https URL with a host and no credentials, query or fragment"
				.into(),
		)
	};
	let Some(raw) = raw else { return Ok(None) };
	let raw = raw.into_string().map_err(|_| invalid())?;
	if raw.trim().is_empty() {
		return Ok(None);
	}
	let base_url = reqwest::Url::parse(raw.trim()).map_err(|_| invalid())?;
	if !matches!(base_url.scheme(), "http" | "https")
		|| base_url.host_str().is_none()
		|| !base_url.username().is_empty()
		|| base_url.password().is_some()
		|| base_url.query().is_some()
		|| base_url.fragment().is_some()
	{
		return Err(invalid());
	}
	Ok(Some(aidash_integrations::egress::AppApiAddress {
		base_url,
	}))
}

impl EgressGateway {
	async fn bind(store: &Store, config: &Config, group: Option<String>) -> Result<Self> {
		use crate::apps::execution::repositories::scope_egress::{DurableScopes, ScratchAuthority};
		let egress = store
			.capabilities
			.0
			.egress
			.as_ref()
			.ok_or_else(|| Error::Invalid("the Egress capability must be configured".into()))?;
		if project_egress_group_invalid(&egress.tenant_groups, group.as_deref()) {
			return Err(Error::Invalid(
				"unexpected or missing AIDASH_EGRESS_IP_GROUP".into(),
			));
		}
		require_egress_broker(store)?;
		#[cfg(unix)]
		if let Err(error) = aidash_runtime::open_files::raise_soft_limit() {
			tracing::warn!(%error, "could not raise the Egress gateway soft open-file limit");
		}
		let app_api_signing_key = crate::apps::collections::scope_token::signing_key_from_seed(
			&config.transaction_seed_key,
		)?
		.to_vec();
		let app_api = app_api_address(std::env::var_os("AIDASH_APP_API_URL"))?;
		Ok(Self {
			listener: tokio::net::TcpListener::bind(egress.listen).await?,
			scopes: Arc::new(
				DurableScopes::new(
					store.clone(),
					Arc::new(ScratchAuthority::new(
						store.clone(),
						config.scratch_policy.clone(),
					)),
				)
				.with_prices(config.egress_prices)
				.with_app_api_signing_key(app_api_signing_key),
			),
			settings: aidash_integrations::egress::GatewaySettings {
				attacher: Default::default(),
				app_api,
				memory_limit_bytes: egress.memory_limit_bytes,
				group,
				tenant_groups: egress.tenant_groups.clone(),
			},
		})
	}

	async fn run(self, stopping: watch::Receiver<bool>) -> Result<()> {
		aidash_integrations::egress::serve_with_scopes(
			self.listener,
			self.scopes,
			self.settings,
			stopping,
		)
		.await
		.map_err(Into::into)
	}
}

fn project_egress_group_invalid(
	groups: &std::collections::HashMap<String, String>,
	group: Option<&str>,
) -> bool {
	match group {
		Some("shared") => false,
		Some(group) => !groups.values().any(|assigned| assigned == group),
		None => !groups.is_empty(),
	}
}

/// Process-owned supervisor; dropping it cancels the supervisor and its JoinSets.
pub struct RuntimeTasks {
	stopping: watch::Sender<bool>,
	supervisor: Option<JoinHandle<Result<()>>>,
}

impl RuntimeTasks {
	pub async fn start(
		federation: Federation,
		worker_count: usize,
		coordinator: ShutdownCoordinator,
		event_streams: Option<crate::sse::Service>,
	) -> Result<Self> {
		let (stopping, mut requested) = watch::channel(false);
		let mut tasks = aidash_runtime::Supervisor::new(Duration::from_secs(20));
		let receiver = tasks.stop_receiver();
		if event_streams.is_some()
			&& let Some(egress) = &federation.store.capabilities.0.egress
			&& egress.in_process
		{
			federation
				.store
				.capabilities
				.require_egress_isolation(federation.store.provider_credentials.is_some())?;
			let gateway = EgressGateway::bind(&federation.store, &federation.config, None).await?;
			tasks.spawn_service(
				"egress gateway",
				runtime_task(|| gateway.run(receiver.clone())),
			);
		}
		if event_streams.is_some()
			&& let Some(preview) = &federation.config.preview
			&& preview.in_process
		{
			// The Self-hosted default: the API process is also the Preview
			// gateway. Helm runs it apart and turns `in_process` off there.
			let listener = tokio::net::TcpListener::bind(preview.listen).await?;
			let authority = Arc::new(crate::apps::execution::repositories::previews::Gateway {
				store: federation.store.clone(),
				domain: preview.domain.clone(),
				runtime: Some(federation.clone()),
			});
			let stopping = receiver.clone();
			tasks.spawn_service(
				"preview gateway",
				runtime_task(|| async move {
					aidash_integrations::preview::serve(listener, authority, stopping)
						.await
						.map_err(Into::into)
				}),
			);
		}
		tasks.spawn_worker("sandbox", federation.sandbox.clone().run(receiver.clone()));
		spawn_metrics(&mut tasks, || {
			crate::apps::execution::services::metrics::run(
				Some(federation.store.pool.clone()),
				operation_runner(&federation.store).ok(),
				coordinator.clone(),
				[
					Some(("work", federation.store.pool.clone())),
					Some(("control", federation.store.control_pool.clone())),
					federation
						.store
						.process_recovery_pool
						.clone()
						.map(|pool| ("recovery", pool)),
				]
				.into_iter()
				.flatten()
				.collect(),
			)
		});
		if let Some(service) = event_streams.clone() {
			let url = federation.config.nats_url.clone();
			let node = federation.config.deployment.to_string();
			let stopping = receiver.clone();
			tasks.spawn_service(
				"event streams",
				runtime_task(|| async move { service.run(&url, &node, stopping).await }),
			);
		}
		let recovery_runtime = federation.for_recovery().await?;
		let (active_recovery, aborted_recovery) =
			transaction_recovery_coordinators(&recovery_runtime).await?;
		let worker_runtime = federation.for_runtime_workers().await?;
		tasks.spawn_service(
			"transaction coordinator",
			crate::database::provider_io::run_service("transaction coordinator", move |outside| {
				let (active, aborted) = (active_recovery.clone(), aborted_recovery.clone());
				Box::pin(async move {
					aidash_runtime::transactions::run_coordinator(outside, active, aborted).await
				})
			}),
		);
		let participant = transaction_participant(&recovery_runtime);
		tasks.spawn_service(
			"transaction participant",
			crate::database::provider_io::run_service("transaction participant", move |outside| {
				let participant = participant.clone();
				Box::pin(async move {
					aidash_runtime::transactions::run_participant(outside, participant).await
				})
			}),
		);
		let generation_runtime = worker_runtime.clone();
		tasks.spawn_service(
			"generation reconciliation",
			aidash_runtime::generation::run(move || {
				let runtime = generation_runtime.clone();
				async move {
					crate::database::run_owner(crate::database::run_root(async |outside| {
						crate::generation::provision::reconcile(outside, &runtime).await
					}))
					.await
					.map_err(aidash_application::Error::from)
				}
			}),
		);
		tasks.spawn_service(
			"semantic worker",
			runtime_task(|| crate::semantic::worker::run(worker_runtime.clone())),
		);
		tasks.spawn_service(
			"tenant re-embedding",
			runtime_task(|| crate::semantic::worker::run_reembedding(worker_runtime.store.clone())),
		);
		if event_streams.is_some() {
			if federation.store.cells.multiple() {
				tasks.spawn_service(
					"Cell policy refresh",
					runtime_task(|| follow_cell_policy(federation.store.clone())),
				);
			}
			tasks.spawn_service(
				"event bus",
				runtime_task(|| EventBus::run(federation.clone())),
			);
			if crate::apps::tenant_apps::pod_runtime::available(&federation.store) {
				tasks.spawn_service(
					"app pods",
					runtime_task(|| {
						crate::apps::tenant_apps::pod_runtime::run(
							federation.store.clone(),
							receiver.clone(),
						)
					}),
				);
			}
			let (store, stopping) = (federation.store.clone(), receiver.clone());
			tasks.spawn_service(
				"marketplace audience delivery",
				runtime_task(|| {
					crate::database::provider_io::run_service(
						"marketplace audience delivery",
						move |outside| {
							let (store, stopping) = (store.clone(), stopping.clone());
							Box::pin(async move {
								crate::marketplace::resume_deliveries(outside, store, stopping)
									.await
							})
						},
					)
				}),
			);
		}
		tasks.spawn_service(
			"card writer sweep",
			runtime_task(|| {
				crate::apps::execution::repositories::settle::sweep(
					federation.clone(),
					receiver.clone(),
				)
			}),
		);
		if let Some(provider_credentials) = federation.store.provider_credentials.clone() {
			let mut stopping = receiver.clone();
			let connections = event_streams
				.as_ref()
				.and(federation.store.oauth_connections.clone());
			let store = federation.store.clone();
			tasks.spawn_service(
				"provider credential reconciliation",
				runtime_task(|| async move {
					let mut cursor = None;
					let mut connection_cursor = None;
					let mut client_cursor = None;
					loop {
						if *stopping.borrow() {
							return Ok(());
						}
						match crate::database::run_owner(crate::database::run_root(
							async |outside| {
								provider_credentials.reconcile_page(outside, cursor).await
							},
						))
						.await
						{
							Ok(result) => {
								cursor = result.next;
								if result.failed != 0 {
									tracing::warn!(
										failed = result.failed,
										"Provider Credential cleanup is pending"
									);
								}
							}
							Err(_) => tracing::warn!(
								"Provider Credential reconciliation inventory unavailable"
							),
						}
						let secrets = provider_credentials.store.clone();
						let swept =
							crate::database::provider_io::try_isolated_root(move |outside| {
								Box::pin(async move { secrets.sweep_retired(outside).await })
							})
							.await;
						if !matches!(swept, Ok(Ok(0))) {
							tracing::warn!("the names of deleted secrets were not all swept");
						}
						let clients = store.clone();
						match crate::database::provider_io::try_isolated_root(move |outside| {
							Box::pin(async move {
								crate::apps::identity::services::oauth_clients::sweep(
									outside,
									&clients,
									client_cursor,
								)
								.await
							})
						})
						.await
						{
							Ok(Ok(page)) => {
								client_cursor = page.next;
								if page.failed != 0 {
									tracing::warn!(
										failed = page.failed,
										"OAuth Client secret cleanup is pending"
									);
								}
							}
							_ => tracing::warn!("OAuth Client cleanup inventory unavailable"),
						}
						if let Some(connections) = &connections {
							let connections = connections.clone();
							match crate::database::provider_io::try_isolated_root(move |outside| {
								Box::pin(async move {
									connections.prune_page(outside, connection_cursor).await
								})
							})
							.await
							{
								Ok(Ok(page)) => {
									connection_cursor = page.next;
									if page.failed != 0 {
										tracing::warn!(
											failed = page.failed,
											"OAuth Connection cleanup is pending"
										);
									}
								}
								_ => {
									tracing::warn!("OAuth Connection cleanup inventory unavailable")
								}
							}
						}
						let _ =
							tokio::time::timeout(Duration::from_secs(60), stopping.changed()).await;
					}
				}),
			);
		}
		if !federation.config.marketplace.connections.is_empty() {
			let (runtime, stopping) = (federation.clone(), receiver.clone());
			tasks.spawn_service(
				"marketplace recalls",
				runtime_task(|| {
					crate::apps::registry::services::marketplace_recalls::run(runtime, stopping)
				}),
			);
		}
		for (name, service) in build::current()
			.extension
			.services(&federation, receiver.clone())
		{
			tasks.spawn_service(name, runtime_task(|| service));
		}
		if let Some(tenant_secrets) = federation.store.tenant_secrets.clone() {
			let mut stopping = receiver.clone();
			tasks.spawn_service(
				"tenant secret reconciliation",
				runtime_task(|| async move {
					let mut cursor = None;
					loop {
						if *stopping.borrow() {
							return Ok(());
						}
						match crate::database::run_owner(crate::database::run_root(
							async |outside| tenant_secrets.reconcile_page(outside, cursor).await,
						))
						.await
						{
							Ok(result) => {
								cursor = result.next;
								if result.failed != 0 {
									tracing::warn!(
										failed = result.failed,
										"Tenant Secret cleanup is pending"
									);
								}
							}
							Err(_) => {
								tracing::warn!("Tenant Secret reconciliation inventory unavailable")
							}
						}
						let _ =
							tokio::time::timeout(Duration::from_secs(60), stopping.changed()).await;
					}
				}),
			);
		}
		let activation = crate::activation::Runtime::new(
			worker_runtime.clone(),
			crate::activation::Settings::from_env()?,
			worker_count > 0,
		);
		let activation_drain = spawn_activation_service(&mut tasks, &worker_runtime, &activation);
		if std::env::var_os("AIDASH_CAPABILITY_PROFILE").is_some() {
			let operations = federation.for_runtime_workers().await?;
			// Each loop is its own service, so a panic names the loop that ended (#787).
			use aidash_application::ports::capabilities::processing::CapabilityBackgroundJobs as _;
			let store = operations.store;
			let (jobs, stopping) = (store.clone(), receiver.clone());
			tasks.spawn_service(
				"capabilities.execution",
				crate::database::provider_io::run_service(
					"capabilities.execution",
					move |outside| {
						let (jobs, stopping) = (jobs.clone(), stopping.clone());
						Box::pin(async move {
							aidash_runtime::capabilities::execution_loop(
								outside,
								&operation_processing_repository(&jobs),
								&runner_transport(&jobs),
								stopping,
							)
							.await
						})
					},
				),
			);
			let (jobs, stopping) = (store.clone(), receiver.clone());
			tasks.spawn_service(
				"capabilities.read_recheck",
				crate::database::provider_io::run_service(
					"capabilities.read_recheck",
					move |outside| {
						let (jobs, stopping) = (jobs.clone(), stopping.clone());
						Box::pin(async move {
							aidash_runtime::capabilities::read_recheck_loop(
								outside,
								&operation_processing_repository(&jobs),
								stopping,
							)
							.await
						})
					},
				),
			);
			let (jobs, stopping) = (recovery_runtime.store.clone(), receiver.clone());
			tasks.spawn_service("capabilities.read_recheck_maintenance", async move {
				crate::apps::execution::capabilities::services::operations::read_recheck_maintenance(
					&jobs, stopping,
				)
				.await
			});
			let (jobs, stopping) = (store.clone(), receiver.clone());
			tasks.spawn_service("capabilities.network", async move {
				capability_background_jobs(&jobs).network(stopping).await
			});
			let (jobs, stopping) = (store.clone(), receiver.clone());
			tasks.spawn_service("capabilities.references", async move {
				capability_background_jobs(&jobs).references(stopping).await
			});
			let (jobs, stopping) = (recovery_runtime.store.clone(), receiver.clone());
			tasks.spawn_service("capabilities.reclamation", async move {
				capability_background_jobs(&jobs)
					.reclamation(stopping)
					.await
			});
		}
		if federation.config.dashboard_session().is_some() {
			tasks.spawn_service(
				"dashboard session refresh",
				runtime_task(|| {
					crate::dashboard_auth::refresh_active(
						recovery_runtime.clone(),
						receiver.clone(),
					)
				}),
			);
		} else {
			let (runtime, stopping) = (recovery_runtime.clone(), receiver.clone());
			tasks.spawn_service(
				"dashboard display retention",
				runtime_task(|| {
					crate::database::provider_io::run_service(
						"dashboard display retention",
						move |outside| {
							let (runtime, stopping) = (runtime.clone(), stopping.clone());
							Box::pin(async move {
								crate::dashboard_auth::enforce_display_retention(
									outside, runtime, stopping,
								)
								.await
							})
						},
					)
				}),
			);
		}
		if federation.config.common_auth.is_some() {
			let runtime = federation.clone();
			tasks.spawn_service(
				"identity restorations",
				runtime_task(|| {
					watched_loop::run(
						"identity restorations",
						std::time::Duration::from_secs(30),
						move |_| {
							let runtime = runtime.clone();
							async move {
								match crate::database::run_owner(crate::database::run_root(
									async |outside| {
										crate::dashboard_auth::settle_restorations(
											outside, &runtime,
										)
										.await
									},
								))
								.await
								{
									Ok(0) => {}
									Ok(left) => {
										tracing::warn!(
											left,
											"identity restorations are not withdrawn"
										);
									}
									Err(error) => {
										tracing::warn!(%error, "identity restorations were not read");
									}
								}
							}
						},
					)
				}),
			);
		}
		// Every replica runs the Duty time triggers; SKIP LOCKED and the tick
		// key keep a scheduled time to one Task (#557, #1011).
		let scheduler = federation.clone();
		tasks.spawn_service(
			"duties",
			runtime_task(|| {
				watched_loop::run("duties", federation.store.duty_poll, move |_| {
					let scheduler = scheduler.clone();
					async move {
						match crate::database::run_owner(crate::database::run_root(
							async |outside| {
								crate::apps::workspaces::services::duties::pass(
									outside,
									&scheduler,
									chrono::Utc::now(),
								)
								.await
							},
						))
						.await
						{
							Ok(pass) if !pass.started.is_empty() || !pass.stopped.is_empty() => {
								tracing::info!(
									started = pass.started.len(),
									skipped = pass.skipped.len(),
									failed = pass.failed.len(),
									stopped = pass.stopped.len(),
									"schedules pass"
								);
							}
							Ok(_) => {}
							Err(error) => tracing::warn!(%error, "schedules pass failed"),
						}
						// Soft Limit mail of Budgets rides the same loop (#1012).
						if let Err(error) =
							crate::database::run_owner(crate::database::run_root(async |outside| {
								crate::apps::identity::services::budgets::notice_pass(
									outside, &scheduler,
								)
								.await
							}))
							.await
						{
							tracing::warn!(%error, "budget notice pass failed");
						}
					}
				})
			}),
		);
		// Every replica runs the renewal; each extends a grant only from the expiry
		// it read, so a grant is renewed once per window (ADR 0109).
		let renewals = federation.clone();
		tasks.spawn_service(
			"remote-grant-renewal",
			runtime_task(|| {
				watched_loop::run(
					"remote-grant-renewal",
					Duration::from_secs(300),
					move |_| {
						let renewals = renewals.clone();
						async move {
							match crate::database::run_owner(crate::database::run_root(
								async |outside| {
									crate::apps::identity::services::remote_renewal::sweep(
										outside, &renewals,
									)
									.await
								},
							))
							.await
							{
								Ok(pass) if pass.renewed + pass.chain_broken + pass.failed > 0 => {
									tracing::info!(
										renewed = pass.renewed,
										chain_broken = pass.chain_broken,
										failed = pass.failed,
										"Remote Grant renewal pass"
									);
								}
								Ok(_) => {}
								Err(error) => {
									tracing::warn!(%error, "Remote Grant renewal pass failed");
								}
							}
						}
					},
				)
			}),
		);
		let reopening = recovery_runtime.clone();
		tasks.spawn_service(
			"thread-reopening",
			runtime_task(|| {
				watched_loop::run("thread-reopening", Duration::from_secs(10), move |_| {
					let runtime = reopening.clone();
					async move {
						if let Err(error) =
							crate::database::run_owner(crate::database::run_root(async |outside| {
								crate::apps::workspaces::services::reopening::sweep(
									outside, &runtime,
								)
								.await
							}))
							.await
						{
							tracing::warn!(%error, "Thread reopening sweep failed");
						}
					}
				})
			}),
		);
		// Every replica scales Work Queues from the signals of their item Task
		// trees; the Card lock skips a Card another replica holds (#1403).
		let queues = recovery_runtime.clone();
		tasks.spawn_service(
			"work-queue-evaluation",
			runtime_task(|| {
				watched_loop::run(
					"work-queue-evaluation",
					crate::authorization::execution::conductor::work_queues::EVALUATION_INTERVAL,
					move |_| {
						let runtime = queues.clone();
						async move {
							if let Err(error) = Box::pin(
							crate::authorization::execution::conductor::work_queues::evaluation_pass(
								&runtime,
							),
						)
						.await
						{
							tracing::warn!(%error, "Work Queue evaluation pass failed");
						}
						}
					},
				)
			}),
		);
		// A finished sign-in, a new key or an answered account hands the Cards that
		// waited for it to the Card Writer at once. The pass above is the fallback.
		let (wakes, mut stop_wakes) = (recovery_runtime.clone(), receiver.clone());
		tasks.spawn_service("external-agent-card-wakes", async move {
			use crate::authorization::execution::conductor::work_queues;
			while !*stop_wakes.borrow() {
				tokio::select! {
					_ = stop_wakes.changed() => break,
					() = crate::apps::execution::repositories::external_agent_profiles::card_wake() => {}
				}
				if let Err(error) =
					crate::database::run_owner(crate::database::run_root(async |outside| {
						work_queues::drain_external_agent_profile_wakes(
							outside,
							&wakes,
							chrono::Utc::now(),
						)
						.await
					}))
					.await
				{
					tracing::warn!(%error, "External Agent Card wake failed");
				}
			}
			Ok(())
		});
		let journal_reconcile = recovery_runtime.clone();
		tasks.spawn_service(
			"subnode-journal-reconcile",
			runtime_task(|| {
				watched_loop::run(
				"subnode-journal-reconcile",
				crate::authorization::execution::conductor::journal::reconcile::RECONCILE_INTERVAL,
				move |_| {
					let runtime = journal_reconcile.clone();
					async move {
						if let Err(error) =
							crate::database::run_owner(crate::database::run_root(async |outside| {
								crate::authorization::execution::conductor::journal::reconcile::reconcile(outside,
								&runtime,
							).await
							}))
							.await
						{
							tracing::warn!(%error, "Subnode Journal reconcile failed");
						}
					}
				},
			)
			}),
		);
		if recovery_runtime.store.capabilities.0.runner.is_some() {
			let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
			let (observer, shutdown) = (store.clone(), stopping.clone());
			let commits = recovery_runtime.notify.clone();
			tasks.spawn_service(
				"Task Pod placement",
				crate::database::provider_io::run_service("Task Pod placement", move |outside| {
					let (observer, commits, shutdown) =
						(observer.clone(), commits.clone(), shutdown.clone());
					Box::pin(async move {
						crate::apps::execution::repositories::placement::watch_releases(
							outside, &observer, commits, shutdown,
						)
						.await
					})
				}),
			);
			tasks.spawn_service(
				"Task Pod leases",
				crate::database::provider_io::run_service("Task Pod leases", move |outside| {
					let (store, stopping) = (store.clone(), stopping.clone());
					Box::pin(async move {
						crate::apps::execution::capabilities::services::operations::task_pod_leases(
							outside, &store, stopping,
						)
						.await
					})
				}),
			);
			let store = recovery_runtime.store.clone();
			tasks.spawn_service(
				"Task Layer storage",
				runtime_task(|| {
					watched_loop::run("task-layer-storage", Duration::from_secs(10), move |_| {
						let store = store.clone();
						async move {
							if let Err(error) =
								crate::apps::execution::repositories::task_pods::storage::tick(
									&store,
								)
								.await
							{
								tracing::warn!(%error,"Task Layer storage reconciliation failed");
							}
						}
					})
				}),
			);
			let store = recovery_runtime.store.clone();
			tasks.spawn_service(
				"Task Pod warm pool",
				runtime_task(|| {
					watched_loop::run("task-pod-pool", Duration::from_secs(2), move |_| {
						let store = store.clone();
						async move {
							if let Err(error) = crate::database::provider_io::run_owner(
								crate::database::provider_io::run_root(async |outside| {
									crate::apps::execution::repositories::task_pods::pool::reconcile(
										outside, &store,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error,"Task Pod warm pool reconciliation failed");
							}
						}
					})
				}),
			);
			let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
			tasks.spawn_service("Task Layer checkpoints", crate::database::provider_io::run_service("Task Layer checkpoints", move |outside| {
	let (store, stopping) = (store.clone(), stopping.clone());
	Box::pin(async move {
		crate::apps::execution::capabilities::services::operations::task_layer_checkpoints(outside, &store, stopping).await
	})
}));
			// The Checkpoint Tree Materializer runs beside, never inside, the
			// Layer outbox (ADR 0255 §3b).
			{
				use crate::apps::execution::repositories::task_pods::{fold, materialize};
				for _ in 0..fold::WORKERS {
					let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
					tasks.spawn_service(
						"Task Layer Fold",
						crate::database::provider_io::run_service(
							"Task Layer Fold",
							move |outside| {
								let (store, stopping) = (store.clone(), stopping.clone());
								Box::pin(
									async move { fold::worker(outside, &store, stopping).await },
								)
							},
						),
					);
				}
				for _ in 0..materialize::WORKERS {
					let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
					tasks.spawn_service(
						"Checkpoint Tree materializer",
						crate::database::provider_io::run_service(
							"Checkpoint Tree materializer",
							move |outside| {
								let (store, stopping) = (store.clone(), stopping.clone());
								Box::pin(async move {
									materialize::worker(outside, &store, stopping).await
								})
							},
						),
					);
				}
				let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
				tasks.spawn_service(
					"Checkpoint Tree claim heartbeat",
					crate::database::provider_io::run_service(
						"Checkpoint Tree claim heartbeat",
						move |outside| {
							let (store, stopping) = (store.clone(), stopping.clone());
							Box::pin(async move {
								materialize::heartbeat(outside, &store, stopping).await
							})
						},
					),
				);
				let (store, stopping) = (recovery_runtime.store.clone(), receiver.clone());
				tasks.spawn_service(
					"Checkpoint Tree maintenance",
					crate::database::provider_io::run_service(
						"Checkpoint Tree maintenance",
						move |outside| {
							let (store, stopping) = (store.clone(), stopping.clone());
							Box::pin(async move {
								materialize::maintenance(outside, &store, stopping).await
							})
						},
					),
				);
			}
		}
		let retention = recovery_runtime.store.clone();
		let audit_retention_days = federation.config.tenancy.audit_retention_days;
		let serving = event_streams.is_some();
		tasks.spawn_service(
			"retention",
			// Inference progress expires minutes after its outcome, so attempts
			// orphaned on unscheduled Runs are closed first; hourly workbench
			// and Tenant purges keep their cadence on the same loop.
			runtime_task(|| {
				watched_loop::run("retention", Duration::from_secs(60), move |ticks| {
					let retention = retention.clone();
					async move {
						if ticks.is_multiple_of(60) {
							// Deleted Tenants past their grace period, and the audit
							// history that outlived an earlier purge (ADR 0061).
							if let Err(error) = crate::database::run_owner(
								crate::database::run_root(async |outside| {
									crate::apps::identity::services::tenant_purge::sweep(
										outside,
										&retention,
										audit_retention_days,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error, "Tenant purge sweep failed");
							}
							if let Err(error) = crate::database::provider_io::run_owner(
								crate::database::provider_io::run_root(async |outside| {
									crate::apps::workspaces::services::thread_retention::sweep(
										outside, &retention,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error,"Thread retention sweep failed");
							}
							if let Err(error) = crate::database::run_owner(
								crate::database::run_root(async |outside| {
									crate::apps::collections::maintenance::sweep(
										outside, &retention,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error, "Collection retention sweep failed");
							}
							if let Err(error) = crate::database::provider_io::run_owner(
								crate::database::provider_io::run_root(async |outside| {
									crate::apps::identity::services::node_purge::sweep(
										outside,
										&retention,
										audit_retention_days,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error, "Node purge sweep failed");
							}
							if let Err(error) = crate::database::run_owner(
								crate::database::run_root(async |outside| {
									crate::workbench::purge_expired(outside, &retention.pool).await
								}),
							)
							.await
							{
								tracing::warn!(%error, "agent test retention cleanup failed");
							}
							if let Err(error) = crate::database::provider_io::run_owner(
								crate::database::provider_io::run_root(async |outside| {
									crate::workbench::purge_incident_evidence(
										outside,
										&retention.pool,
									)
									.await
								}),
							)
							.await
							{
								tracing::warn!(%error, "incident evidence retention cleanup failed");
							}
						}
						for _ in 0..16 {
							match retention.close_orphaned_inference().await {
								Ok(closed) if closed > 0 => continue,
								Ok(_) => break,
								Err(error) => {
									tracing::warn!(%error, "orphaned inference attempt closure failed");
									break;
								}
							}
						}
						for _ in 0..16 {
							match retention.prune_cache_diagnostics(chrono::Utc::now()).await {
								Ok(pruned) if pruned > 0 => continue,
								Ok(_) => break,
								Err(_) => {
									tracing::warn!("cache evidence retention cleanup failed");
									break;
								}
							}
						}
						for _ in 0..16 {
							match retention.prune_inference_progress().await {
								Ok(pruned) if pruned > 0 => continue,
								Ok(_) => break,
								Err(error) => {
									tracing::warn!(%error, "inference progress retention cleanup failed");
									break;
								}
							}
						}
						if serving
							&& let Err(error) = crate::database::provider_io::run_owner(
								crate::database::provider_io::run_root(async |outside| {
									crate::apps::execution::repositories::live_previews::sweep(
										outside, &retention,
									)
									.await
								}),
							)
							.await
						{
							tracing::warn!(%error, "Live preview sweep failed");
						}
					}
				})
			}),
		);
		let mut drain_slots = vec![activation_drain];
		if worker_count > 0 {
			let pool = federation.store.pool.clone();
			let mut stopping = receiver.clone();
			tasks.spawn_service(
				"shared outage sweep",
				runtime_task(|| async move {
					while !*stopping.borrow() {
						// Workers of every node sweep; the jitter keeps them apart.
						let delay = Duration::from_millis(
							8_000 + (uuid::Uuid::new_v4().as_u128() % 4_001) as u64,
						);
						if let Ok(changed) = tokio::time::timeout(delay, stopping.changed()).await {
							if changed.is_err() {
								break;
							}
							continue;
						}
						if let Err(error) =
							crate::database::run_owner(crate::database::run_root(async |outside| {
								crate::apps::execution::repositories::outages::sweep(outside, &pool)
									.await
							}))
							.await
						{
							tracing::warn!(%error, "shared outage sweep failed");
						}
					}
					Ok(())
				}),
			);
			drain_slots.push(
				worker_runtime
					.store
					.run_drains
					.service_slot("terminal_delivery"),
			);
			let harness = Harness {
				federation: worker_runtime.clone(),
			};
			let receiver = receiver.clone();
			tasks.spawn_service(
				"terminal message delivery",
				runtime_task(
					|| async move { harness.deliver_terminal_messages_until(receiver).await },
				),
			);
		}
		if worker_count > 0 {
			let admission = &worker_runtime.store.step_admission;
			let effective = worker_count.min(admission.steps());
			let mem = admission.memory();
			let spool = admission.spool();
			tracing::info!(
				worker_count,
				effective,
				work_pool = worker_runtime.store.pool.usage().max,
				work_steps = admission.work_steps(),
				step_connections = admission.weight(),
				working_memory_ceiling_bytes = mem.ceiling_bytes(),
				step_memory_bytes = admission.step_memory_bytes(),
				spool_dir = ?spool.directory(),
				spool_limit_bytes = spool.ceiling_bytes(),
				"worker slots: {effective} steps run at once (Step Admission: {} Work connections at {} per step, {} working-memory bytes at {} per step, spool limit {} bytes)",
				worker_runtime.store.pool.usage().max,
				admission.weight(),
				mem.ceiling_bytes(),
				admission.step_memory_bytes(),
				spool.ceiling_bytes(),
			);
		}
		drain_slots.extend(spawn_activation_workers(
			&mut tasks,
			&worker_runtime,
			&activation,
			worker_count,
		));
		let sandbox = federation.sandbox.clone();
		let mut shutdown = coordinator.subscribe();
		let run_drains = worker_runtime.store.run_drains.clone();
		let upload_releases = worker_runtime.store.capabilities.upload_releases();
		let supervisor = tokio::spawn(async move {
			let outcome = tasks
				.run_with_shutdown(
					async move {
						// allow-same-task-mux: top-level runtime shutdown watch racing Coordinator shutdown and requested watch; no DB tx, provider, or Runner work
						tokio::select! {
							_ = shutdown.recv() => {},
							_ = requested.changed() => {},
						}
					},
					move || {
						sandbox.close();
						if let Some(service) = event_streams {
							service.shutdown();
						}
						coordinator.shutdown();
					},
				)
				.await
				.map_err(|error| Error::Unavailable(error.to_string()));
			await_runtime_drains(drain_slots, run_drains).await;
			// The work drained above releases the uploads it abandons.
			let _ = aidash_application::task_group::RunDrains::drain_and_advance(&upload_releases)
				.await;
			outcome
		});
		Ok(Self {
			stopping,
			supervisor: Some(supervisor),
		})
	}

	pub async fn shutdown(mut self) -> Result<()> {
		self.stopping.send_replace(true);
		self.supervisor
			.take()
			.expect("supervisor is owned")
			.await
			.map_err(|error| Error::Unavailable(format!("runtime supervisor failed: {error}")))?
	}
}

impl Drop for RuntimeTasks {
	fn drop(&mut self) {
		self.stopping.send_replace(true);
		if let Some(task) = &self.supervisor {
			task.abort();
		}
	}
}

type DrainSlot = Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>;

pub(crate) fn spawn_activation_service(
	tasks: &mut aidash_runtime::Supervisor,
	worker_runtime: &Federation,
	activation: &Arc<crate::activation::Runtime>,
) -> DrainSlot {
	let receiver = tasks.stop_receiver();
	let activation = activation.clone();
	let activation_drain = worker_runtime.store.run_drains.service_slot("activation");
	let slot = activation_drain.clone();
	tasks.spawn_service(
		"activation",
		runtime_task(|| async move {
			crate::database::run_owner(crate::database::run_root(async move |outside| {
				aidash_application::task_group::run_loop_under_drain_slot(
					outside,
					&activation_drain,
					move |child| Box::pin(activation.clone().run(child, receiver.clone())),
				)
				.await
				.unwrap_or(Ok(()))
			}))
			.await
		}),
	);
	slot
}

pub(crate) fn spawn_activation_workers(
	tasks: &mut aidash_runtime::Supervisor,
	worker_runtime: &Federation,
	activation: &Arc<crate::activation::Runtime>,
	worker_count: usize,
) -> Vec<DrainSlot> {
	let mut slots = Vec::with_capacity(worker_count);
	for slot_index in 0..worker_count {
		let harness = Harness {
			federation: worker_runtime.clone(),
		};
		let receiver = tasks.stop_receiver();
		let activation = activation.clone();
		let slot_drain = worker_runtime.store.run_drains.worker_slot_for(slot_index);
		slots.push(slot_drain.clone());
		tasks.spawn_worker(
			"activation worker",
			runtime_task(|| async move {
				crate::database::run_owner(crate::database::run_root(async move |outside| {
					aidash_application::task_group::run_loop_under_drain_slot(
						outside,
						&slot_drain,
						move |child| {
							Box::pin(activation.clone().worker(
								child,
								harness.clone(),
								receiver.clone(),
							))
						},
					)
					.await
					.unwrap_or(Ok(()))
				}))
				.await
			}),
		);
	}
	slots
}

pub(crate) async fn await_runtime_drains(
	drain_slots: Vec<DrainSlot>,
	run_drains: Arc<aidash_application::task_group::RunDrains>,
) {
	for slot in drain_slots {
		let _ = aidash_application::task_group::RunDrains::drain_and_advance(&slot).await;
	}
	run_drains.drain_all().await;
}

// A service that returns before shutdown stops the whole supervisor, so
// decide whether to register the sampler before spawning it.
fn spawn_metrics<F>(tasks: &mut aidash_runtime::Supervisor, work: impl FnOnce() -> F)
where
	F: std::future::Future<Output = Result<()>> + Send + 'static,
{
	if crate::telemetry::should_sample_metrics() {
		tasks.spawn_service("metrics", runtime_task(work));
	}
}

#[cfg(test)]
mod metrics_tests;

/// One background service. It takes the function that starts the work, not the
/// work itself: a debug build otherwise keeps every service's future, up to
/// megabytes each, in the stack frame of the function that starts them all.
fn runtime_task<F>(
	work: impl FnOnce() -> F,
) -> futures_util::future::BoxFuture<'static, aidash_application::Result<()>>
where
	F: std::future::Future<Output = Result<()>> + Send + 'static,
{
	let work: futures_util::future::BoxFuture<'static, Result<()>> = Box::pin(work());
	Box::pin(async move {
		work.await.map_err(|error| {
			if error.is_database() {
				error.into()
			} else {
				aidash_application::Error::Internal(error.to_string())
			}
		})
	})
}

#[cfg(test)]
mod app_api_address_tests {
	use super::app_api_address;

	#[test]
	fn unset_or_blank_turns_the_route_off() {
		assert!(app_api_address(None).unwrap().is_none());
		assert!(app_api_address(Some("  ".into())).unwrap().is_none());
	}

	#[test]
	fn a_valid_origin_is_kept() {
		let address = app_api_address(Some("http://aidash.internal:8080".into()))
			.unwrap()
			.unwrap();
		assert_eq!(address.base_url.as_str(), "http://aidash.internal:8080/");
	}

	#[test]
	fn an_invalid_value_stops_startup() {
		for raw in [
			"not a url",
			"ftp://aidash.internal",
			"http://user:secret@aidash.internal",
			"http://aidash.internal/?token=1",
			"http://aidash.internal/#part",
		] {
			assert!(app_api_address(Some(raw.into())).is_err(), "{raw}");
		}
	}
}
#[cfg(test)]
mod database_failure_tests {
	use super::*;

	#[tokio::test]
	async fn runtime_service_preserves_database_outages() {
		let result =
			runtime_task(|| async { Err(Error::Database(sqlx::Error::PoolTimedOut)) }).await;
		assert!(matches!(
			result,
			Err(aidash_application::Error::TemporaryDatabase(_))
		));
		let result = runtime_task(|| async { Err(Error::Invalid("bad input".into())) }).await;
		assert!(
			matches!(result, Err(aidash_application::Error::Internal(message)) if message == "bad input")
		);
	}
}

/// Bind the policy use case to the same PostgreSQL pool used by HTTP and workers.
pub fn authorization(
	pool: impl Into<crate::database::native::Pool>,
) -> aidash_application::authorization::Authorization {
	aidash_application::authorization::Authorization::new(Arc::new(
		crate::apps::identity::repositories::PolicyRepository { pool: pool.into() },
	))
}

/// External adapters are assembled at the process boundary.
pub fn model_catalog(client: reqwest::Client) -> Arc<dyn aidash_application::ports::ModelCatalog> {
	Arc::new(aidash_integrations::openrouter::OpenRouterCatalog::new(
		client,
	))
}

mod compatibility;
mod listener;
mod watched_loop;
pub use compatibility::{egress_gateway, migrate, preview_gateway, require_migrated, serve};

/// Legacy-only Keyless inference: no Cache Salt Keys, so any salted request is
/// rejected without being sent. Run inference uses `admitted_model_provider`,
/// which carries this node's keys.
pub fn model_provider(
	client: reqwest::Client,
	config: aidash_domain::model::ModelConfig,
	keyless: aidash_application::provider_access::KeylessAccess,
) -> Result<Arc<dyn aidash_application::ports::ModelProvider>> {
	aidash_integrations::inference::provider(
		aidash_integrations::keyless::Clients::new(
			client,
			Duration::from_secs(120),
			Duration::from_secs(10),
		)?,
		config,
		Arc::new(keyless),
		Default::default(),
	)
	.map_err(Into::into)
}

/// Keyless provider access limited to this Deployment's permitted private origins.
pub(crate) fn keyless_provider_access(
	store: &Store,
) -> Arc<dyn aidash_application::provider_access::ProviderAccess> {
	Arc::new(store.keyless.clone())
}

pub mod migrations;

/// Bind Kubernetes transport settings without exposing them to the use case.
pub fn deployment_observations(
	settings: &crate::apps::operations::serializers::settings::KubernetesSettings,
) -> aidash_application::deployment::DeploymentObservations {
	let observer = settings.enabled.then(|| {
		Arc::new(aidash_integrations::kubernetes::Kubernetes::new(
			aidash_integrations::kubernetes::Settings {
				endpoint: settings.endpoint.clone(),
				namespace: settings.namespace.clone(),
				release: settings.release.clone(),
				ca_file: settings.ca_file.clone(),
				token_file: settings.token_file.clone(),
			},
		)) as Arc<dyn aidash_application::ports::DeploymentObserver>
	});
	aidash_application::deployment::DeploymentObservations::new(
		settings.namespace.clone(),
		settings.release.clone(),
		observer,
	)
}

/// Semantic transports share rotating credentials with inference and Summary requests.
pub fn semantic_transport(
	store: &Store,
) -> crate::apps::knowledge::repositories::postgres_vector::Transport {
	crate::apps::knowledge::repositories::postgres_vector::Transport {
		pool: store.pool.clone(),
		embedding: aidash_integrations::semantic::SemanticClient {
			dispatch: None,
			clients: store.provider_clients.clone(),
			access: keyless_provider_access(store),
			context: Default::default(),
		},
	}
}

/// Recovery uses the same native repository and lease fence as runnable steps.
pub fn recovery_store(store: &Store) -> crate::apps::execution::repositories::RecoveryRepository {
	crate::apps::execution::repositories::RecoveryRepository {
		store: store.clone(),
	}
}

/// Compose one agent step with the same durable store and scoped worker authority.
pub(crate) fn execution_environment<'a>(
	federation: &'a crate::federation::Federation,
	guard: Option<&'a crate::authorization::execution::Guard>,
	run: &aidash_domain::Run,
) -> crate::apps::execution::repositories::agent::Environment<'a> {
	crate::apps::execution::repositories::agent::Environment::new(federation, guard, run)
}

pub(crate) async fn nats_transport(
	url: &str,
	node_id: &str,
) -> Result<aidash_integrations::nats::NatsBus> {
	aidash_integrations::nats::NatsBus::connect(url, node_id)
		.await
		.map_err(Into::into)
}
pub(crate) fn event_outbox(store: &Store) -> crate::apps::execution::repositories::events::Outbox {
	crate::apps::execution::repositories::events::Outbox {
		store: store.clone(),
	}
}
pub(crate) fn event_inbox(
	store: &Store,
) -> Result<crate::apps::execution::repositories::events::NativeInbox> {
	Ok(crate::apps::execution::repositories::events::NativeInbox {
		pool: store.pool.clone(),
	})
}

/// HTTP and MCP tools never carry a Deployment secret (#296). They connect
/// under the Keyless endpoint rule and its permitted origins (#376).
pub(crate) fn tool_transport(store: &Store) -> aidash_integrations::tools::HttpTools {
	aidash_integrations::tools::HttpTools::new(store.keyless.clone(), store.tool_clients.clone())
}

/// Discovery and worker retries share the native repository and the Deployment Key.
pub(crate) fn federation(
	f: &Federation,
	sender: &aidash_domain::federation::route::Sender,
) -> aidash_application::federation::Federation {
	aidash_application::federation::Federation::new(
		Arc::new(crate::apps::federation::remote::repositories::Repository {
			federation: f.clone(),
			sender: sender.clone(),
		}),
		Arc::new(peer_transport(f)),
	)
}

pub(crate) fn peer_transport(
	f: &Federation,
) -> crate::apps::federation::remote::services::wire::Wire {
	crate::apps::federation::remote::services::wire::Wire::of(f)
}

/// Assemble definition admission for both management and worker paths.
pub fn registry_validation() -> aidash_application::registry::DefinitionValidation {
	use crate::apps::identity::serializers::provider_credentials::StoreConfig;
	let settings = crate::config::settings::get_settings()
		.ok()
		.and_then(|s| s.resolve().ok())
		.map(|s| s.into_parts().0);
	aidash_application::registry::DefinitionValidation::new(Arc::new(NativeCoreToolCatalog))
	// Settings that fail to resolve leave no origins, so only public addresses pass.
	.with_keyless_origins(
		settings
			.as_ref()
			.and_then(|s| s.keyless_endpoints.origins().ok())
			.map(aidash_application::provider_access::KeylessAccess::permitting)
			.unwrap_or_default(),
	)
	.with_provider_credentials(
		settings
			.as_ref()
			.is_some_and(|s| s.provider_credentials.store.is_some()),
	)
	.with_plan_connections(settings.as_ref().is_some_and(|s| {
		s.deployment.offering == aidash_domain::offering::Offering::SelfHosted
			&& matches!(s.provider_credentials.store, Some(StoreConfig::Postgres { .. }))
	}))
	// A PostgreSQL Store reads Tenant Secrets locally; an Enterprise Store
	// needs its Tenant Secret broker (ADR 0051, ADR 0095).
	.with_tenant_secrets(
		settings
			.as_ref()
			.is_some_and(|s| s.provider_credentials.offers_tenant_secrets()),
	)
	.with_preview_available(settings.as_ref().is_some_and(|s| {
		let origin = s.dashboard.oidc.as_ref().map(|oidc| oidc.public_origin.as_str())
			.unwrap_or(&s.deployment.endpoint);
		s.preview.configured(origin).ok().flatten().is_some()
	}))
}
pub fn registry_validation_for(
	store: &Store,
) -> aidash_application::registry::DefinitionValidation {
	registry_validation()
		.with_keyless_origins(store.keyless.clone())
		.with_provider_credentials(store.provider_credentials.is_some())
		.with_plan_connections(store.plan_connections.is_some())
		.with_tenant_secrets(store.tenant_secrets.is_some())
		.with_preview_available(store.preview_domain.is_some())
		.with_egress_limits(
			store
				.capabilities
				.0
				.egress
				.as_ref()
				.map(|e| e.limits)
				.unwrap_or_default(),
		)
}
pub(crate) fn validate_disabled_preinstalled_tools(
	node: &str,
	mut ids: Vec<String>,
) -> Result<Vec<String>> {
	let entries =
		aidash_application::registry::system::pinned_declarations(&registry_validation(), node)?
			.filter(aidash_application::registry::system::is_preinstalled)
			.collect::<Vec<_>>();
	for id in &mut ids {
		if let Some(group) = aidash_domain::tool::preinstalled::MemoryGroup::switch(id) {
			*id = group.id().into();
		} else if !entries.iter().any(|entry| entry.id == *id) {
			return Err(Error::Invalid(format!("unknown Preinstalled tool {id}")));
		}
	}
	ids.sort();
	ids.dedup();
	Ok(ids)
}

pub(crate) fn preinstalled_tool_options(
	node: &str,
) -> Result<Vec<crate::apps::identity::serializers::execution_settings::PreinstalledTool>> {
	use crate::apps::identity::serializers::execution_settings::PreinstalledTool;
	let mut options = std::collections::BTreeMap::new();
	for entry in
		aidash_application::registry::system::pinned_declarations(&registry_validation(), node)?
			.filter(aidash_application::registry::system::is_preinstalled)
	{
		if let Some(group) = aidash_domain::tool::preinstalled::MemoryGroup::switch(&entry.id) {
			use aidash_domain::tool::preinstalled::MemoryGroup;
			let (name, description) = match group {
				MemoryGroup::Lookup => (
					"Memory Lookup",
					"List, search and read Memory documents. Also controls initial indexes and semantic search.",
				),
				MemoryGroup::Edit => (
					"Memory Edit",
					"Amend Memory documents. Dreaming is controlled separately.",
				),
			};
			options
				.entry(group.id().into())
				.or_insert_with(|| PreinstalledTool {
					id: group.id().into(),
					name: name.into(),
					description: description.into(),
				});
			continue;
		}
		if entry.id == "provider.openrouter.experimental__search_models" {
			continue;
		}
		options.insert(
			entry.id.clone(),
			PreinstalledTool {
				id: entry.id.clone(),
				name: entry
					.name
					.get("en")
					.cloned()
					.unwrap_or_else(|| entry.id.clone()),
				description: entry.description.get("en").cloned().unwrap_or_default(),
			},
		);
	}
	Ok(options.into_values().collect())
}

/// The build supplies the bytes for a registered system version (ADR 0202).
/// Callers still check row visibility and Catalog Approval.
pub(crate) fn system_declaration(
	node: &str,
	id: &str,
	version: &str,
) -> Result<Option<aidash_domain::registry::Entry>> {
	if !id.starts_with("aidash.")
		&& !id.starts_with("provider.openrouter.")
		&& !id.starts_with("core.")
	{
		return Ok(None);
	}
	let reference = aidash_domain::registry::EntityRef {
		id: id.into(),
		version: version.into(),
	};
	Ok(pinned_system_declarations(node, &reference)?
		.into_iter()
		.next())
}

/// The bundled Script tools of the built-in apps in this release (#1657 d30).
pub(crate) fn builtin_app_tools(node: &str) -> Result<Vec<aidash_domain::registry::Entry>> {
	use crate::apps::tenant_apps::builtins;
	builtins::bundled_tool_entries(builtins::shipped()?, node)
}

pub(crate) fn pinned_system_declarations(
	node: &str,
	reference: &aidash_domain::registry::EntityRef,
) -> Result<Vec<aidash_domain::registry::Entry>> {
	Ok(pinned_system_catalog(node)?
		.iter()
		.filter(|entry| entry.id == reference.id && entry.version == reference.version)
		.cloned()
		.collect())
}

/// Share immutable declarations across reads. Interleaved peer requests must
/// not rebuild the entire catalog for each dependency when Deployments alternate.
pub(crate) fn pinned_system_catalog(node: &str) -> Result<Arc<[aidash_domain::registry::Entry]>> {
	use std::collections::VecDeque;

	// Bound retained catalogs while accommodating two concurrent peer pairs.
	const MAX_DEPLOYMENTS: usize = 4;
	type Declarations = (String, Arc<[aidash_domain::registry::Entry]>);
	static DECLARATIONS: std::sync::Mutex<VecDeque<Declarations>> =
		std::sync::Mutex::new(VecDeque::new());

	let mut cache = DECLARATIONS.lock().expect("system declaration cache lock");
	if let Some((_, entries)) = cache.iter().find(|(deployment, _)| deployment == node) {
		return Ok(Arc::clone(entries));
	}

	let validation = registry_validation();
	let entries = aidash_application::registry::system::pinned_declarations(&validation, node)?
		.chain(builtin_app_tools(node)?)
		.collect::<Arc<[_]>>();
	if cache.len() == MAX_DEPLOYMENTS {
		cache.pop_front();
	}
	cache.push_back((node.to_owned(), Arc::clone(&entries)));
	Ok(entries)
}

struct NativeCoreToolCatalog;
impl aidash_application::ports::registry::CoreToolCatalog for NativeCoreToolCatalog {
	fn provider_available(
		&self,
		descriptor: &aidash_domain::tool::providers::ToolDescriptor,
	) -> aidash_application::Result<()> {
		use aidash_domain::tool::providers::{ToolTier, requires_runner};
		if descriptor.provider.starts_with("research.") {
			return crate::apps::execution::services::research::providers()
				.available(&descriptor.provider)
				.map_err(Into::into);
		}
		if matches!(
			descriptor.preinstalled(),
			Some(aidash_domain::tool::preinstalled::Preinstalled::Internal(_))
		) && !crate::tool::builtins().contains_key(&descriptor.operation)
		{
			return Err(aidash_application::Error::Invalid(format!(
				"PROVIDER_UNAVAILABLE: {}",
				descriptor.operation
			)));
		}
		if descriptor.tier != ToolTier::Sandboxed {
			return Ok(());
		}
		let runtime = crate::capabilities::Runtime::from_env()?;
		if descriptor.operation == aidash_domain::external_agent::TOOL
			&& !runtime
				.0
				.runner
				.as_ref()
				.is_some_and(|runner| runner.external_agent_jobs)
		{
			return Err(aidash_application::Error::Invalid(
				"PROVIDER_UNAVAILABLE: External Agent delegation requires a dedicated hosted job provider".into(),
			));
		}
		if !runtime.0.admission
			|| requires_runner(&descriptor.operation) && runtime.0.runner.is_none()
		{
			return Err(aidash_application::Error::Invalid(format!(
				"PROVIDER_UNAVAILABLE: {} requires an admitted capability deployment",
				descriptor.provider
			)));
		}
		Ok(())
	}
	fn legacy_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		crate::capabilities::tools::legacy_specifications()
	}
	fn pre_scratch_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		crate::capabilities::tools::pre_scratch_specifications()
	}

	fn specifications(
		&self,
		config: &aidash_domain::capabilities::CoreCapabilities,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		let mut tools = std::collections::BTreeMap::new();
		crate::capabilities::tools::add(&mut tools, config);
		tools
			.into_iter()
			.map(|(name, tool)| (name, tool.specification()))
			.collect()
	}
}

/// Skill transport is external; HTTP handlers depend only on the use case.
pub fn skill_import() -> aidash_application::registry::skill_import::SkillImport {
	aidash_application::registry::skill_import::SkillImport::new(Arc::new(
		aidash_integrations::skill_import::PublicSkillSource,
	))
}

/// Package registries are external; the registration use case only names the port.
pub(crate) fn script_packages() -> Arc<dyn aidash_application::ports::registry::ScriptPackages> {
	Arc::new(aidash_integrations::script_packages::PublicScriptPackages)
}

/// Agent Plugin transport is external; HTTP handlers depend only on the use case.
pub fn agent_plugin_import(
	config: &crate::config::Config,
	tenant: &str,
) -> Result<aidash_application::registry::agent_plugin_import::AgentPluginImport> {
	let marketplace = config
		.marketplace
		.connection(tenant)
		.map(|connection| config.marketplace.client_for(connection))
		.transpose()?;
	Ok(
		aidash_application::registry::agent_plugin_import::AgentPluginImport::new(Arc::new(
			aidash_integrations::marketplace::Sources { marketplace },
		)),
	)
}

/// Keep conversation authorization, writes, and delegation in one borrowed scope.
pub(crate) fn conversation_scope<'a>(
	federation: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::workspaces::repositories::conversations::NativeConversation<'a> {
	crate::apps::workspaces::repositories::conversations::NativeConversation::new(
		federation, access,
	)
}

/// Channel adapters retain the caller's admission locks and physical transaction.
pub(crate) fn channel_scope<'a, 'l>(
	store: &'a Store,
	lease: &'a mut crate::collaboration::access::Lease<'l>,
) -> crate::apps::workspaces::repositories::channels::NativeChannels<'a, 'l> {
	crate::apps::workspaces::repositories::channels::NativeChannels {
		store,
		lease,
		federation: None,
		run_id: None,
		remote_post: None,
		inserted: false,
		agent: None,
	}
}

/// Marketplace resolution borrows one current credential/policy/distribution lease.
pub(crate) fn marketplace_definitions_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::marketplace::repositories::definitions::NativeDefinitions<'_> {
	crate::apps::marketplace::repositories::definitions::NativeDefinitions { access, events: () }
}

/// Read/distribution and definition ports borrow the same Access transaction.
pub(crate) fn marketplace_distribution_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::marketplace::repositories::definitions::NativeDefinitions<'_> {
	marketplace_definitions_scope(access)
}

/// Publication writes and outbox events borrow the same credential/policy transaction.
pub(crate) fn marketplace_publication_scope<'a>(
	store: &'a Store,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::marketplace::repositories::definitions::NativeDefinitions<'a, &'a Store> {
	crate::apps::marketplace::repositories::definitions::NativeDefinitions {
		access,
		events: store,
	}
}

/// Deployment Administrator adoption and subject installation use the same staging implementation.
pub(crate) fn marketplace_staging_scope<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	actor: &'a str,
) -> crate::apps::marketplace::repositories::installations::NativeStaging<'a> {
	crate::apps::marketplace::repositories::installations::NativeStaging { store, tx, actor }
}

/// Trusted transport authority and the original transaction are shared with maintenance use cases.
pub(crate) fn marketplace_deployment_administrator_scope<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	principal: aidash_domain::identity::Principal,
) -> crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator<'a> {
	crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator {
		staging: marketplace_staging_scope(store, tx, "deployment-administrator-adoption"),
		principal,
		approving: None,
		node: None,
	}
}

/// A Tenant subject's Marketplace activation, after its `catalog.approve`
/// decisions on the same transaction.
pub(crate) fn marketplace_tenant_activation_scope<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	principal: aidash_domain::identity::Principal,
	tenant: String,
) -> crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator<'a> {
	crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator {
		staging: marketplace_staging_scope(store, tx, "tenant-activation"),
		principal,
		approving: Some(tenant),
		node: None,
	}
}

/// The same with the Node whose Catalog Approvals and activation the caller
/// already selected.
pub(crate) fn marketplace_tenant_activation_scope_at<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	principal: aidash_domain::identity::Principal,
	tenant: String,
	node: aidash_domain::nodes::NodeName,
) -> crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator<'a> {
	crate::apps::marketplace::repositories::operations::NativeDeploymentAdministrator {
		staging: marketplace_staging_scope(store, tx, "tenant-activation"),
		principal,
		approving: Some(tenant),
		node: Some(node),
	}
}

pub(crate) fn marketplace_provenance_scope<'a>(
	tx: &'a mut crate::database::native::Transaction,
) -> crate::apps::marketplace::repositories::installations::NativeProvenance<'a> {
	crate::apps::marketplace::repositories::installations::NativeProvenance { tx }
}

/// Discovery, exact reads and worker admission share the current Access transaction.
pub(crate) fn catalog_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::catalog::NativeCatalog<'_> {
	crate::apps::identity::repositories::catalog::NativeCatalog::new(access)
}

pub(crate) fn catalog_mutation_scope<'a>(
	tx: &'a mut crate::database::native::Transaction,
) -> crate::apps::identity::repositories::catalog_mutation::NativeMutation<'a> {
	crate::apps::identity::repositories::catalog_mutation::NativeMutation(tx)
}
/// Transport and trusted maintenance callers supply authority, never a request-body actor label.
pub(crate) fn catalog_administrator_scope<'a>(
	tx: &'a mut crate::database::native::Transaction,
	principal: aidash_domain::identity::Principal,
) -> crate::apps::identity::repositories::catalog_mutation::NativeAdministrator<'a> {
	crate::apps::identity::repositories::catalog_mutation::NativeAdministrator {
		mutation: catalog_mutation_scope(tx),
		principal,
	}
}

/// Compose graph verification around the initiating reader's live authority lease.
pub(crate) fn dependency_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::dependencies::NativeDependencies<'_> {
	crate::apps::identity::repositories::dependencies::NativeDependencies(access)
}

pub(crate) fn dependency_transport(
	access: &crate::authorization::access::Access,
) -> crate::apps::federation::remote::services::wire::Reach {
	access.reach()
}

pub(crate) fn foreign_run_read_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::foreign_reads::NativeForeignReads<'_> {
	crate::apps::identity::repositories::foreign_reads::NativeForeignReads(access)
}

pub(crate) fn generation_policy_repository(
	store: &Store,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::execution::generation::repositories::policy::NativePolicies {
	use crate::authorization::identity::Actor;
	let principal = match &actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	};
	crate::apps::execution::generation::repositories::policy::NativePolicies {
		store: store.clone(),
		actor,
		principal,
	}
}

pub(crate) fn generation_visibility_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::execution::generation::repositories::contracts::NativeVisibility<'_> {
	crate::apps::execution::generation::repositories::contracts::NativeVisibility { access }
}

pub(crate) fn generation_read_repository(
	store: &Store,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::execution::generation::repositories::reads::NativeReads {
	use crate::authorization::identity::Actor;
	let principal = match &actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	};
	crate::apps::execution::generation::repositories::reads::NativeReads {
		store: store.clone(),
		actor,
		principal,
	}
}

pub(crate) fn generation_lifecycle_scope<'a>(
	runtime: &'a crate::federation::Federation,
	transaction: &'a mut crate::database::native::Transaction,
) -> crate::apps::execution::generation::repositories::lifecycle::NativeLifecycle<'a> {
	crate::apps::execution::generation::repositories::lifecycle::NativeLifecycle {
		runtime,
		transaction,
	}
}
pub(crate) fn generation_control_repository(
	runtime: &crate::federation::Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::execution::generation::repositories::controls::NativeControls {
	use crate::authorization::identity::Actor;
	let principal = match &actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	};
	crate::apps::execution::generation::repositories::controls::NativeControls {
		runtime: runtime.clone(),
		actor,
		principal,
	}
}

/// Use the same authority scope for HTTP admission and worker-origin delegation.
pub(crate) fn generation_assignment_scope<'a>(
	runtime: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::generation::repositories::assignment::NativeAssignment<'a> {
	crate::apps::execution::generation::repositories::assignment::NativeAssignment {
		reserved_id: None,
		runtime,
		access,
	}
}
pub(crate) fn generation_assignment_repository(
	runtime: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
) -> crate::apps::execution::generation::repositories::assignment::NativeAssignments {
	crate::apps::execution::generation::repositories::assignment::NativeAssignments {
		runtime: runtime.clone(),
		identity: identity.clone(),
	}
}

pub(crate) fn generation_publication_scope<'a>(
	runtime: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::generation::repositories::publication::NativePublication<'a> {
	crate::apps::execution::generation::repositories::publication::NativePublication {
		runtime,
		access,
	}
}
pub(crate) fn generation_live_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::execution::generation::repositories::publication::NativeLive<'_> {
	crate::apps::execution::generation::repositories::publication::NativeLive { access }
}

/// HTTP and background recovery share the same PostgreSQL authority adapters.
pub(crate) fn generation_provisioning_repository(
	runtime: &Federation,
) -> crate::apps::execution::generation::repositories::provisioning::NativeProvisioning {
	crate::apps::execution::generation::repositories::provisioning::NativeProvisioning {
		runtime: runtime.clone(),
	}
}

pub(crate) fn generation_dispatch_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> impl aidash_application::ports::generation::dispatch::GenerationDispatchRepository {
	crate::apps::execution::generation::repositories::dispatch::NativeDispatch {
		store: store.clone(),
		scope,
	}
}
pub(crate) fn generation_dispatch_settlement(
	runtime: &Federation,
) -> impl aidash_application::ports::generation::dispatch::GenerationDispatchSettlement {
	crate::apps::execution::generation::repositories::dispatch::NativeSettlement {
		runtime: runtime.clone(),
	}
}

pub(crate) fn generation_settlement_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> impl aidash_application::ports::generation::settlement::GenerationSettlementRepository {
	crate::apps::execution::generation::repositories::settlement::NativeSettlementRepository {
		store: store.clone(),
		scope,
	}
}
pub(crate) fn generation_usage_authority_scope(
	access: &mut crate::authorization::access::Access,
) -> impl aidash_application::ports::generation::reservation::GenerationUsageAuthority + '_ {
	crate::apps::execution::generation::repositories::reservation::NativeUsageAuthority {
		catalog: catalog_scope(access),
	}
}
pub(crate) fn generation_reservation_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> impl aidash_application::ports::generation::reservation::GenerationReservationRepository {
	crate::apps::execution::generation::repositories::reservation::NativeReservation {
		store: store.clone(),
		scope,
	}
}

pub(crate) fn generation_inference_authority_scope(
	access: &mut crate::authorization::access::Access,
) -> impl aidash_application::ports::generation::inference::GenerationInferenceAuthority + '_ {
	crate::apps::execution::generation::repositories::inference::NativeInferenceAuthority { access }
}
pub(crate) fn generation_inference_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> crate::apps::execution::generation::repositories::inference::NativeInferenceRepository {
	crate::apps::execution::generation::repositories::inference::NativeInferenceRepository {
		pool: store.pool.clone(),
		scope,
		node_id: store.deployment.to_string(),
	}
}

pub(crate) fn generation_embedding_authority_scope(
	access: &mut crate::authorization::access::Access,
) -> impl aidash_application::ports::generation::embedding::GenerationEmbeddingAuthority + '_ {
	crate::apps::execution::generation::repositories::embedding::NativeEmbeddingAuthority {
		catalog: catalog_scope(access),
	}
}

pub(crate) fn generation_embedding_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
	approval: crate::apps::execution::generation::repositories::embedding::Approval,
) -> crate::apps::execution::generation::repositories::embedding::NativeEmbeddingRepository {
	crate::apps::execution::generation::repositories::embedding::NativeEmbeddingRepository {
		approval,
		pool: store.pool.clone(),
		scope,
		node_id: store.deployment.to_string(),
	}
}

pub(crate) fn generation_protocol_authority(
	federation: &crate::federation::Federation,
) -> crate::apps::execution::generation::repositories::protocol::NativeProtocolAuthority {
	crate::apps::execution::generation::repositories::protocol::NativeProtocolAuthority {
		federation: federation.clone(),
		receiver: None,
	}
}
/// The authority of an inbound request that arrived at the Node `receiver`.
pub(crate) fn generation_protocol_receiver(
	federation: &crate::federation::Federation,
	receiver: aidash_domain::nodes::NodeName,
) -> crate::apps::execution::generation::repositories::protocol::NativeProtocolAuthority {
	crate::apps::execution::generation::repositories::protocol::NativeProtocolAuthority {
		federation: federation.clone(),
		receiver: Some(receiver),
	}
}
pub(crate) fn generation_protocol_repository(
	store: &Store,
) -> crate::apps::execution::generation::repositories::protocol::NativeProtocolRepository {
	crate::apps::execution::generation::repositories::protocol::NativeProtocolRepository {
		store: store.clone(),
	}
}

pub(crate) fn generation_foreign_guard(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::execution::generation::repositories::foreign::NativeForeignGuard<'_> {
	crate::apps::execution::generation::repositories::foreign::NativeForeignGuard { access }
}
pub(crate) fn generation_foreign_binding<'a>(
	access: &'a mut crate::authorization::access::Access,
	federation: &crate::federation::Federation,
) -> crate::apps::execution::generation::repositories::foreign::NativeForeignBinding<'a> {
	crate::apps::execution::generation::repositories::foreign::NativeForeignBinding {
		access,
		federation: federation.clone(),
	}
}

pub(crate) fn generation_home_repository(
	f: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::execution::generation::repositories::foreign::home::NativeHome {
	use crate::authorization::identity::Actor;
	let principal = match &actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	};
	crate::apps::execution::generation::repositories::foreign::home::NativeHome {
		federation: f.clone(),
		actor: Some(actor),
		principal: Some(principal),
		receiver: None,
	}
}
/// A peer-authenticated request has no local actor; its authority is the intent it names.
pub(crate) fn peer_generation_home_repository(
	f: &Federation,
	receiver: &aidash_domain::nodes::NodeAddress,
) -> crate::apps::execution::generation::repositories::foreign::home::NativeHome {
	crate::apps::execution::generation::repositories::foreign::home::NativeHome {
		federation: f.clone(),
		actor: None,
		principal: None,
		receiver: Some(receiver.to_string()),
	}
}

pub(crate) fn generation_receiver_repository(
	f: &Federation,
	receiver: aidash_domain::nodes::NodeName,
) -> crate::apps::execution::generation::repositories::foreign::receiver::NativeReceiver {
	crate::apps::execution::generation::repositories::foreign::receiver::NativeReceiver {
		address: f.config.deployment.node(receiver.clone()).to_string(),
		federation: f.clone(),
		receiver,
	}
}

pub(crate) fn generation_foreign_maintenance(
	f: &Federation,
) -> crate::apps::execution::generation::repositories::foreign::maintenance::NativeMaintenance {
	crate::apps::execution::generation::repositories::foreign::maintenance::NativeMaintenance {
		federation: f.clone(),
		provisioning: generation_provisioning_repository(f),
	}
}

/// Indexing and cleanup share the worker's existing database pool and transaction gate.
pub(crate) fn semantic_indexing_repository(
	store: &Store,
) -> crate::apps::knowledge::repositories::indexing::NativeIndexing {
	crate::apps::knowledge::repositories::indexing::NativeIndexing {
		store: store.clone(),
	}
}

/// Both public and inherited worker entry writes retain their existing authority scope.
pub(crate) fn semantic_entries_scope<'a, 'scope>(
	lease: &'a mut crate::semantic::service::Lease<'scope>,
) -> crate::apps::knowledge::repositories::mutations::Entries<'a, 'scope> {
	crate::apps::knowledge::repositories::mutations::Entries { lease }
}

pub(crate) fn semantic_configuration_repository(
	store: &Store,
	actor: &crate::authorization::identity::Actor,
	thread: uuid::Uuid,
) -> crate::apps::knowledge::repositories::mutations::NativeConfiguration {
	crate::apps::knowledge::repositories::mutations::NativeConfiguration {
		store: store.clone(),
		actor: actor.clone(),
		thread,
	}
}

/// Retrieval retains the same native scope and pool for queries and embedding allowance.
pub(crate) fn semantic_retrieval_scope<'a, 'scope>(
	store: &Store,
	lease: &'a mut crate::semantic::service::Lease<'scope>,
) -> crate::apps::knowledge::repositories::retrieval::Retrieval<'a, 'scope> {
	crate::apps::knowledge::repositories::retrieval::Retrieval {
		entries: crate::apps::knowledge::repositories::mutations::Entries { lease },
		store: store.clone(),
	}
}

/// Memory and dependency checks borrow the exact same transaction and authority.
pub(crate) fn semantic_memory_scope<'a, 'scope>(
	lease: &'a mut crate::semantic::service::Lease<'scope>,
) -> crate::apps::knowledge::repositories::memory::Memory<'a, 'scope> {
	crate::apps::knowledge::repositories::memory::Memory {
		entries: crate::apps::knowledge::repositories::mutations::Entries { lease },
	}
}

pub(crate) fn execution_grants(
	store: &Store,
) -> crate::apps::identity::repositories::execution::Grants<'_> {
	crate::apps::identity::repositories::execution::Grants { store }
}
pub(crate) fn execution_grant_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::execution::GrantScope<'_> {
	crate::apps::identity::repositories::execution::GrantScope { access }
}

pub(crate) fn execution_admission_scope<'a>(
	f: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::admission::Admission<'a> {
	crate::apps::identity::repositories::admission::Admission {
		f,
		access,
		pending_claim: None,
	}
}

/// Disclosure adapters borrow the caller's transaction; no second policy lease is opened.
pub(crate) fn run_visibility_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::visibility::Reads<'_> {
	crate::apps::identity::repositories::visibility::Reads {
		access,
		pins: Default::default(),
		tool_thread: None,
	}
}
pub(crate) fn native_run_visibility_scope(
	access: &mut crate::authorization::access::NativeAccess,
) -> crate::apps::identity::repositories::visibility::NativeReads<'_> {
	crate::apps::identity::repositories::visibility::NativeReads {
		access,
		pins: Default::default(),
	}
}

pub(crate) fn native_generation_visibility_scope(
	access: &mut crate::authorization::access::NativeAccess,
) -> crate::apps::identity::repositories::visibility::generation::NativeGeneration<'_> {
	crate::apps::identity::repositories::visibility::generation::NativeGeneration { access }
}

pub(crate) fn semantic_disclosure_scope<'a, 'scope>(
	lease: &'a mut crate::apps::knowledge::repositories::access::Lease<'scope>,
) -> crate::apps::knowledge::repositories::disclosure::Disclosure<'a, 'scope> {
	crate::apps::knowledge::repositories::disclosure::Disclosure { lease }
}

pub(crate) fn native_registry_transport(
	access: &crate::authorization::access::NativeAccess,
) -> crate::apps::federation::remote::services::wire::Reach {
	access.reach()
}
pub(crate) fn registry_verification_scope<'a>(
	access: &'a mut crate::authorization::access::Access,
	node: &'a aidash_domain::nodes::NodeName,
) -> crate::apps::identity::repositories::visibility::registry_reads::VerificationScope<'a> {
	crate::apps::identity::repositories::visibility::registry_reads::VerificationScope {
		access,
		node,
	}
}

pub(crate) fn stream_authority_store(
	threads: &crate::apps::identity::services::thread::Threads,
	check: crate::apps::identity::services::thread::StreamCheck,
) -> crate::apps::identity::repositories::visibility::stream::Authority<'_> {
	crate::apps::identity::repositories::visibility::stream::Authority { threads, check }
}

/// Thread policies and atomic writes share the caller's existing authority transaction.
pub(crate) fn thread_mutations<'a>(
	access: &'a mut crate::authorization::access::Access,
	store: &'a Store,
) -> crate::apps::workspaces::repositories::mutations::NativeMutations<'a> {
	crate::apps::workspaces::repositories::mutations::NativeMutations {
		access,
		store,
		scratch_policy: None,
		requested_scratch: None,
		requested_completion_review: None,
	}
}

/// Worker task effects use the caller's inherited authority transaction.
pub(crate) fn worker_task_scope<'a>(
	federation: &'a crate::federation::Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::worker_tasks::WorkerTasks<'a> {
	crate::apps::identity::repositories::worker_tasks::WorkerTasks { federation, access }
}

/// Ordered attachment bytes and current subject disclosure borrow the same Access lease.
pub(crate) fn scoped_media<'a>(
	access: &'a mut crate::authorization::access::Access,
	store: &'a Store,
	render: &'a mut Option<crate::apps::workspaces::repositories::media::stored::Render>,
) -> crate::apps::workspaces::repositories::media::ScopedMedia<'a> {
	crate::apps::workspaces::repositories::media::ScopedMedia {
		access,
		store,
		pending: None,
		render,
	}
}

/// File selections resolve under one owned current-run authority guard and immutable snapshot.
pub(crate) fn selected_media<'a>(
	store: &'a Store,
	run: &'a aidash_domain::Run,
	authority: crate::apps::identity::services::execution::WorkerAuthority,
	home: Option<crate::federation::Home>,
) -> crate::apps::workspaces::repositories::media::SelectedMedia<'a> {
	crate::apps::workspaces::repositories::media::SelectedMedia::new(store, run, authority, home)
}

/// Current builtin and plugin authority is a phase of the worker's own authority.
pub(crate) fn agent_tool_repository<'a>(
	authority: &'a crate::apps::identity::services::execution::WorkerAuthority,
	run: &'a crate::domain::Run,
) -> crate::apps::identity::repositories::tools::AgentTools<'a> {
	crate::apps::identity::repositories::tools::AgentTools { authority, run }
}

/// Revalidate current execution and catalog approval on the worker's retained transaction.
pub(crate) fn run_guard_scope<'a>(
	federation: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::execution::guard::RunGuard<'a> {
	crate::apps::identity::repositories::execution::guard::RunGuard { federation, access }
}

/// Subject Run controls share the original grant and state transaction.
pub(crate) fn run_control_repository<'a>(
	federation: &'a Federation,
	identity: &'a crate::authorization::identity::SubjectIdentity,
) -> crate::apps::identity::repositories::execution::control::Controls<'a> {
	crate::apps::identity::repositories::execution::control::Controls {
		federation,
		identity,
	}
}

/// One current disclosure transaction owns the native Run inspection projection.
pub(crate) fn run_details_repository<'a>(
	federation: &'a Federation,
	identity: &'a crate::authorization::identity::SubjectIdentity,
) -> crate::apps::identity::repositories::execution::details::Details<'a> {
	crate::apps::identity::repositories::execution::details::Details {
		federation,
		identity,
	}
}

/// Semantic worker context retains current local source authority or refreshes remote admission.
pub(crate) fn run_semantic_repository<'a>(
	store: &'a Store,
	authority: &'a crate::apps::identity::services::execution::WorkerAuthority,
	run: &'a crate::domain::Run,
	agent: &'a crate::registry::AgentConfig,
) -> crate::apps::identity::repositories::execution::semantic::ContextRepository<'a> {
	crate::apps::identity::repositories::execution::semantic::ContextRepository {
		store,
		authority,
		run,
		agent,
	}
}

/// Scoped cancellation keeps the existing native worker-token and revision fences.
pub(crate) fn scoped_cancellation(
	store: &Store,
) -> crate::apps::identity::repositories::execution::boundaries::Cancellation<'_> {
	crate::apps::identity::repositories::execution::boundaries::Cancellation { store }
}
/// Inference approvals retain the current caller-owned Access transaction.
pub(crate) fn inference_approval_scope<'a>(
	access: &'a mut crate::authorization::access::Access,
	run: &'a crate::domain::Run,
	remote: bool,
) -> crate::apps::identity::repositories::execution::boundaries::InferenceApproval<'a> {
	crate::apps::identity::repositories::execution::boundaries::InferenceApproval {
		access,
		run,
		remote,
	}
}

/// Worker resume borrows the same authority and technical database retry classification.
pub(crate) fn worker_resume_repository<'a>(
	federation: &'a Federation,
	authority: &'a crate::apps::identity::services::execution::WorkerAuthority,
	run: &'a crate::domain::Run,
	target: &'a aidash_application::authorization::execution::guard::AuthorizedRunTarget,
	scratch_space_id: uuid::Uuid,
) -> crate::apps::identity::repositories::execution::resume::Resume<'a> {
	crate::apps::identity::repositories::execution::resume::Resume {
		scratch_space_id,
		federation,
		authority,
		run,
		target,
	}
}

/// Inference admission assembles the existing local quota and Home protocol adapters.
pub(crate) fn inference_admission_repository<'a>(
	store: &'a Store,
	authority: &'a crate::apps::identity::services::execution::WorkerAuthority,
	run: &'a crate::domain::Run,
) -> crate::apps::identity::repositories::execution::admission::Admissions<'a> {
	crate::apps::identity::repositories::execution::admission::Admissions {
		store,
		authority,
		run,
		purpose: crate::generation::remote::Purpose::Inference,
	}
}

/// Worker and delivery entry share the same native authority implementation.
pub(crate) fn worker_entry_repository(
	federation: &Federation,
) -> crate::apps::identity::repositories::execution::entry::Entries<'_> {
	crate::apps::identity::repositories::execution::entry::Entries { federation }
}

/// Capability admission borrows the existing current Run, Area and authority transaction.
pub(crate) fn operation_admission_scope<'a>(
	store: &'a Store,
	access: &'a mut crate::authorization::access::Access,
	run: &'a crate::domain::Run,
	area: &'a mut crate::capabilities::contracts::Area,
	outside: Option<crate::apps::execution::repositories::operations::pods::OutsideDone>,
) -> crate::apps::execution::repositories::capabilities::Admission<'a> {
	crate::apps::execution::repositories::capabilities::Admission {
		store,
		access,
		run,
		area,
		external_scratch: Default::default(),
		outside,
	}
}

/// Operation controls retain the locked native row and current worker authority.
pub(crate) fn operation_control_scope<'a>(
	store: &'a Store,
	access: &'a mut crate::authorization::access::Access,
	run: &'a crate::domain::Run,
	area: &'a crate::capabilities::contracts::Area,
) -> crate::apps::execution::repositories::capabilities::Control<'a> {
	crate::apps::execution::repositories::capabilities::Control::new(store, access, run, area)
}

pub(crate) fn transaction_authority_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::federation::transactions::repositories::authority::Scope<
	&mut crate::authorization::access::Access,
> {
	crate::apps::federation::transactions::repositories::authority::Scope { access }
}

/// HTTP, peer and recovery callers share the same native authority implementation.
pub(crate) fn transaction_authority_repository(
	runtime: &Federation,
) -> crate::apps::federation::transactions::repositories::authority::control::Repository {
	crate::apps::federation::transactions::repositories::authority::control::Repository {
		runtime: runtime.clone(),
		admitted: None,
		receiver: None,
	}
}

/// The participant's side of a request an inbound Node made.
pub(crate) fn transaction_authority_repository_as(
	runtime: &Federation,
	admitted: &aidash_application::federation::inbound::Admitted,
) -> crate::apps::federation::transactions::repositories::authority::control::Repository {
	crate::apps::federation::transactions::repositories::authority::control::Repository {
		runtime: runtime.clone(),
		admitted: Some(admitted.clone()),
		receiver: Some(admitted.receiver.to_string()),
	}
}

pub(crate) fn transaction_admission_repository(
	runtime: &Federation,
) -> crate::apps::federation::transactions::repositories::admission::Repository {
	crate::apps::federation::transactions::repositories::admission::Repository {
		runtime: runtime.clone(),
	}
}

/// Borrow the caller's physical transaction without reacquiring authority locks.
pub(crate) fn transaction_admission_scope<'a>(
	runtime: &'a Federation,
	tx: &'a mut dyn reinhardt::db::backends::TransactionExecutor,
) -> crate::apps::federation::transactions::repositories::admission::Scope<'a> {
	crate::apps::federation::transactions::repositories::admission::Scope { runtime, tx }
}

/// CLI, HTTP and recovery share the same storage, authority and participant adapters.
pub(crate) fn transaction_coordinator(
	runtime: &Federation,
) -> aidash_application::transactions::coordination::Coordinator {
	use crate::apps::federation::transactions::repositories::coordination::{
		Repository, Transport,
	};
	aidash_application::transactions::coordination::Coordinator::new(
		Arc::new(Repository {
			runtime: runtime.clone(),
		}),
		Arc::new(Transport {
			runtime: runtime.clone(),
		}),
	)
}

/// Management adapters share the existing authority, coordinator and control pools.
pub(crate) fn transaction_management_repository(
	runtime: &Federation,
) -> crate::apps::federation::transactions::repositories::management::Repository {
	crate::apps::federation::transactions::repositories::management::Repository {
		runtime: runtime.clone(),
	}
}

/// Mutation ports borrow the same serializable transaction and visibility gate.
pub(crate) fn transaction_mutation_scope<'a>(
	tx: &'a mut dyn reinhardt::db::backends::TransactionExecutor,
	node: &str,
) -> crate::apps::federation::transactions::repositories::mutation::Scope<'a> {
	crate::apps::federation::transactions::repositories::mutation::Scope(
		tx,
		Vec::new(),
		node.to_owned(),
	)
}

pub(crate) fn transaction_participant(
	runtime: &Federation,
) -> aidash_application::transactions::participation::Participant {
	aidash_application::transactions::participation::Participant::new(
		Arc::new(
			crate::apps::federation::transactions::repositories::participation::Repository {
				runtime: runtime.clone(),
				admitted: None,
				receiver: None,
			},
		),
		transaction_coordinator(runtime),
	)
}

/// The participant's side of a request an inbound Node made.
pub(crate) fn transaction_participant_as(
	runtime: &Federation,
	admitted: &aidash_application::federation::inbound::Admitted,
) -> aidash_application::transactions::participation::Participant {
	aidash_application::transactions::participation::Participant::new(
		Arc::new(
			crate::apps::federation::transactions::repositories::participation::Repository {
				runtime: runtime.clone(),
				admitted: Some(admitted.clone()),
				receiver: Some(admitted.receiver.to_string()),
			},
		),
		transaction_coordinator(runtime),
	)
}

/// Unreachable aborted history cannot consume active recovery's connection capacity.
pub(crate) async fn transaction_recovery_coordinators(
	runtime: &Federation,
) -> Result<(
	aidash_application::transactions::coordination::Coordinator,
	aidash_application::transactions::coordination::Coordinator,
)> {
	let aborted = runtime.for_recovery().await?;
	Ok((
		transaction_coordinator(runtime),
		transaction_coordinator(&aborted),
	))
}

pub(crate) fn operation_withdrawal_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> crate::apps::execution::repositories::withdrawal::Repository<'_> {
	crate::apps::execution::repositories::withdrawal::Repository { store, scope }
}

pub(crate) fn remote_command_scope<'a>(
	runtime: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_commands::Scope<'a> {
	crate::apps::identity::repositories::remote_commands::Scope::new(runtime, access)
}

pub(crate) fn operation_runner(store: &Store) -> Result<aidash_integrations::runner::RunnerHttp> {
	// ADR 0219: the server never calls the runner while a transaction is open.
	crate::database::held::check_released("runner_call");
	let runner = store.capabilities.0.runner.as_ref().ok_or_else(|| {
		crate::Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into())
	})?;
	Ok(aidash_integrations::runner::RunnerHttp {
		directory: Some(Arc::new(store.clone())),
		placement: None,
		endpoint: runner.endpoint.clone(),
		tls: store.capabilities.runner_tls(),
	})
}

pub(crate) struct StoreRunner<'a> {
	store: &'a Store,
}

#[async_trait::async_trait]
impl aidash_application::ports::capabilities::runner::RunnerTransport for StoreRunner<'_> {
	async fn request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&serde_json::Value>,
	) -> aidash_application::Result<serde_json::Value> {
		operation_runner(self.store)?
			.request(outside, method, path, body)
			.await
	}
}

pub(crate) fn runner_transport(store: &Store) -> StoreRunner<'_> {
	StoreRunner { store }
}
pub(crate) fn runner_health_profile(
	store: &Store,
) -> Result<aidash_domain::capabilities::operations::runner::HealthProfile> {
	let profile = &store.capabilities.0;
	let runner = profile.runner.as_ref().ok_or_else(|| {
		crate::Error::Conflict("RUNTIME_UNAVAILABLE: configure the isolated runner profile".into())
	})?;
	Ok(
		aidash_domain::capabilities::operations::runner::HealthProfile {
			image: runner.image.clone(),
			runtime_class: runner.runtime_class.clone(),
			cpu: profile.cpu,
			memory_bytes: profile.memory_bytes,
			processes: profile.processes,
			working_bytes: profile.working_bytes,
			temporary_bytes: profile.temporary_bytes,
		},
	)
}

pub(crate) fn operation_reconciliation_repository(
	store: &Store,
) -> crate::apps::execution::repositories::operations::reconciliation::Repository<'_> {
	crate::apps::execution::repositories::operations::reconciliation::Repository { store }
}

pub(crate) fn operation_processing_repository(
	store: &Store,
) -> crate::apps::execution::repositories::operations::reconciliation::Repository<'_> {
	operation_reconciliation_repository(store)
}
pub(crate) struct CapabilityJobs<'a> {
	store: &'a Store,
}
pub(crate) fn capability_background_jobs(store: &Store) -> CapabilityJobs<'_> {
	CapabilityJobs { store }
}
#[async_trait::async_trait]
impl aidash_application::ports::capabilities::processing::CapabilityBackgroundJobs
	for CapabilityJobs<'_>
{
	async fn network(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> aidash_application::Result<()> {
		crate::apps::execution::capabilities::services::network::run(self.store.clone(), stopping)
			.await
			.map_err(Into::into)
	}
	async fn references(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> aidash_application::Result<()> {
		crate::apps::execution::capabilities::services::references::run(
			self.store.clone(),
			stopping,
		)
		.await
		.map_err(Into::into)
	}
	async fn reclamation(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> aidash_application::Result<()> {
		crate::apps::execution::capabilities::services::reclamation::run(
			self.store.clone(),
			stopping,
		)
		.await
		.map_err(Into::into)
	}
}

pub(crate) fn outbound_repository(
	store: &Store,
) -> crate::apps::execution::repositories::outbound::Repository {
	crate::apps::execution::repositories::outbound::Repository {
		store: store.clone(),
	}
}
pub(crate) fn outbound_transport() -> aidash_integrations::outbound::OutboundHttp {
	aidash_integrations::outbound::OutboundHttp
}

pub(crate) fn reference_repository(
	store: &Store,
) -> crate::apps::execution::repositories::references::Repository<'_> {
	crate::apps::execution::repositories::references::Repository { store }
}
pub(crate) fn reference_scope<'a>(
	store: Option<&'a Store>,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::repositories::references::Scope<'a> {
	crate::apps::execution::repositories::references::Scope { store, access }
}

pub(crate) fn approval_scope<'a>(
	store: Option<&'a Store>,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::repositories::approvals::Scope<'a> {
	crate::apps::execution::repositories::approvals::Scope {
		store,
		access,
		run: None,
		external_agent_approval: false,
		external_agent_wait: None,
	}
}

pub(crate) fn reclamation_repository(
	store: &Store,
) -> crate::apps::execution::repositories::reclamation::Repository<'_> {
	crate::apps::execution::repositories::reclamation::Repository::new(store)
}

pub(crate) fn session_scope<'a>(
	store: Option<&'a Store>,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::repositories::sessions::Scope<'a> {
	crate::apps::execution::repositories::sessions::Scope { store, access }
}

pub(crate) fn file_scope<'a>(
	store: Option<&'a Store>,
	access: &'a mut crate::authorization::access::Access,
	run: Option<&'a crate::domain::Run>,
) -> crate::apps::execution::repositories::files::Scope<'a> {
	crate::apps::execution::repositories::files::Scope {
		store,
		access,
		run,
		draw: None,
		drawn: None,
		outside: None,
		stored: None,
	}
}

pub(crate) fn capability_configuration_scope<'a>(
	store: &'a Store,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::execution::repositories::configuration::Scope<'a> {
	crate::apps::execution::repositories::configuration::Scope { store, access }
}

pub(crate) fn semantic_journal_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> crate::apps::knowledge::repositories::remote_journal::Repository<'_> {
	crate::apps::knowledge::repositories::remote_journal::Repository {
		store: std::borrow::Cow::Borrowed(store),
		scope,
		deadline: None,
	}
}
pub(crate) fn semantic_journal_scope<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
) -> crate::apps::knowledge::repositories::remote_journal::Scope<'a> {
	crate::apps::knowledge::repositories::remote_journal::Scope {
		store,
		transaction: tx,
		deadline: None,
	}
}

/// Receiver HTTP, Home callbacks and worker refresh share current authority and persistence.
pub(crate) fn peer_admission_repository(
	f: &crate::federation::Federation,
) -> crate::apps::identity::repositories::peer_admission::Repository<'_> {
	crate::apps::identity::repositories::peer_admission::Repository { runtime: f }
}
pub(crate) fn peer_admission_records(
	store: &crate::store::Store,
) -> crate::apps::identity::repositories::peer_admission::Records<'_> {
	crate::apps::identity::repositories::peer_admission::Records { store }
}
pub(crate) fn peer_inspection_scope<'a>(
	f: &'a crate::federation::Federation,
	access: &'a mut crate::authorization::access::Access,
	receiver: aidash_domain::nodes::NodeName,
) -> crate::apps::identity::repositories::peer_admission::Borrowed<'a> {
	crate::apps::identity::repositories::peer_admission::Scope {
		runtime: f,
		access,
		receiver,
	}
}

pub(crate) fn semantic_status_scope<'a>(
	store: Option<&'a Store>,
	access: &'a mut crate::authorization::access::Access,
	node_id: &'a str,
) -> crate::apps::knowledge::repositories::remote_status::Scope<'a> {
	crate::apps::knowledge::repositories::remote_status::Scope {
		store,
		access,
		node_id,
	}
}
pub(crate) fn semantic_status_repository(
	store: &Store,
	scope: aidash_application::tenancy::TenancyScope,
) -> crate::apps::knowledge::repositories::remote_status::Repository<'_> {
	crate::apps::knowledge::repositories::remote_status::Repository { store, scope }
}

pub(crate) fn peer_mapping_repository(
	runtime: &crate::federation::Federation,
) -> crate::apps::identity::repositories::peer_mappings::Repository<'_> {
	crate::apps::identity::repositories::peer_mappings::Repository {
		runtime,
		administrator: None,
	}
}

/// Borrow the current draft authority transaction for HTTP and contained workers.
pub(crate) fn draft_authority_scope<'a>(
	tx: &'a mut crate::database::native::Transaction,
	actor: &'a crate::authorization::identity::Actor,
	policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
) -> crate::apps::registry::workbench::repositories::authority::Scope<'a> {
	crate::apps::registry::workbench::repositories::authority::Scope { tx, actor, policy }
}
/// HTTP edits assemble the same repository used by application draft workflows.
pub(crate) fn draft_repository(
	runtime: &crate::federation::Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::drafts::Repository {
	crate::apps::registry::workbench::repositories::drafts::Repository {
		runtime: runtime.clone(),
		actor,
	}
}

/// Source and receiver authority RPCs share fresh peer trust and bounded integration transport.
pub(crate) fn authority_peer_client(
	runtime: &crate::federation::Federation,
	sender: &aidash_domain::federation::route::Sender,
) -> aidash_application::federation::authority::Client {
	aidash_application::federation::authority::Client::new(
		Arc::new(crate::apps::federation::remote::repositories::Repository {
			federation: runtime.clone(),
			sender: sender.clone(),
		}),
		Arc::new(peer_transport(runtime)),
	)
}

/// Home commands and native worker delegation share current source authority and persistence.
pub(crate) fn home_execution_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::identity::repositories::home_execution::Repository {
	crate::apps::identity::repositories::home_execution::Repository {
		runtime: runtime.clone(),
		actor: Some(actor),
		worker: None,
		chain: None,
	}
}
/// A peer-authenticated request has no local actor; its authority is the grant it names.
pub(crate) fn peer_home_execution_repository(
	runtime: &Federation,
) -> crate::apps::identity::repositories::home_execution::Repository {
	crate::apps::identity::repositories::home_execution::Repository {
		runtime: runtime.clone(),
		actor: None,
		worker: None,
		chain: None,
	}
}

/// Borrow source policy and credential locks across the shared application checks.
pub(crate) fn source_authority_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_grants::authority::Scope<'_> {
	crate::apps::identity::repositories::remote_grants::authority::Scope { access }
}

/// Required Home disclosure shares the grant's current policy, credential and index lease.
pub(crate) fn source_semantic_binding_scope<'a>(
	runtime: &'a Federation,
	access: &'a mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_grants::semantic::Scope<'a> {
	crate::apps::identity::repositories::remote_grants::semantic::Scope { runtime, access }
}

/// Current source readers retain their native transaction and own temporary dependency collections.
pub(crate) fn source_read_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_grants::reads::Scope<'_> {
	crate::apps::identity::repositories::remote_grants::reads::Scope {
		access,
		owned_frontier: false,
	}
}

/// Verify disclosed sources within the caller's current native authority transaction.
pub(crate) fn source_semantic_provenance_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_grants::provenance::Scope<'_> {
	crate::apps::identity::repositories::remote_grants::provenance::Scope { access }
}

/// Home semantic disclosure shares the production journal, dispatch, settlement and provider ports.
pub(crate) fn source_semantic_search_repository(
	runtime: &Federation,
	home: &aidash_domain::nodes::NodeAddress,
	scope: aidash_application::tenancy::TenancyScope,
) -> crate::apps::identity::repositories::remote_grants::search::Repository {
	crate::apps::identity::repositories::remote_grants::search::Repository {
		runtime: runtime.clone(),
		home: home.to_string(),
		journal: crate::apps::knowledge::repositories::remote_journal::Repository {
			store: std::borrow::Cow::Owned(runtime.store.clone()),
			scope: scope.clone(),
			deadline: None,
		},
		dispatch: crate::apps::execution::generation::repositories::dispatch::NativeDispatch {
			store: runtime.store.clone(),
			scope,
		},
		settlement: crate::apps::execution::generation::repositories::dispatch::NativeSettlement {
			runtime: runtime.clone(),
		},
		transport: semantic_transport(&runtime.store),
	}
}

/// Source snapshots and HTTP adapters retain one current grant, snapshot and audit transaction.
pub(crate) fn source_snapshot_scope(
	access: &mut crate::authorization::access::Access,
) -> crate::apps::identity::repositories::remote_grants::snapshot::Scope<'_> {
	crate::apps::identity::repositories::remote_grants::snapshot::Scope { access }
}

/// Workbench factual history shares current draft authority and native ORM transactions.
pub(crate) fn workbench_audit_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::audit::Repository<'_> {
	crate::apps::registry::workbench::repositories::audit::Repository { runtime, actor }
}

/// Component permission context shares native effective definitions and current policy locks.
pub(crate) fn workbench_permission_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::permissions::Repository<'_> {
	crate::apps::registry::workbench::repositories::permissions::Repository { runtime, actor }
}

/// Inspection reuses the native audit lease across all contained usage and evidence reads.
pub(crate) fn workbench_inspection_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::inspection::Repository<'_> {
	crate::apps::registry::workbench::repositories::inspection::Repository { runtime, actor }
}

/// Incident commands share native identity and record locks with atomic history.
pub(crate) fn workbench_incident_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::incidents::Repository<'_> {
	crate::apps::registry::workbench::repositories::incidents::Repository { runtime, actor }
}
/// Retention reuses the native locked batch and commits copied payload disposal atomically.
pub(crate) fn workbench_incident_retention_repository(
	pool: &crate::database::native::Pool,
) -> crate::apps::registry::workbench::repositories::incidents::RetentionRepository<'_> {
	crate::apps::registry::workbench::repositories::incidents::RetentionRepository { pool }
}

/// Report sources share the independent native inspection, permission and incident adapters.
pub(crate) fn workbench_report_sources(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::report::Sources<'_> {
	crate::apps::registry::workbench::repositories::report::Sources { runtime, actor }
}

/// Profile workflows use the existing draft and profile transaction boundaries.
pub(crate) fn workbench_profile_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::profile::Repository<'_> {
	crate::apps::registry::workbench::repositories::profile::Repository { runtime, actor }
}
/// Test endpoints reach the Deployment's permitted private origins only.
pub(crate) fn workbench_profile_configuration(
	runtime: &Federation,
) -> crate::apps::registry::workbench::repositories::profile::Configuration {
	crate::apps::registry::workbench::repositories::profile::Configuration {
		keyless: runtime.store.keyless.clone(),
	}
}

/// Sandbox HTTP and background callers share the native persistence and current actor.
pub(crate) fn workbench_sandbox_repository(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> crate::apps::registry::workbench::repositories::sandbox::Repository {
	crate::apps::registry::workbench::repositories::sandbox::Repository {
		store: runtime.store.clone(),
		node_id: runtime.config.deployment.to_string(),
		tenant_actions:
			crate::apps::registry::workbench::repositories::authority::TenantActions::new(
				actor.clone(),
				runtime.config.deployment.to_string(),
			),
		actor,
	}
}

/// Isolated test HTTP requests retain their original timeout, redirect and
/// response limits, and reach public addresses unless the origin is permitted.
pub(crate) fn workbench_sandbox_real_tools(
	runtime: &Federation,
) -> Result<aidash_integrations::sandbox::RealTools> {
	Ok(aidash_integrations::sandbox::RealTools::new(
		runtime.store.keyless.clone(),
	)?)
}

/// Assemble owned adapters for a background sandbox session with the admitted actor's identity.
pub(crate) fn workbench_sandbox_execution(
	runtime: &Federation,
	actor: crate::authorization::identity::Actor,
) -> Result<aidash_application::registry::workbench::sandbox::execution::Execution> {
	Ok(
		aidash_application::registry::workbench::sandbox::execution::Execution {
			repository: Arc::new(workbench_sandbox_repository(runtime, actor)),
			configuration: Arc::new(workbench_profile_configuration(runtime)),
			transport: Arc::new(workbench_sandbox_real_tools(runtime)?),
		},
	)
}

/// Sandbox models retain Keyless access until they have Tenant admission authority.
pub(crate) struct WorkbenchSandboxModels {
	store: Store,
	clients: aidash_integrations::keyless::Clients,
	keyless: Arc<dyn aidash_application::provider_access::ProviderAccess>,
}
impl aidash_application::ports::registry::workbench::sandbox::admission::SandboxModels
	for WorkbenchSandboxModels
{
	fn provider(
		&self,
		tenant: &str,
		reference: &aidash_domain::registry::EntityRef,
		model: aidash_domain::model::ModelConfig,
	) -> aidash_application::Result<Arc<dyn aidash_application::ports::ModelProvider>> {
		if model.provider_credential.is_some() {
			return Err(aidash_application::Error::Invalid(
				"Workbench tests do not support Tenant Provider Credentials".into(),
			));
		}
		// Unsalted Workbench requests retain their original wire format.
		// Supply keys for a private diagnostic MAC on the executing Node.
		let provider = aidash_integrations::inference::salted_provider(
			self.clients.clone(),
			model.clone(),
			self.keyless.clone(),
			aidash_application::provider_access::Context {
				tenant: tenant.to_owned(),
				..Default::default()
			},
			self.store.cache_salt.clone(),
		)?;
		Ok(Arc::new(
			crate::apps::execution::repositories::model_calls::WorkbenchProvider {
				store: self.store.clone(),
				tenant: tenant.to_owned(),
				model: reference.clone(),
				config: model,
				provider,
			},
		))
	}
}
pub(crate) fn workbench_sandbox_models(runtime: &Federation) -> WorkbenchSandboxModels {
	WorkbenchSandboxModels {
		store: runtime.store.clone(),
		clients: aidash_integrations::keyless::Clients {
			direct: runtime.client.clone(),
			permitted: runtime.store.provider_clients.permitted.clone(),
			public: runtime.store.provider_clients.public.clone(),
		},
		keyless: Arc::new(
			crate::apps::identity::repositories::provider_credentials::AdmittedAccess {
				store: runtime.store.clone(),
			},
		),
	}
}

/// Notification and database recovery borrow the caller's same native transaction.
pub(crate) fn activation_scheduling_scope(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	holds_recoveries: bool,
) -> crate::apps::execution::activation::repositories::scheduling::Scope<
	&mut dyn reinhardt::db::backends::TransactionExecutor,
> {
	crate::apps::execution::activation::repositories::scheduling::Scope {
		tx,
		capabilities: aidash_domain::run_state::PersistedCapability::supported(),
		holds_recoveries,
		candidate_savepoint: false,
	}
}

pub(crate) fn activation_repository(
	harness: Harness,
) -> crate::apps::execution::activation::repositories::Repository {
	crate::apps::execution::activation::repositories::Repository { harness }
}

pub(crate) fn activation_broker_configuration(
	settings: &crate::activation::Settings,
) -> aidash_integrations::activation::Configuration {
	aidash_integrations::activation::Configuration {
		namespace: settings.namespace.clone(),
		bootstrap: settings.bootstrap,
		replicas: settings.replicas,
	}
}

/// Server and listener-free worker modes use identical persistence and transport ports.
pub(crate) fn activation_driver(
	mut federation: Federation,
	settings: crate::activation::Settings,
	worker: bool,
) -> Arc<aidash_harness::activation::Runtime> {
	if let Ok(url) = std::env::var("AIDASH_ACTIVATION_NATS_URL") {
		federation.config.nats_url = url;
	}
	let connector = aidash_integrations::activation::Connector::new(
		federation.config.nats_url.clone(),
		federation.config.deployment.to_string(),
		activation_broker_configuration(&settings),
		worker,
	);
	aidash_harness::activation::Runtime::new(
		Arc::new(activation_repository(Harness { federation })),
		Arc::new(connector),
		aidash_harness::activation::Settings {
			recovery: settings.recovery,
			fallback: settings.fallback,
			status: settings.status,
			test_pause_file: settings.test_pause_file,
			test_after_ack_pause_file: settings.test_after_ack_pause_file,
			test_fixed_recovery: settings.test_fixed_recovery,
		},
		worker,
	)
}

/// Native worker ports share the same store as HTTP without starting a listener.
pub(crate) fn worker_leases(store: &Store) -> crate::apps::execution::repositories::worker::Leases {
	crate::apps::execution::repositories::worker::Leases {
		store: store.clone(),
	}
}

pub(crate) fn terminal_repository(
	federation: &Federation,
) -> crate::apps::execution::repositories::worker::Terminal {
	crate::apps::execution::repositories::worker::Terminal {
		federation: federation.clone(),
	}
}

pub(crate) fn worker_step(
	federation: &Federation,
	run: aidash_domain::Run,
	visibility: crate::database::visibility::VisibilityEpoch,
) -> Box<dyn aidash_application::ports::execution::worker::WorkerStep> {
	Box::new(crate::apps::execution::repositories::worker::Step {
		guard: None,
		run,
		federation: federation.clone(),
		recovery: recovery_store(&federation.store),
		_active: crate::http::ActiveExecution::begin(),
		visibility,
		tenant: None,
		offloaded: Vec::new(),
		receipt_due: false,
	})
}

pub(crate) fn run_message_scope<'a>(
	federation: &'a Federation,
	run: &aidash_domain::RunMetadata,
) -> crate::apps::federation::remote::repositories::run_messages::Messages<'a> {
	crate::apps::federation::remote::repositories::run_messages::Messages {
		federation,
		node: format!("{}/{}", federation.config.deployment, run.node),
		run: run.clone(),
		execution: None,
	}
}

pub(crate) fn execution_message_scope<'a>(
	federation: &'a Federation,
	run: &'a aidash_domain::Run,
) -> crate::apps::federation::remote::repositories::run_messages::Messages<'a> {
	let mut scope = run_message_scope(federation, &run.metadata());
	scope.execution = Some(run);
	scope
}

pub(crate) fn execution_headroom<'a>(
	federation: &'a Federation,
	outside: &'a mut aidash_application::OutsideTx,
) -> crate::apps::federation::remote::repositories::headroom::Context<'a> {
	crate::apps::federation::remote::repositories::headroom::Context::new(federation, outside)
}

pub(crate) fn oidc_settings(
	config: &crate::config::OidcConfig,
) -> aidash_integrations::oidc::Settings {
	aidash_integrations::oidc::Settings {
		issuer: config.issuer.clone(),
		client_id: config.client_id.clone(),
		client_secret: config.client_secret.clone(),
	}
}

pub(crate) fn dashboard_authority(
	federation: &Federation,
) -> aidash_application::authorization::dashboard::DashboardAuthority {
	dashboard_authority_as(federation, None)
}

/// A restore by `origin` checks its grant in the transaction that restores.
pub(crate) fn dashboard_authority_as(
	federation: &Federation,
	origin: Option<crate::apps::identity::oidc::BrowserOrigin>,
) -> aidash_application::authorization::dashboard::DashboardAuthority {
	aidash_application::authorization::dashboard::DashboardAuthority {
		accounts: Arc::new(crate::apps::identity::repositories::dashboard::Repository(
			federation.clone(),
			origin,
		)),
		status: federation
			.config
			.sign_in
			.as_ref()
			.map(|sign_in| sign_in.status()),
	}
}

pub(crate) fn dashboard_logout(
	federation: &Federation,
) -> crate::apps::identity::repositories::dashboard::Logout<'_> {
	crate::apps::identity::repositories::dashboard::Logout(federation)
}

pub(crate) fn dashboard_login(
	pool: crate::database::native::Pool,
	node: &str,
	policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
) -> crate::apps::identity::repositories::dashboard::Login {
	crate::apps::identity::repositories::dashboard::Login(pool, node.into(), policy)
}

/// Assemble the desktop broker's native persistence behind its application port.
pub(crate) fn desktop_protocol(
	runtime: &Federation,
) -> impl aidash_application::ports::authorization::desktop::DesktopProtocol {
	crate::apps::identity::repositories::desktop::Repository(runtime.clone())
}

/// Construct scheduled sender keys after a database pool exists. The configured
/// source bootstraps an empty schedule; stored sources remain authoritative.
pub async fn configure_deployment_keys(
	settings: Option<&crate::apps::operations::serializers::deployment::DeploymentKeySettings>,
	base_dir: &std::path::Path,
	deployment: aidash_domain::nodes::DeploymentId,
	pool: crate::database::native::Pool,
) -> Result<Option<Arc<aidash_application::federation::key::ScheduledDeploymentKeys>>> {
	use crate::apps::operations::serializers::deployment::DeploymentKeySource as Configured;
	use aidash_application::federation::key::{
		DeploymentKeySource, DeploymentKeyStore, ScheduledDeploymentKeys,
	};
	let Some(settings) = settings else {
		return Ok(None);
	};
	let configured = settings.source().map_err(Error::Invalid)?;
	let store = Arc::new(
		crate::apps::federation::peer::repositories::deployment_keys::PostgresDeploymentKeys {
			pool,
			deployment: deployment.clone(),
		},
	);
	// Existing schedules are retained and only replaced by CAS. Their validated
	// references are authoritative, so restarting must not resolve a removed
	// initial file. The initial slot is used only while no schedule exists.
	let source = match store.load().await? {
		Some(state) => state.predecessor_source,
		None => match configured {
			Configured::File(file) => {
				DeploymentKeySource::File(std::fs::canonicalize(base_dir.join(file))?)
			}
			Configured::Kms(version) => DeploymentKeySource::Kms(version.to_owned()),
		},
	};
	source.validate()?;
	Ok(Some(Arc::new(ScheduledDeploymentKeys::new(
		deployment,
		source,
		store,
		Arc::new(crate::apps::federation::peer::services::key_sources::Sources::default()),
	))))
}

/// The Deployment Key `[deployment.key]` names, or none when it is omitted. A
/// file is read here, and a Cloud KMS key version is read through the build's
/// extension, which only the Enterprise build implements. The error names the
/// reason and never the key.
pub async fn configure_deployment_key(
	settings: Option<&crate::apps::operations::serializers::deployment::DeploymentKeySettings>,
	base_dir: &std::path::Path,
) -> Result<Option<Arc<dyn aidash_application::federation::key::DeploymentKey>>> {
	use crate::apps::operations::serializers::deployment::DeploymentKeySource;
	let Some(settings) = settings else {
		return Ok(None);
	};
	let key: Arc<dyn aidash_application::federation::key::DeploymentKey> =
		match settings.source().map_err(Error::Invalid)? {
			DeploymentKeySource::File(file) => Arc::new(
				aidash_integrations::federation::key::FileDeploymentKey::load(
					&base_dir.join(file),
				)?,
			),
			DeploymentKeySource::Kms(kms) => build::current().extension.deployment_key(kms).await?,
		};
	tracing::info!(key_id = %key.key_id(), "Deployment Key available");
	Ok(Some(key))
}

/// Load privately supplied keys only at shared server/worker bootstrap.
pub async fn configure_provider_credentials(
	outside: &mut aidash_application::OutsideTx,
	store: &mut Store,
	settings: &crate::apps::identity::serializers::provider_credentials::Settings,
) -> Result<()> {
	use crate::apps::identity::serializers::provider_credentials::StoreConfig;
	use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
	settings
		.validate(&Profile::parse("local"))
		.map_err(|e| Error::Invalid(e.to_string()))?;
	let Some(config) = &settings.store else {
		return Ok(());
	};
	let fingerprint_key = settings.load_fingerprint_key().await?;
	type WriteStore = Arc<dyn aidash_application::provider_credentials::Store>;
	type Reader = Arc<dyn aidash_application::provider_access::KeyMaterialReader>;
	let (adapter, reader): (WriteStore, Option<Reader>) = match config {
		StoreConfig::Enterprise(fields) => {
			let provided = build::current()
				.extension
				.provider_credential_store(fields, settings.broker.as_ref())?;
			store.capability_issuer = provided.issuer;
			let adapter = crate::apps::identity::repositories::retired_secrets::RetiringStore::new(
				store.control_pool.clone(),
				provided.store,
			);
			(Arc::new(adapter), None)
		}
		StoreConfig::Postgres { .. } => {
			let (current, retired) = config.load_postgres_keys().await?;
			let adapter = Arc::new(
				crate::apps::identity::repositories::secret_store::PostgresStore::new(
					outside,
					store.control_pool.clone(),
					current,
					retired,
				)
				.await?,
			);
			store.duty_webhook_secrets = Some(adapter.clone());
			(adapter.clone(), Some(adapter as Reader))
		}
	};
	let client = aidash_integrations::semantic::client()?;
	store.provider_credentials = Some(Arc::new(
		aidash_application::provider_credentials::Service {
			repository: Arc::new(
				crate::apps::identity::repositories::provider_credentials::NativeRepository {
					pool: store.control_pool.clone(),
					node: store.deployment.to_string(),
				},
			),
			store: adapter,
			validator: Arc::new(
				aidash_integrations::provider_credentials::OpenRouterKeyValidator {
					client: client.clone(),
				},
			),
			exchange: Arc::new(
				aidash_integrations::provider_authorization::OpenRouterAuthorization::new(client),
			),
			fingerprint_key,
			max_per_tenant: settings.max_per_tenant,
			// A Self-hosted host already reads the Secret Store (ADR 0008), so
			// a key a person pastes trusts nothing new (#877).
			supplied_keys: build::offering() == aidash_domain::offering::Offering::SelfHosted,
		},
	));
	store.provider_key_material_reader = reader;
	Ok(())
}

/// Install the Self-hosted service wherever PostgreSQL can hold Plan Tokens.
pub fn configure_plan_connections(
	store: &mut Store,
	credentials: &crate::apps::identity::serializers::provider_credentials::Settings,
) -> Result<()> {
	use crate::apps::identity::serializers::provider_credentials::StoreConfig;
	let postgres = matches!(credentials.store, Some(StoreConfig::Postgres { .. }));
	if build::offering() != aidash_domain::offering::Offering::SelfHosted {
		return Ok(());
	}
	let (Some(credentials), Some(reader), true) = (
		store.provider_credentials.as_ref(),
		store.provider_key_material_reader.clone(),
		postgres,
	) else {
		return Ok(());
	};
	store.plan_connections = Some(Arc::new(aidash_application::plan_connections::Service {
		repository: Arc::new(
			crate::apps::identity::repositories::plan_connections::NativeRepository {
				pool: store.control_pool.clone(),
				node: store.deployment.to_string(),
			},
		),
		store: credentials.store.clone(),
		reader,
		authorization: Arc::new(aidash_integrations::chatgpt::ChatgptAuthorization::new(
			aidash_integrations::semantic::client()?,
		)),
	}));
	Ok(())
}

/// The most Tenant Secrets one Tenant may hold.
const TENANT_SECRETS_PER_TENANT: usize = 64;

/// Tenant Secrets exist wherever the Store holds their values: a self-hosted
/// PostgreSQL Store reads them locally, and a Secret Manager Store (Cloud,
/// Dedicated) routes calls through its Tenant Secret broker. Without the
/// broker, a Secret Manager Store keeps them unavailable (#310).
pub fn configure_tenant_secrets(
	store: &mut Store,
	settings: &crate::apps::identity::serializers::provider_credentials::Settings,
	role: ProcessRole,
) -> Result<()> {
	use crate::apps::identity::serializers::provider_credentials::StoreConfig;
	let Some(credentials) = store.provider_credentials.as_ref() else {
		return Ok(());
	};
	let (reader, calls) = match &settings.store {
		Some(StoreConfig::Postgres { .. }) => {
			let Some(reader) = store.provider_key_material_reader.clone() else {
				return Ok(());
			};
			(Some(reader), None)
		}
		Some(StoreConfig::Enterprise(fields)) => {
			if !settings.offers_tenant_secrets() {
				return Ok(());
			}
			let Some(calls) = build::current().extension.tenant_secret_calls(
				settings.broker.as_ref(),
				settings.tenant_secret_broker.as_ref(),
				role == ProcessRole::Worker,
			)?
			else {
				return Ok(());
			};
			if role != ProcessRole::Worker {
				let pool = store.control_pool.clone();
				store.managed_webhook_secrets = build::current()
					.extension
					.managed_webhook_secrets(fields, settings.tenant_secret_broker.as_ref())?
					.map(|secrets| {
						Arc::new(
							crate::apps::identity::repositories::retired_secrets::RetiringWebhookSecrets::new(
								pool, secrets,
							),
						) as Arc<dyn aidash_application::duties::ManagedWebhookSecrets>
					});
			}
			(None, Some(calls))
		}
		None => return Ok(()),
	};
	let adapter = credentials.store.clone();
	let key = credentials.fingerprint_key.clone();
	install_tenant_secrets(store, adapter, reader, calls, Some(key));
	Ok(())
}

fn install_tenant_secrets(
	store: &mut Store,
	adapter: Arc<dyn aidash_application::provider_credentials::Store>,
	reader: Option<Arc<dyn aidash_application::provider_access::KeyMaterialReader>>,
	calls: Option<Arc<dyn aidash_application::tenant_secrets::SecretCalls>>,
	fingerprint_key: Option<secrecy::SecretString>,
) {
	store.tenant_secrets = Some(Arc::new(aidash_application::tenant_secrets::Service {
		repository: Arc::new(
			crate::apps::identity::repositories::tenant_secrets::NativeRepository {
				pool: store.control_pool.clone(),
			},
		),
		store: adapter,
		reader,
		calls,
		fingerprint_key,
		max_per_tenant: TENANT_SECRETS_PER_TENANT,
	}));
}

/// Worker inference is bound to local admission evidence, never a mutable binding.
/// It carries this node's Cache Salt Keys; only requests with a Cache Scope
/// (Native Runs) use them.
pub(crate) fn admitted_model_provider(
	store: &Store,
	config: aidash_domain::model::ModelConfig,
	run: Option<uuid::Uuid>,
	tenant: String,
	maintenance: Option<aidash_application::provider_access::MaintenancePurpose>,
) -> Result<Arc<dyn aidash_application::ports::ModelProvider>> {
	admitted_model_provider_with_media(store, config, run, tenant, maintenance, None)
}

pub(crate) fn admitted_model_provider_with_media(
	store: &Store,
	config: aidash_domain::model::ModelConfig,
	run: Option<uuid::Uuid>,
	tenant: String,
	maintenance: Option<aidash_application::provider_access::MaintenancePurpose>,
	media_opener: Option<Arc<dyn aidash_application::ports::execution::media::MediaOpener>>,
) -> Result<Arc<dyn aidash_application::ports::ModelProvider>> {
	aidash_integrations::inference::salted_provider_with_media(
		store.provider_clients.clone(),
		config,
		Arc::new(
			crate::apps::identity::repositories::provider_credentials::AdmittedAccess {
				store: store.clone(),
			},
		),
		aidash_application::provider_access::Context {
			data_protection: Default::default(),
			asked_by: None,
			tenant,
			run,
			maintenance,
			observation: None,
			provider_credential_id: None,
			inference: None,
		},
		store.cache_salt.clone(),
		media_opener,
	)
	.map_err(Into::into)
}
pub(crate) fn admitted_semantic_transport(
	store: &Store,
	run: Option<uuid::Uuid>,
	tenant: String,
	maintenance: Option<aidash_application::provider_access::MaintenancePurpose>,
) -> crate::apps::knowledge::repositories::postgres_vector::Transport {
	let mut transport = semantic_transport(store);
	transport.embedding.access = Arc::new(
		crate::apps::identity::repositories::provider_credentials::AdmittedAccess {
			store: store.clone(),
		},
	);
	transport.embedding.context = aidash_application::provider_access::Context {
		data_protection: Default::default(),
		asked_by: None,
		tenant,
		run,
		maintenance,
		observation: None,
		provider_credential_id: None,
		inference: None,
	};
	transport
}

/// Installs Saved Site Sign-ins (ADR 0164) wherever a Secret Store exists. The
/// server reads a storage state itself, so only a Store with a local reader (a
/// PostgreSQL Store) loads and saves; on Cloud, whose Secret Manager adapter
/// is write-only, the service lists and deletes metadata but holds no value.
pub fn configure_site_signins(store: &mut Store) {
	let Some(credentials) = store.provider_credentials.as_ref() else {
		return;
	};
	store.site_signins = Some(Arc::new(aidash_application::site_signins::Service {
		repository: Arc::new(
			crate::apps::identity::repositories::site_signins::NativeRepository {
				pool: store.control_pool.clone(),
			},
		),
		store: credentials.store.clone(),
		reader: store.provider_key_material_reader.clone(),
	}));
}

/// Installs per-person Connections with a local reader on self-hosted or the
/// existing Tenant Secret broker on Cloud and Dedicated.
pub fn configure_oauth_connections(
	store: &mut Store,
	adapter: Option<(
		Arc<dyn aidash_application::ports::oauth::OAuthDiscovery>,
		Arc<dyn aidash_application::ports::oauth::OAuthTokens>,
	)>,
	settings: &crate::apps::identity::serializers::provider_credentials::Settings,
	role: ProcessRole,
) -> Result<()> {
	let (Some((discovery, tokens)), Some(credentials)) =
		(adapter, store.provider_credentials.as_ref())
	else {
		return Ok(());
	};
	let reader = store.provider_key_material_reader.clone();
	let calls = build::current().extension.connection_calls(
		settings.broker.as_ref(),
		settings.tenant_secret_broker.as_ref(),
		role == ProcessRole::Worker,
	)?;
	if reader.is_none() && calls.is_none() {
		return Ok(());
	}

	let adapter = credentials.store.clone();
	install_oauth_connections(store, adapter, reader, calls, discovery, tokens);
	Ok(())
}

fn install_oauth_connections(
	store: &mut Store,
	adapter: Arc<dyn aidash_application::provider_credentials::Store>,
	reader: Option<Arc<dyn aidash_application::provider_access::KeyMaterialReader>>,
	calls: Option<Arc<dyn aidash_application::connection_calls::ConnectionCalls>>,
	discovery: Arc<dyn aidash_application::ports::oauth::OAuthDiscovery>,
	tokens: Arc<dyn aidash_application::ports::oauth::OAuthTokens>,
) {
	store.oauth_connections = Some(Arc::new(aidash_application::oauth_connections::Service {
		repository: Arc::new(
			crate::apps::identity::repositories::oauth_connections::NativeRepository {
				pool: store.control_pool.clone(),
				execution: store.pool.clone(),
			},
		),
		store: adapter,
		reader,
		calls,
		discovery,
		tokens,
		policy: Arc::new(
			crate::apps::identity::repositories::connection_policy::NativeConnectionPolicy {
				pool: store.control_pool.clone(),
			},
		),
	}));
}
