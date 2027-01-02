//! Bind each attempt to the engine its Run may use now, before resolving any credential. Never put
//! a key in an Agent's instructions or history.
use super::{Runtime, tools};
use crate::{Store, identity};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::{InferenceRoute, WorkspaceState},
	model_calls::PlanRetry,
	plugins::{Caller, PluginRepository},
	ports::{InferenceProgressSink, ModelProvider, NoProgress},
	provider_access::{Access, Context, CredentialAccess, KeylessAccess, ProviderAccess, Source},
	registry::{Payer, Subscription, TenantModel},
};
use aidash_capability::workspace_secret::SecretSubject;
use aidash_domain::{
	AgentEngine, ForbiddenReason, RunAuthority, RunKind, TaskRun, TenantId,
	agent_plugin::{self, AgentPluginRef, LoadedPlugin, PluginFile},
	identity::Principal,
	ids::{AttemptId, ConnectionId, PluginId},
	keyless::PermittedOrigins,
	provider::{InputFormat, ModelRequest, ModelResponse},
	provider_credentials::Provider,
};
use aidash_harness::{Binding, CacheKeys, Invocation, ToolOutcome};
use aidash_integrations::inference::CapabilityIssuer;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::Arc;

pub(crate) fn origins() -> Result<KeylessAccess> {
	let entries = std::env::var("AIDASH_KEYLESS_PRIVATE_ORIGINS").unwrap_or_default();
	Ok(KeylessAccess::permitting(PermittedOrigins::parse(
		entries.split(',').map(str::trim).filter(|s| !s.is_empty()),
	)?))
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

/// The Model that Aidash calls itself for `run`. One that left the Registry can come back, so the
/// Run waits for it.
fn model<'a>(state: &'a WorkspaceState, run: &TaskRun) -> Result<&'a TenantModel> {
	let AgentEngine::InternalModel { model_id } = state.engine(run)? else {
		return Err(Error::Invalid(
			"An External Agent makes its own model calls".into(),
		));
	};
	let unbound = || Error::ProviderUnbound {
		provider: state
			.registry
			.models
			.get(&model_id)
			.map_or_else(|| model_id.to_string(), |model| model.name.clone()),
	};
	state.registry.model(model_id).map_err(|_| unbound())
}

/// Resolve only the immutable copy the Agent selected. Listing a package,
/// or successfully testing it, does not make it usable by a participant.
pub(crate) async fn plugin_package(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	id: PluginId,
) -> Result<(LoadedPlugin, Vec<PluginFile>)> {
	let by = Caller::Workspace(auth.workspace_id, Principal::Run(auth));
	// The Registry shows a caller nothing but what belongs to the Tenant of the Workspace.
	let plugin = PluginRepository::get(store, by, id).await?;
	if plugin.id != id || !plugin.enabled || plugin.saved_by.is_none() {
		return Err(Error::NotFound("Plugin".into()));
	}
	let files = store.pinned_files(outside, by, &plugin).await?;
	let loaded = agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
	if AgentPluginRef::of(&loaded, &plugin.package.source) != plugin.package {
		return Err(denied());
	}
	// Enforce dependency policy on retained evidence (or freshly extracted lockfile inventory)
	// on every Run use so policy tightenings or recalls take effect immediately (`PO.md`).
	let subject = if matches!(
		&plugin.package.source,
		aidash_domain::agent_plugin::PluginSource::Marketplace { .. }
	) {
		aidash_domain::dependency_policy::Subject::Marketplace
	} else {
		aidash_domain::dependency_policy::Subject::AgentPlugin
	};
	let subject_str = subject.as_str().to_owned();
	let digest = plugin
		.package
		.digest
		.strip_prefix("sha256:")
		.unwrap_or(&plugin.package.digest)
		.to_owned();
	let tenant_id = plugin.tenant_id;
	let fallback_inventory =
		aidash_domain::dependency_policy::plugin_inventory(&loaded, &files, &plugin.package.source);
	let (policy, stored_ev, now) = store
		.look(outside, auth.workspace_id, async |tx, now| {
			use reinhardt::db::orm::Model;
			let tenant = crate::store::tenants::read_tenant(tx, tenant_id).await?;
			let reg = crate::store::registry::load(tx, &tenant).await?;
			let row = crate::models::DependencyEvidence::objects()
				.filter(crate::models::DependencyEvidence::field_tenant_id().eq(tenant_id.get()))
				.filter(crate::models::DependencyEvidence::field_subject().eq(subject_str))
				.filter(crate::models::DependencyEvidence::field_sha256().eq(digest.clone()))
				.all_with_executor(tx)
				.await?
				.pop();
			let ev = row.and_then(|r| {
				serde_json::from_value::<aidash_domain::dependency_policy::Evidence>(r.evidence)
					.ok()
			});
			Ok((reg.dependencies, ev, now))
		})
		.await?;
	let evidence = stored_ev.unwrap_or_else(|| aidash_domain::dependency_policy::Evidence {
		subject,
		sha256: digest,
		inventory: fallback_inventory,
		matches: Vec::new(),
		malware: false,
		scan: None,
		evaluated_at: now,
		recalled: None,
	});
	use aidash_domain::agent_result::Explain as _;
	policy
		.require(
			&evidence,
			aidash_domain::dependency_policy::EvalContext {
				workspace: Some(auth.workspace_id),
				now,
			},
		)
		.map_err(|refusal| Error::Refused(refusal.explain().code().as_str().into()))?;
	Ok((loaded, files))
}

