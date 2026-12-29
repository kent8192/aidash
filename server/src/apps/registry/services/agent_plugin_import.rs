//! Importing an Agent Plugin: fetch it, keep the Tenant's copy and return the reference
//! an Agent definition records (ADR 0072).
use crate::{
	Error, Result,
	apps::registry::{
		repositories::agent_plugins,
		serializers::agent_plugin_import::{
			AgentPluginImportResult, AttachListing, ImportedAgentPlugin, PluginImportRequest,
			PluginToolsRequest,
		},
	},
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	ports::accounts::Authority,
	registry::agent_plugin_import::{AgentPluginImport, PluginImport},
};
use aidash_domain::agent_plugin::{AgentPluginRef, LoadedPlugin, PluginFile};

/// Needs `registry.create` on an Agent, because a copy only serves Agent definitions. The
/// check comes before any network access, and the copy is stored in a second transaction that
/// decides again, so the fetch holds no database connection.
pub async fn import(
	runtime: &Federation,
	source: &AgentPluginImport,
	actor: Actor,
	request: PluginImportRequest,
) -> Result<AgentPluginImportResult> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let owner = library_owner(outside, runtime, &identity.tenant, &request.url).await;
			Access::scoped(outside, &runtime.store, &identity, async |access| {
				require_agent_create(access).await?;
				require_library(runtime, access, owner, &request.url).await
			})
			.await?;
			match source.import(request).await? {
				PluginImport::Choose(roots) => Ok(AgentPluginImportResult {
					plugins: roots,
					selected: None,
				}),
				PluginImport::Loaded {
					entitlement_expires_at,
					source,
					root,
					denied,
					plugin,
					files,
				} => {
					let owner = library_owner(outside, runtime, &identity.tenant, &source).await;
					let selected =
						Access::scoped(outside, &runtime.store, &identity, async |access| {
							require_library(runtime, access, owner, &source).await?;
							let selected = store(
								access,
								&runtime.registry.validation(),
								&source,
								&plugin,
								&files,
								denied,
							)
							.await?;
							if let Some(marketplace) =
								aidash_domain::agent_plugin::MarketplaceSource::parse(&source)
							{
								crate::apps::registry::repositories::marketplace_recalls::receipt(
									&mut **access.tx,
									&marketplace,
									&plugin.digest,
									entitlement_expires_at,
								)
								.await?;
							}
							Ok(selected)
						})
						.await?;
					Ok(AgentPluginImportResult {
						plugins: vec![root],
						selected: Some(selected),
					})
				}
			}
		},
	))
	.await
}

async fn require_agent_create(access: &mut Access) -> Result<()> {
	let resource = access.resource(
		"registry",
		format!(
			"agent/{}",
			aidash_domain::identity::tenant_administration::COLLECTION
		),
		serde_json::json!({"kind": "agent"}),
	);
	access.require(&resource, "registry.create").await
}

/// Keeps the copy in the caller's Tenant and builds the reference from the stored row, so that
/// an import after a later change to how plugins load still matches definitions registered
/// earlier.
async fn store(
	access: &mut Access,
	validation: &aidash_application::registry::DefinitionValidation,
	source: &str,
	plugin: &LoadedPlugin,
	files: &[PluginFile],
	denied: Vec<String>,
) -> Result<ImportedAgentPlugin> {
	require_agent_create(access).await?;
	validation.validate_agent_plugin(&AgentPluginRef::of(plugin, source))?;
	let stored = agent_plugins::insert(&mut **access.tx, source, plugin, files, &denied).await?;
	let reference = AgentPluginRef::of(&stored.plugin, &stored.source);
	reference.validate()?;
	Ok(ImportedAgentPlugin { reference, denied })
}

// Recompute on both sides of the fetch. A failed owner check can only
// fall back to an explicit Tenant policy.
async fn library_owner(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	tenant: &str,
	source: &str,
) -> Option<uuid::Uuid> {
	if !source.starts_with("marketplace://") {
		return None;
	}
	let connection = runtime.config.marketplace.connection(tenant)?;
	if connection.owner_tenant_id.as_deref() == Some(tenant) {
		return None;
	}
	let authority = runtime.config.common_auth.as_ref()?;
	let identity = connection.personal_identity_id?;
	let bound = outside
		.exclusive(async || authority.origin_binding(identity).await)
		.await
		.ok()?;
	(bound.identity_id == identity && bound.account_id == Some(connection.owner_account_id))
		.then_some(identity)
}

