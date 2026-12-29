//! Bind each attempt to a Workspace model and the active Run before resolving
//! any credential. Never put a key in an Agent's instructions or history.
use super::{Runtime, tools};
use crate::Store;
use crate::{database::scope::DatabaseScope, models::WorkspaceAgents};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::{InferenceRoute, WorkspaceState},
	plugins::PluginRepository,
	ports::{NoProgress, WorkspaceRepository},
	provider_access::{Access, Context, KeylessAccess, ProviderAccess, Source, WorkspaceAccess},
};
use aidash_domain::{
	ForbiddenReason, RunKind, TaskRun,
	ids::{AttemptId, PluginId},
	keyless::PermittedOrigins,
	model::ModelConfig,
	provider::InputFormat,
	task::specialist::WorkingSet,
};
use aidash_harness::{Binding, Invocation, ToolOutcome};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use std::{collections::BTreeSet, sync::Arc};

pub(super) fn estimate(model: &ModelConfig) -> i64 {
	model
		.cost
		.get("estimate_nanocredits")
		.and_then(|v| v.as_i64())
		.filter(|n| *n > 0)
		.unwrap_or(if model.provider_credential.is_some() {
			1_000_000_000
		} else {
			0
		})
}

pub(super) fn origins() -> Result<KeylessAccess> {
	let entries = std::env::var("AIDASH_KEYLESS_PRIVATE_ORIGINS").unwrap_or_default();
	Ok(KeylessAccess::permitting(PermittedOrigins::parse(
		entries.split(',').map(str::trim).filter(|s| !s.is_empty()),
	)?))
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

pub(super) fn agent<'a>(
	state: &'a WorkspaceState,
	run: &TaskRun,
) -> Result<(&'a str, &'a WorkingSet)> {
	let task = state.task(run.task_id)?;
	if run.role_kind == RunKind::GoalJudge {
		return Ok(("", &task.available));
	}
	let pin = run.agent();
	if let Some(agent) = task.specialists.get(&pin) {
		return Ok((&agent.instructions, &agent.uses));
	}
	let agent = &state.agents.get(&pin).ok_or_else(denied)?.definition;
	Ok((&agent.instructions, &agent.uses))
}

/// Agent versions are immutable. The shared domain working set covers resource
/// pins, while the server stores the tool exclusions on the same saved version.
/// Filter before the harness persists its bound names, including peer builtins.
pub(super) async fn removed(
	store: &Store,
	outside: &mut OutsideTx,
	run: &TaskRun,
) -> Result<BTreeSet<String>> {
	if run.role_kind != RunKind::Participant || run.is_task_local_specialist {
		return Ok(BTreeSet::new());
	}
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(run.workspace_id), async |tx| {
			let row = WorkspaceAgents::objects()
				.filter(WorkspaceAgents::field_workspace_id().eq(run.workspace_id.get()))
				.filter(WorkspaceAgents::field_agent_id().eq(run.agent_id.clone()))
				.filter(WorkspaceAgents::field_agent_version().eq(run.agent_version.clone()))
				.all_with_executor(tx)
				.await?
				.into_iter()
				.find(|a| a.task_id.is_none())
				.ok_or_else(|| crate::Error::from(denied()))?;
			Ok(match row.definition.get("removed_default_tools") {
				Some(names) => serde_json::from_value(names.clone())?,
				None => BTreeSet::new(),
			})
		})
		.await
		.map_err(Into::into)
}

/// Resolve only the immutable copy the Agent selected. Listing a package,
/// or successfully testing it, does not make it usable by a participant.
pub(super) async fn package(
	store: &Store,
	outside: &mut OutsideTx,
	run: &TaskRun,
	id: PluginId,
) -> Result<aidash_domain::agent_plugin::LoadedPlugin> {
	use aidash_domain::{
		agent_plugin::{self, AgentPluginRef},
		task::Actor,
	};
	let auth = run.authority();
	let by = Actor::Run(run, &auth);
	let plugin = PluginRepository::get(store, run.workspace_id, by, id).await?;
	if plugin.id != id
		|| plugin.workspace_id != run.workspace_id
		|| !plugin.enabled
		|| plugin.saved_by.is_none()
	{
		return Err(denied());
	}
	let files = store.pinned_files(outside, by, &plugin).await?;
	let loaded = agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
	if AgentPluginRef::of(&loaded, &plugin.package.source) != plugin.package {
		return Err(denied());
	}
	Ok(loaded)
}

/// A distribution supplies its KMS-backed signer and metadata repository at startup.
/// The broker path has no local key material reader and cannot fall back to one.
static BROKER: std::sync::OnceLock<WorkspaceAccess> = std::sync::OnceLock::new();