/// Tells the Tenant when a provider does not know the key of a Connection. The Runs that need it
/// then wait until somebody connects it again, and nothing more is sent with the key.
struct KeyWatch {
	store: Store,
	tenant: TenantId,
	connection: ConnectionId,
	bound_at: DateTime<Utc>,
	provider: Arc<dyn ModelProvider>,
}

#[async_trait]
impl ModelProvider for KeyWatch {
	async fn infer(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		self.infer_attempt(outside, request, progress, &mut PlanRetry::default())
			.await
	}

	async fn admit(&self, outside: &mut OutsideTx, retry: &mut PlanRetry) -> Result<()> {
		self.provider.admit(outside, retry).await
	}

	async fn infer_attempt(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut PlanRetry,
	) -> Result<ModelResponse> {
		let answer = self
			.provider
			.infer_attempt(outside, request, progress, retry)
			.await;
		if answer.as_ref().is_err_and(Error::refuses_the_key) {
			let told = self
				.store
				.connection_refused(outside, self.tenant, self.connection, self.bound_at)
				.await;
			// The Run has to settle its call all the same.
			if let Err(error) = told {
				tracing::warn!(tenant = %self.tenant, connection = %self.connection, %error,
					"A refused key could not be marked");
			}
		}
		answer
	}
}

/// A distribution supplies its KMS-backed signer and metadata repository at startup.
/// The broker path has no local key material reader and cannot fall back to one.
pub(crate) static BROKER: std::sync::OnceLock<CredentialAccess> = std::sync::OnceLock::new();

pub fn install_credential_broker(
	issuer: CapabilityIssuer,
	repository: Arc<dyn aidash_application::provider_credentials::Repository>,
) -> Result<()> {
	BROKER
		.set(brokered(issuer, repository)?)
		.map_err(|_| Error::Conflict("Credential Broker is already configured".into()))
}

/// Model calls whose key only a Credential Broker can read.
pub fn brokered(
	issuer: CapabilityIssuer,
	repository: Arc<dyn aidash_application::provider_credentials::Repository>,
) -> Result<CredentialAccess> {
	Ok(CredentialAccess {
		keyless: origins()?,
		repository,
		reader: None,
		issuer: Some(Arc::new(issuer)),
	})
}

/// Whether the key behind `source` came from its provider when a person signed in there. Only the
/// Credential Broker keeps those. What a person pasted is a secret of the Tenant, which
/// [`identity::model_access`] spends.
pub(crate) fn is_issued(source: &Source) -> bool {
	matches!(source, Source::Tenant { provider } if Provider::authorized(provider).is_some())
}

struct AccessPolicy {
	store: Store,
	route: InferenceRoute,
	keyless: KeylessAccess,
}

