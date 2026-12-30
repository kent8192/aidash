//! Recheck current execution and every pinned dependency before accepting worker output.
use crate::{
	Error, Result,
	ports::authorization::guard::{RunGuardScope, RunRefusal, UseRecheckScope},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::registry::bindings::builtin_agents::optional_tool;
use aidash_domain::{
	RunMetadata,
	external_agent::ExternalAgentSnapshot,
	registry::{AgentConfig, EntityRef, Entry, bindings::BindingSnapshot},
};

/// Discriminated authorized execution target returned by [`authorize_target`] (ADR 0252).
#[derive(Debug, Clone)]
pub enum AuthorizedRunTarget {
	Internal(Box<AgentConfig>),
	External(Box<ExternalAgentSnapshot>),
}

/// What a [`recheck`] of the definitions a Run uses found.
pub enum UseRecheck {
	/// The Run's Agent and everything in its Binding may still be used.
	Usable {
		entry: Box<Entry>,
		agent: Box<AgentConfig>,
	},
	/// The Run's direct External Agent seat entry still has active `agent.execute`
	/// Catalog Approval without requiring a `BindingSnapshot` or Aidash model (ADR 0252).
	ExternalUsable {
		entry: Box<Entry>,
		seat: Box<ExternalAgentSnapshot>,
	},
	/// The first definition the Run may not use.
	Blocked(EntityRef),
	/// The Agent's reference embedding is missing or no longer approved. The Run may not use it,
	/// as with [`Self::Blocked`]; the difference is what [`authorize`] answers, which is to
	/// register a new Agent version rather than to refuse.
	EmbeddingUnavailable(EntityRef),
}

impl UseRecheck {
	/// The definition the Run may not use, if there is one.
	pub fn blocked(self) -> Option<EntityRef> {
		match self {
			Self::Usable { .. } | Self::ExternalUsable { .. } => None,
			Self::Blocked(reference) | Self::EmbeddingUnavailable(reference) => Some(reference),
		}
	}
}

/// A definition reads differently from the one the Run was admitted with, for
/// example after an update of a system declaration (ADR 0202).
pub fn definition_changed(definition: &EntityRef) -> Error {
	Error::Conflict(format!(
		"admitted definition changed: {}@{}",
		definition.id, definition.version
	))
}

fn embedding_unavailable() -> Error {
	Error::Invalid("reference embedding is unavailable; register a new agent version".into())
}

/// The first definition the Run may not use, or none: its own Agent
/// (`agent.execute`) and every definition of its Binding snapshot
/// (`registry.read`) under the current Catalog Approval and policy (#769).
///
/// This is the Use Recheck. A definition the Run only read from another Run is
/// not part of it.
pub async fn use_recheck(
	scope: &mut dyn UseRecheckScope,
	run: &RunMetadata,
) -> Result<Option<EntityRef>> {
	Ok(recheck(scope, run, true).await?.blocked())
}

/// [`use_recheck`] that also hands back what [`authorize`] needs of the Agent.
/// Without `read_context` only the Agent itself is checked, as failure delivery
/// cannot rebuild an inference context.
pub async fn recheck(
	scope: &mut dyn UseRecheckScope,
	run: &RunMetadata,
	read_context: bool,
) -> Result<UseRecheck> {
	if let Some(seat) = scope.external_agent_seat(run).await? {
		if seat.entry.id != run.agent_id || seat.entry.version != run.agent_version {
			return Ok(UseRecheck::Blocked(seat.entry));
		}
		return match scope.catalog(&seat.entry, "agent.execute").await {
			Ok(entry) if entry.kind == "external_agent" => Ok(UseRecheck::ExternalUsable {
				entry: Box::new(entry),
				seat: Box::new(seat),
			}),
			Ok(_) | Err(Error::ForbiddenBecause(_)) => Ok(UseRecheck::Blocked(seat.entry)),
			Err(error) => Err(error),
		};
	}
	let entry = match approved_agent(scope, run).await? {
		Ok(entry) => entry,
		Err(reference) => return Ok(UseRecheck::Blocked(reference)),
	};
	if read_context {
		let snapshot = scope.binding_snapshot(run).await?;
		check_binding(scope, &snapshot, entry).await
	} else {
		let agent = AgentConfig::from_stored(entry.config.clone())?;
		Ok(UseRecheck::Usable {
			entry: Box::new(entry),
			agent: Box::new(agent),
		})
	}
}

/// Use Recheck for an action that already loaded its admitted Binding.
pub async fn recheck_loaded_binding(
	scope: &mut dyn UseRecheckScope,
	run: &RunMetadata,
	snapshot: &BindingSnapshot,
) -> Result<Option<EntityRef>> {
	let entry = match approved_agent(scope, run).await? {
		Ok(entry) => entry,
		Err(reference) => return Ok(Some(reference)),
	};
	Ok(check_binding(scope, snapshot, entry).await?.blocked())
}

async fn approved_agent(
	scope: &mut dyn UseRecheckScope,
	run: &RunMetadata,
) -> Result<std::result::Result<Entry, EntityRef>> {
	let reference = EntityRef {
		id: run.agent_id.clone(),
		version: run.agent_version.clone(),
	};
	match scope.catalog(&reference, "agent.execute").await {
		Ok(entry) => Ok(Ok(entry)),
		Err(Error::ForbiddenBecause(_)) => Ok(Err(reference)),
		Err(error) => Err(error),
	}
}

async fn check_binding(
	scope: &mut dyn UseRecheckScope,
	snapshot: &BindingSnapshot,
	entry: Entry,
) -> Result<UseRecheck> {
	let agent = AgentConfig::from_snapshot(snapshot)?;
	// Current local approval applies independently of a newer active pointer.
	// Never resolve another Node's definition by its unqualified ID through
	// this local catalog.
	// A delegated agent's own dependencies are pinned here as metadata and are
	// restricted to that agent, who uses them directly in its own Run.
	let delegated = snapshot.delegated_users()?;
	for saved in &snapshot.definitions {
		if saved.identity.registry_deployment != scope.node_id() {
			continue;
		}
		// Pre-0138 deferred Runs pinned `aidash.capability_unload@1.0.0`; dispatch
		// and exposure skip it, so Use Recheck must not block resume on a Catalog
		// Approval row for the retired builtin (ADR 0272).
		if saved.identity.id == "aidash.capability_unload"
			&& saved.identity.version == "1.0.0"
			&& aidash_domain::registry::bindings::is_retired_capability_unload_pinned(
				&saved.definition,
				&saved.digest,
			) {
			continue;
		}
		let is_reference_embedding = agent
			.reference_embedding
			.as_ref()
			.is_some_and(|reference| saved.identity.local() == *reference);
		if is_reference_embedding
			&& !scope
				.reference_embedding_available(&saved.identity.local())
				.await?
		{
			return Ok(UseRecheck::EmbeddingUnavailable(saved.identity.local()));
		}
		let current = if optional_tool(&snapshot.agent, &saved.identity)
			|| crate::registry::system::switchable(&saved.definition)
		{
			scope.optional_tool_metadata(&saved.identity.local()).await
		} else if aidash_domain::registry::bindings::sources::is_selection_decider(
			&saved.definition,
		) {
			// Dispatch approval may be deferred; readable immutable metadata may not.
			scope.metadata(&saved.identity.local()).await
		} else {
			match delegated.get(&saved.identity) {
				Some(users) => {
					let users = users.iter().map(|user| user.local()).collect::<Vec<_>>();
					scope
						.closure_catalog(&saved.identity.local(), "registry.read", &users)
						.await
				}
				None => {
					scope
						.catalog(&saved.identity.local(), "registry.read")
						.await
				}
			}
		};
		let mut current = match current {
			Ok(current) => current,
			Err(Error::ForbiddenBecause(_)) => {
				return Ok(UseRecheck::Blocked(saved.identity.local()));
			}
			Err(error) => return Err(error),
		};
		// A Built-in agent is stored without binding normalization; admission
		// saved the same bindings normalized, so compare it in that form (#1155).
		if current.binding_normalization.is_none() && current.kind == "agent" {
			current.binding_normalization = saved.definition.binding_normalization.clone();
		}
		let current = aidash_domain::registry::bindings::memory_defaults::as_pinned(
			current,
			&saved.definition,
		);
		if aidash_domain::registry::rules::digest(&serde_json::to_value(current)?) != saved.digest {
			return Err(if is_reference_embedding {
				embedding_unavailable()
			} else {
				definition_changed(&saved.identity.local())
			});
		}
	}
	Ok(UseRecheck::Usable {
		entry: Box::new(entry),
		agent: Box::new(agent),
	})
}

/// The refusal as the worker reports it: a policy denial that names its check pauses the Run, a
/// source that is gone fails it. Neither is a bare `Forbidden`.
fn refusal_error(refusal: RunRefusal) -> Error {
	match refusal {
		RunRefusal::Authority { check } => {
			crate::authorization::worker_entry::policy_refusal(&check)
		}
		RunRefusal::Removed { check } => crate::authorization::worker_entry::unliftable_refusal(
			&check,
			"a record this Run read was deleted or withdrawn",
		),
	}
}

pub async fn authorize_target(
	scope: &mut dyn RunGuardScope,
	run: &RunMetadata,
	read_context: bool,
) -> Result<AuthorizedRunTarget> {
	if !scope.run_visible(run).await? {
		match scope.run_refusal(run).await? {
			// Failure delivery only closes the Task and reads nothing a Run read, so a source
			// that is gone must not strand it.
			RunRefusal::Removed { .. } if !read_context => {}
			refusal => return Err(refusal_error(refusal)),
		}
	}
	let task = scope.task_read(run.task_id).await?;
	let resource = scope.task_resource(&task).await?;
	scope.require(&resource, "task.execute").await?;
	let reference = EntityRef {
		id: run.agent_id.clone(),
		version: run.agent_version.clone(),
	};
	scope.require_live(run.task_id, &reference).await?;
	match recheck(scope, run, read_context).await? {
		UseRecheck::Usable { entry, agent } => {
			super::require_agent(scope.bundle(), &run.executor_subject(scope.node_id()))?;
			scope.check_pinned(&entry).await?;
			if !read_context {
				// Failure delivery only closes the Task under current Task, Agent and
				// installation authority. It cannot infer, read Sources or invoke Tools.
				// A damaged inference context must not strand that durable obligation.
				return Ok(AuthorizedRunTarget::Internal(agent));
			}
			if agent.needs_context_authority() {
				scope.context_authority(run).await?;
			}
			Ok(AuthorizedRunTarget::Internal(agent))
		}
		UseRecheck::ExternalUsable { entry, seat } => {
			// Direct External Agent seats retain the delegating requester's chain
			// without requiring a synthetic internal `kind == "agent"` subject.
			scope.check_pinned(&entry).await?;
			Ok(AuthorizedRunTarget::External(seat))
		}
		UseRecheck::Blocked(_) => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		)),
		UseRecheck::EmbeddingUnavailable(_) => Err(embedding_unavailable()),
	}
}

pub async fn authorize(
	scope: &mut dyn RunGuardScope,
	run: &RunMetadata,
	read_context: bool,
) -> Result<AgentConfig> {
	match authorize_target(scope, run, read_context).await? {
		AuthorizedRunTarget::Internal(agent) => Ok(*agent),
		AuthorizedRunTarget::External(_) => {
			Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
		}
	}
}
#[cfg(test)]
mod tests;