pub fn install_credential_broker(
	endpoint: String,
	issuer: String,
	audience: String,
	byok_project: String,
	signer: Arc<dyn aidash_capability::TokenSigner>,
	repository: Arc<dyn aidash_application::provider_credentials::Repository>,
) -> Result<()> {
	let issuer = aidash_integrations::inference::CapabilityIssuer::new(
		endpoint,
		issuer,
		audience,
		byok_project,
		signer,
	)?;
	BROKER
		.set(WorkspaceAccess {
			keyless: origins()?,
			repository,
			reader: None,
			issuer: Some(Arc::new(issuer)),
		})
		.map_err(|_| Error::Conflict("Credential Broker is already configured".into()))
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
		if context.workspace_id != auth.workspace_id {
			return Err(denied());
		}
		self.store
			.transact(outside, auth.workspace_id, |state, now| {
				let run = state.admit(auth, now)?;
				let reservation = state.reservations.get(&attempt).ok_or_else(denied)?;
				if reservation.task_id != auth.task_id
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
				let (_, allowed) = agent(state, run)?;
				let model = state
					.models
					.get(&self.route.model)
					.filter(|m| {
						m.enabled
							&& allowed.models.contains(&m.name)
							&& m.connection_id == self.route.connection_id
							&& m.definition.endpoint == endpoint
					})
					.ok_or_else(denied)?;
				match source {
					Source::Keyless
						if model.connection_id.is_none()
							&& model.definition.plan_connection.is_none() =>
					{
						Ok(())
					}
					Source::Workspace { provider }
						if model.definition.provider_credential.as_ref() == Some(provider) =>
					{
						let id = model.connection_id.ok_or_else(denied)?;
						let host = reqwest::Url::parse(endpoint).map_err(|_| denied())?;
						if context.provider_credential_id != Some(id.get())
							|| !state.connections.iter().any(|c| {
								c.connection_id == id
									&& c.revoked_at.is_none() && c
									.destinations
									.contains(host.host_str().unwrap_or_default())
							}) {
							return Err(denied());
						}
						Ok(())
					}
					_ => Err(denied()),
				}
			})
			.await?;
		if matches!(source, Source::Workspace { .. })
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
		match source {
			Source::Keyless => {
				return self
					.keyless
					.resolve(outside, context, endpoint, source)
					.await;
			}
			Source::Plan { .. } => return Err(denied()),
			Source::Workspace { .. } => {
				if let Some(broker) = BROKER.get() {
					return broker.resolve(outside, context, endpoint, source).await;
				}
			}
		}
		let url = reqwest::Url::parse(endpoint).map_err(|_| denied())?;
		if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
			return Err(denied());
		}
		let destination = url.host_str().ok_or_else(denied)?;
		let (host, bearer) = crate::identity::credential(
			&self.store,
			outside,
			context.workspace_id,
			self.route.connection_id.ok_or_else(denied)?,
			destination,
		)
		.await?;
		if host != destination {
			return Err(denied());
		}
		Ok(Access {
			endpoint: endpoint.to_owned(),
			bearer,
			keyless: None,
		})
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

	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> Result<Binding> {
		let auth = run.authority();
		let (model, mut instructions, plugins) =
			self.store
				.transact(outside, auth.workspace_id, move |state, now| {
					let current = state.admit(auth, now)?;
					let (text, allowed) = agent(state, current)?;
					let mut instructions = text.to_string();
					if current.role_kind == RunKind::Participant {
						for name in &allowed.skills {
							let skill = state
								.skills
								.get(name)
								.filter(|s| s.enabled)
								.ok_or_else(denied)?;
							instructions
								.push_str(&format!("\nSkill {name}\n{}", skill.definition.config));
						}
						for connection in state.connections.iter().filter(|c| {
							c.revoked_at.is_none() && allowed.connections.contains(&c.connection_id)
						}) {
							instructions.push_str(&format!(
								"\nConnection {} hosts {:?} operations {:?}",
								connection.connection_id,
								connection.destinations,
								connection.operations
							));
						}
					}
					let model = allowed
						.models
						.iter()
						.find_map(|name| {
							state.models.get(name).filter(|m| {
								m.enabled
									&& m.connection_id.is_none_or(|id| {
										state.connections.iter().any(|c| {
											c.connection_id == id && c.revoked_at.is_none()
										})
									})
							})
						})
						.cloned()
						.ok_or_else(|| Error::Unavailable("Agent has no active model".into()))?;
					Ok((model, instructions, allowed.plugins.clone()))
				})
				.await?;
		let mut plugin_mcp_tools = Vec::new();
		if run.role_kind == RunKind::Participant {
			for id in &plugins {
				let plugin_id: PluginId = id.parse().map_err(|_| denied())?;
				let plugin = package(&self.store, outside, run, plugin_id).await?;
				for skill in plugin.skills {
					instructions.push_str(&format!("\nPlugin {id}, Skill {}. Read its SKILL.md and assets via skill_asset_read with directory {}.\n{}",skill.name,skill.directory,skill.description));
				}
				plugin_mcp_tools.extend(
					super::pod_tools::list_plugin_mcp_tools(&self.store, outside, run, plugin_id)
						.await?,
				);
			}
		}
		let removed = removed(&self.store, outside, run).await?;
		let mut tools = tools::catalog(run.role_kind);
		tools.retain(|tool| {
			!removed.contains(&tool.name)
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
			auth,
			attempt,
			model.connection_id.map(|id| id.get()),
			Default::default(),
			&model.definition.model_id,
		)?;
		let provider = if model.definition.uses_plan_connection() {
			let access = crate::identity::plan_access(&self.store, outside, auth).await?;
			let scope = access.scope;
			aidash_integrations::inference::plan_provider(
				self.clients.clone(),
				model.definition.clone(),
				Arc::new(access),
				scope,
				context,
				None,
				None,
			)?
		} else {
			let policy = AccessPolicy {
				store: self.store.clone(),
				route: route.clone(),
				keyless: self.keyless.clone(),
			};
			aidash_integrations::inference::provider(
				self.clients.clone(),
				model.definition.clone(),
				Arc::new(policy),
				context,
			)?
		};
		Ok(Binding {
			route,
			provider,
			progress: Arc::new(NoProgress),
			instructions,
			tools,
			input_format: InputFormat::for_model(&model.definition),
			max_output_tokens: model.definition.provider_max_output_tokens,
			estimate_nanocredits: estimate(&model.definition),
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
}