#[async_trait]
impl ProviderAccess for AccessPolicy {
	async fn check(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()> {
		let auth = context.run.ok_or_else(denied)?;
		let attempt = AttemptId::from(aidash_integrations::inference::run_subject(context)?.call);
		if context.workspace_id != Some(auth.workspace_id) {
			return Err(denied());
		}
		self.store
			.read_task(outside, auth.workspace_id, auth.task_id, |state, now| {
				let run = state.admit(auth, now)?;
				let reservation = state.reservations.get(&attempt).ok_or_else(denied)?;
				if state.tenant.id != context.tenant_id
					|| reservation.task_id != auth.task_id
					|| reservation.run_id != auth.run_id
					|| reservation.execution_generation != auth.generation
					|| reservation.state != aidash_domain::budgets::ReservationState::Dispatched
					|| state
						.inference_usage
						.get(&attempt)
						.is_none_or(|row| row.route != self.route)
				{
					return Err(denied());
				}
				let payer = state.payer(run)?;
				let model = model(state, run)?;
				if model.name != self.route.model
					|| model.connection_id != self.route.connection_id
					|| model.definition.endpoint != endpoint
				{
					return Err(denied());
				}
				let host = reqwest::Url::parse(endpoint).map_err(|_| denied())?;
				match (source, payer) {
					(Source::Keyless, Payer::Nobody) => Ok(()),
					(
						Source::Tenant { provider },
						Payer::Connection {
							connection,
							destination,
						},
					) if model.definition.provider_credential.as_ref() == Some(provider)
						&& context.provider_credential_id == Some(connection.id().get())
						&& host.host_str() == Some(destination.as_str()) =>
					{
						Ok(())
					}
					_ => Err(denied()),
				}
			})
			.await?;
		if is_issued(source)
			&& let Some(broker) = BROKER.get()
		{
			broker.check(outside, context, endpoint, source).await?;
		}
		if matches!(source, Source::Keyless) {
			self.keyless
				.check(outside, context, endpoint, source)
				.await?;
		}
		Ok(())
	}
	async fn resolve(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		self.check(outside, context, endpoint, source).await?;
		let provider = match source {
			Source::Keyless => {
				return self
					.keyless
					.resolve(outside, context, endpoint, source)
					.await;
			}
			Source::Plan { .. } => return Err(denied()),
			Source::Tenant { provider } => provider,
		};
		if is_issued(source)
			&& let Some(broker) = BROKER.get()
		{
			return broker.resolve(outside, context, endpoint, source).await;
		}
		let run = aidash_integrations::inference::run_subject(context)?;
		identity::model_access(
			&self.store,
			outside,
			context.tenant_id,
			self.route.connection_id.ok_or_else(denied)?,
			provider,
			endpoint,
			SecretSubject::Run(run),
		)
		.await
	}
}

#[async_trait]
impl aidash_harness::Runtime for Runtime {
	fn free_slots(&self) -> u64 {
		if *self.drain.borrow() {
			0
		} else {
			let free = self.slots.available_permits() as u64;
			self.store.limits.as_ref().map_or(free, |limits| {
				free.min(
					limits
						.slots()
						.unwrap_or_default()
						.saturating_sub(self.occupied()),
				)
			})
		}
	}