/// A personal Library may enter its owner's Personal Tenant by default. Other
/// Tenants need their own explicit policy; configuration alone grants no right.
async fn require_library(
	runtime: &Federation,
	access: &mut Access,
	owner: Option<uuid::Uuid>,
	source: &str,
) -> Result<()> {
	if !source.starts_with("marketplace://") {
		return Ok(());
	}
	let connection = runtime
		.config
		.marketplace
		.connection(&access.identity.tenant)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	if connection.owner_tenant_id.as_deref() == Some(&access.identity.tenant) {
		return Ok(());
	}
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Alias, Expr, ExprTrait, Query};
	if let Some(identity) = owner {
		let keys = vec![LockKey::Uuid(identity)];
		let resource = LockResource::PersonalTenants;
		let behavior = lock_order::late_in(&mut **access.tx, resource, &keys).await?;
		// orm-query-exception: serialize the owner check with changes to the personal tenant.
		let query = Query::select()
			.column(Alias::new("identity_id"))
			.from(Alias::new("personal_tenants"))
			.and_where(Expr::col("identity_id").eq(Expr::value(identity)))
			.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
			.to_owned();
		if lock_order::query_optional(
			&mut **access.tx,
			resource,
			keys,
			LockMode::Share,
			behavior,
			query,
			None,
		)
		.await?
		.is_some()
		{
			return Ok(());
		}
	}
	let resource = access.resource(
		"marketplace_library",
		format!("account/{}", connection.owner_account_id),
		serde_json::json!({"owner_account_id":connection.owner_account_id}),
	);
	let action = "marketplace.personal_library.import";
	access.require(&resource, action).await?;
	// The built-in Tenant administrator wildcard is not an explicit opt-in to
	// bringing a person's paid Library into a different Tenant.
	let mut explicit = access.snapshot.bundle.clone();
	explicit.policies.retain(|policy| {
		policy.effect == aidash_domain::policy::Effect::Deny || policy.actions.contains(action)
	});
	let decisions: Vec<_> = access
		.subjects
		.iter()
		.map(|subject| {
			let input = access.evaluation(subject, &resource, action);
			let mut decision = explicit.evaluate(&input);
			decision.revision = access.snapshot.revision;
			(input, decision)
		})
		.collect();
	let allowed = !decisions.is_empty() && decisions.iter().all(|(_, decision)| decision.allowed);
	access.record(&decisions).await?;
	if allowed {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

/// Lists one remote server of the Tenant's copy of an Agent Plugin for the person attaching or
/// editing it, with that person's OAuth Connection or, when the server offers none, their own
/// personal secret of the name the request gives (ADR 0100, ADR 0073 amended 2026-11-16). A shared
/// Tenant Secret is never used here, whatever the request's `owner` says: a listing has no Run and
/// no Catalog Approval, so it must not reveal what a shared secret reaches. The listing goes through the
/// same public-address rule and transport as a Run's sessions. Nothing is stored: a Run checks
/// every declared digest against its own listing at Run start.
///
/// Needs `registry.create` on an Agent, as importing does, and holds no database connection while
/// it waits on the server.
pub async fn list_tools(
	runtime: &Federation,
	actor: Actor,
	request: PluginToolsRequest,
) -> Result<AttachListing> {
	use aidash_application::{
		plugin_tools::list_for_attach, ports::tools::PluginServer, tenant_secrets::SecretCall,
	};
	use aidash_capability::tenant_secret::{Attach, SecretSubject};
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	if let Some(secret) = &request.secret {
		secret.validate()?;
	}
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let stored = Access::scoped(outside, &runtime.store, &identity, async |access| {
				require_agent_create(access).await?;
				agent_plugins::get(&mut **access.tx, &request.digest).await
			})
			.await?
			.ok_or_else(|| Error::NotFound("Agent Plugin copy".into()))?;
			let reference = AgentPluginRef::of(&stored.plugin, &stored.source);
			let Some(aidash_domain::agent_plugin::McpServer::Remote(config)) =
				reference.servers.get(&request.server)
			else {
				return Err(Error::Invalid(
					"the Agent Plugin has no remote server of that name".into(),
				));
			};
			let server = PluginServer {
				plugin: reference.name.clone(),
				digest: reference.digest.clone(),
				server: request.server.clone(),
			};
			let store = &runtime.store;
			let call = |attach| -> aidash_application::Result<SecretCall> {
				Ok(SecretCall {
					destination: aidash_application::tenant_secrets::endpoint_destination(
						config.url.as_str(),
					)?,
					methods: vec!["POST".into(), "GET".into(), "DELETE".into()],
					attach,
					// A listing is no Run: like a Workbench test call it names the Tenant and one call.
					subject: SecretSubject::Workbench {
						tenant: identity.tenant.clone(),
						call: uuid::Uuid::new_v4(),
					},
					max_response_bytes: None,
				})
			};
			let owner = aidash_application::oauth_connections::Owner {
				tenant: identity.tenant.clone(),
				subject: identity.subject.clone(),
			};
			let mut connected = None;
			if let Ok(resource) =
				aidash_domain::oauth_connections::canonical_resource(config.url.as_str())
			{
				match crate::apps::execution::repositories::mcp_connections::for_owner(
					outside,
					store,
					&owner,
					&resource,
					call(Attach::Bearer)?,
				)
				.await
				{
					Ok(auth) => connected = Some(auth),
					Err(aidash_application::Error::Invalid(code))
						if code == aidash_domain::oauth_connections::CONNECTION_REQUIRED => {}
					Err(error) => return Ok(AttachListing::unavailable(&error)),
				}
			}
			let mut config = config.clone();
			let auth = match (connected, &request.secret) {
				(Some(auth), _) => Some(auth),
				(None, Some(secret)) => {
					let Some(service) = &store.tenant_secrets else {
						return Ok(AttachListing::unavailable(
							&aidash_application::Error::Invalid(
								aidash_domain::tenant_secrets::UNAVAILABLE.into(),
							),
						));
					};
					let attach =
						crate::apps::execution::repositories::mcp_connections::attach(secret);
					match service
						.call_secret_for(
							&identity.tenant,
							Some(identity.subject.as_str()),
							&secret.name,
							// Only the person's own secret, never the shared one.
							aidash_domain::tool::SecretOwner::Personal,
							config.url.as_str(),
							call(attach)?,
						)
						.await
					{
						Ok(auth) => {
							config.headers = secret.replace_in(&config.headers);
							Some(auth)
						}
						Err(error) => return Ok(AttachListing::unavailable(&error)),
					}
				}
				(None, None) => None,
			};
			let sessions =
				crate::apps::execution::repositories::mcp_connections::session_manager(store)
					.scoped(&identity.tenant);
			list_for_attach(outside, &sessions, &server, &config, auth.as_ref())
				.await
				.map_err(Into::into)
		},
	))
	.await
}