	fn checkpoint_quota(&self) -> u64 {
		super::scratch::checkpoint_quota()
			.unwrap_or_else(|_| aidash_domain::CheckpointPolicy::default().quota_bytes)
	}

	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> Result<Binding> {
		let auth = run.authority();
		let (tenant, bound_at, model, plan, definition, mut instructions) = self
			.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					let run = state.admit(auth, now)?;
					let plan = matches!(
						state.payer(run)?,
						Payer::Subscription(Subscription::ChatgptPlan)
					);
					let model = model(state, run)?.clone();
					let definition = state.definition(run)?;
					let mut instructions = definition.agent.instructions.clone();
					if run.role_kind == RunKind::Participant {
						let uses = &definition.agent.uses;
						for (name, skill) in uses
							.skills
							.iter()
							.filter_map(|name| state.registry.skills.get_key_value(name))
							.filter(|(_, skill)| skill.enabled)
						{
							instructions
								.push_str(&format!("\nSkill {name}\n{}", skill.definition.config));
						}
						for connection in uses
							.connections
							.iter()
							.filter_map(|id| state.registry.connections.get(id))
							.filter(|connection| {
								connection.is_active()
									&& connection.scope.for_workspace(&state.workspace).is_ok()
							}) {
							instructions.push_str(&format!(
								"\nConnection {} ({}) hosts {:?} operations {:?}",
								connection.id(),
								connection.name,
								connection.scope.destinations,
								connection.scope.operations
							));
						}
					}
					Ok((state.tenant.id, now, model, plan, definition, instructions))
				},
			)
			.await?;
		let mut plugins = Vec::new();
		let mut plugin_mcp_tools = Vec::new();
		if run.role_kind == RunKind::Participant {
			for id in &definition.agent.uses.plugins {
				let plugin_id: PluginId = id.parse().map_err(|_| denied())?;
				let (plugin, _) = match plugin_package(&self.store, outside, auth, plugin_id).await
				{
					Ok(package) => package,
					// An Administrator turned it off, or removed it.
					Err(Error::NotFound(_)) => continue,
					Err(error) => return Err(error),
				};
				plugins.push(plugin_id);
				for skill in plugin.skills {
					instructions.push_str(&format!(
						"\nPlugin {id}, Skill {}. Read its SKILL.md and assets via \
						 skill_asset_read with directory {}.\n{}",
						skill.name, skill.directory, skill.description
					));
				}
				plugin_mcp_tools.extend(
					super::pod_tools::list_plugin_mcp_tools(&self.store, outside, auth, plugin_id)
						.await?,
				);
			}
		}
		let mut tools = tools::catalog(run.role_kind);
		tools.retain(|tool| {
			!definition.removed_default_tools.contains(&tool.name)
				&& (tool.name != "skill_asset_read" || !plugins.is_empty())
		});
		for mcp_tool in plugin_mcp_tools {
			if !tools.iter().any(|existing| existing.name == mcp_tool.name) {
				tools.push(mcp_tool);
			}
		}
		let route = InferenceRoute {
			model: model.name,
			connection_id: model.connection_id,
		};
		let context = aidash_integrations::inference::run_context(
			tenant,
			auth,
			attempt,
			model.connection_id.map(|id| id.get()),
			Default::default(),
			&model.definition.model_id,
		)?;
		let cache_salt = &self.store.cache_salt;
		let provider = if plan {
			let access = crate::identity::plan_access(&self.store, outside, auth).await?;
			let scope = access.scope;
			aidash_integrations::inference::plan_provider(
				self.clients.clone(),
				model.definition.clone(),
				Arc::new(access),
				scope,
				context,
				cache_salt.clone(),
				None,
			)?
		} else {
			let policy = AccessPolicy {
				store: self.store.clone(),
				route: route.clone(),
				keyless: self.keyless.clone(),
			};
			let provider = aidash_integrations::inference::salted_provider(
				self.clients.clone(),
				model.definition.clone(),
				Arc::new(policy),
				context,
				cache_salt.clone(),
			)?;
			match route.connection_id {
				Some(connection) => Arc::new(KeyWatch {
					store: self.store.clone(),
					tenant,
					connection,
					bound_at,
					provider,
				}),
				None => provider,
			}
		};
		Ok(Binding {
			route,
			provider,
			progress: Arc::new(NoProgress),
			instructions,
			tools,
			input_format: InputFormat::for_model(&model.definition),
			max_output_tokens: model.definition.provider_max_output_tokens,
			context_window: model.definition.context_window,
			cache_keys: cache_salt.as_ref().map(|keys| CacheKeys {
				current: keys.current(),
				configured: keys.versions(),
			}),
			cache_breakpoints: model.definition.accepts_cache_breakpoints(),
		})
	}
	async fn invoke(&self, outside: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		tools::execute(&self.store, outside, invocation, false).await
	}
	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> Result<ToolOutcome> {
		tools::execute(&self.store, outside, invocation, true).await
	}
	async fn resolve_media(
		&self,
		outside: &mut OutsideTx,
		auth: aidash_domain::RunAuthority,
		reference: &aidash_domain::media::MediaReference,
	) -> Result<Option<aidash_domain::provider::ContentPart>> {
		tools::resolve_media(&self.store, outside, auth, reference).await
	}
	async fn cancel_turn(
		&self,
		outside: &mut OutsideTx,
		auth: aidash_domain::RunAuthority,
		intent: aidash_harness::acp::UrgentCancel,
	) -> Result<bool> {
		crate::acp::cancel_turn(&self.store, outside, auth, intent).await
	}

	async fn take_turn(
		&self,
		outside: &mut OutsideTx,
		turn: aidash_harness::acp::Turn,
	) -> Result<()> {
		crate::acp::take_turn(&self.store, outside, turn).await
	}
}

#[cfg(test)]
mod tests;
