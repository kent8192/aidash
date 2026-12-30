//! What a Run works by: the definition of its Agent and the engine that executes it (ADR 0288).
//!
//! A participant's engine is part of its pinned definition. The two roles that Aidash plays itself
//! have none, so they take one that the Task's own Agents run on.
use super::*;
use crate::registry::{Payer, TenantAgent, estimate};
use aidash_domain::{AgentEngine, HarnessKind, task::specialist::NewSpecialist};

/// Where a Run's context keeps the engine it was last executed on.
const ENGINE: &str = "engine";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunDefinition {
	/// Without instructions for a Goal judge and a Dreaming Run: Aidash writes theirs.
	pub agent: NewSpecialist,
	pub removed_default_tools: BTreeSet<String>,
}

impl WorkspaceState {
	pub fn definition(&self, run: &TaskRun) -> Result<RunDefinition> {
		let state = self.task(run.task_id)?;
		let agent = run.agent();
		if run.role_kind != RunKind::Participant {
			return Ok(RunDefinition {
				agent: NewSpecialist {
					name: agent.agent_id.clone(),
					agent,
					instructions: String::new(),
					engine: self.engine(run)?,
					uses: state.available.uses.clone(),
				},
				removed_default_tools: BTreeSet::new(),
			});
		}
		if let Some(specialist) = state.specialists.get(&agent) {
			return Ok(RunDefinition {
				agent: NewSpecialist {
					agent,
					name: specialist.name.clone(),
					instructions: specialist.instructions.clone(),
					engine: specialist.engine.clone(),
					uses: specialist.uses.clone(),
				},
				removed_default_tools: BTreeSet::new(),
			});
		}
		let saved = self
			.registry
			.agents
			.get(&agent)
			.ok_or_else(|| missing("Agent"))?;
		Ok(RunDefinition {
			agent: saved.definition.clone(),
			removed_default_tools: saved.removed_default_tools.clone(),
		})
	}

	/// The engine for the next step of `run`. A judge or a Dreaming Run stays on the one it had for
	/// as long as that one works.
	pub fn engine(&self, run: &TaskRun) -> Result<AgentEngine> {
		if run.role_kind == RunKind::Participant {
			return Ok(self.definition(run)?.agent.engine);
		}
		let state = self.task(run.task_id)?;
		self.host_engine(state, run.role_kind, state.kept(run.id, ENGINE)?)
			.ok_or_else(|| Error::ProviderUnbound {
				provider: run.agent_id.clone(),
			})
	}

	/// What executes `run`, or executed it last.
	pub fn harness_kind(&self, run: &TaskRun) -> Result<HarnessKind> {
		let kept: Option<AgentEngine> = self.task(run.task_id)?.kept(run.id, ENGINE)?;
		let engine = kept.map_or_else(|| self.engine(run), Ok)?;
		Ok(engine.harness_kind())
	}

	/// Who pays for the next model call of `run`, if it may leave now. Ask again before each call,
	/// and send the key nowhere but to the destination this names.
	pub fn payer(&self, run: &TaskRun) -> Result<Payer<'_>> {
		self.admit_engine(&self.engine(run)?)
	}

	fn admit_engine(&self, engine: &AgentEngine) -> Result<Payer<'_>> {
		self.registry
			.admit_engine(&self.tenant, self.offering, Some(&self.workspace), engine)
	}

	/// An engine for a role that Aidash plays itself. Dreaming needs a Model and may take any of
	/// the Registry.
	fn host_engine(
		&self,
		state: &TaskState,
		role: RunKind,
		before: Option<AgentEngine>,
	) -> Option<AgentEngine> {
		let works = |engine: &AgentEngine| {
			engine.require_role(role).is_ok() && self.admit_engine(engine).is_ok()
		};
		let of_task = before
			.iter()
			.chain(&state.available.engines)
			.find(|engine| works(engine))
			.cloned();
		if of_task.is_some() || role != RunKind::Dreaming {
			return of_task;
		}
		let mut models: Vec<_> = self.registry.models.values().collect();
		models.sort_by_key(|model| (model.created_at, model.id));
		models
			.into_iter()
			.map(|model| AgentEngine::InternalModel { model_id: model.id })
			.find(works)
	}

	/// The most a model call can cost that learns from `state`, if a Model can be reached for it.
	pub(crate) fn dreaming_estimate(&self, state: &TaskState) -> Option<i64> {
		match self.host_engine(state, RunKind::Dreaming, None)? {
			AgentEngine::InternalModel { model_id } => {
				Some(estimate(&self.registry.models.get(&model_id)?.definition))
			}
			AgentEngine::ExternalAcp { .. } => None,
		}
	}

	pub(super) fn keep_engine(&mut self, auth: RunAuthority) -> Result<()> {
		let state = self.task(auth.task_id)?;
		// Without one, the Run finds out why at its next model call.
		if let Ok(engine) = self.engine(state.run(auth.run_id)?) {
			self.task_mut(auth.task_id)?
				.keep(auth.run_id, ENGINE, &engine)?;
		}
		Ok(())
	}

	/// Whether nobody can work as `run` any more, because its Agent left the Registry.
	pub(super) fn agent_is_gone(&self, run: &TaskRun) -> bool {
		run.role_kind == RunKind::Participant && self.definition(run).is_err()
	}

	/// An Agent of the Tenant that a Task of this Workspace may start with.
	pub fn offered_agent(&self, pin: &AgentRef) -> Result<&NewSpecialist> {
		let agent = self
			.registry
			.agents
			.get(pin)
			.ok_or_else(|| missing("Agent"))?;
		self.check_offer(agent)?;
		Ok(&agent.definition)
	}

	/// The newest version of every Agent that a Task of this Workspace may start with.
	pub fn offered_agents(&self) -> Vec<&TenantAgent> {
		let mut agents = self.registry.current_agents();
		agents.retain(|agent| self.check_offer(agent).is_ok());
		agents
	}

	/// A Connection that waits for its key does not stand in the way: the Runs wait for it.
	fn check_offer(&self, agent: &TenantAgent) -> Result<()> {
		let engine = &agent.definition.engine;
		self.registry
			.check_engine(&self.tenant, self.offering, engine)?;
		if let Payer::Connection { connection, .. } = self.registry.payer(engine)? {
			connection.scope.for_workspace(&self.workspace)?;
		}
		Ok(())
	}

	/// The Agents for a Task that names none: those of the last Task here, in their newest
	/// versions, as far as they are still offered. Only a Workspace without any Task takes all
	/// that are.
	pub fn default_agents(&self) -> Result<Vec<AgentRef>> {
		let offered = self.offered_agents();
		let newest = |id: &str| {
			offered
				.iter()
				.map(|agent| &agent.definition.agent)
				.find(|pin| pin.agent_id == id)
		};
		let last = self
			.tasks
			.values()
			.max_by_key(|state| (state.task.created_at, state.task.id));
		let agents: Vec<AgentRef> = match last {
			Some(last) => last
				.agents
				.iter()
				.filter_map(|pin| newest(&pin.agent_id))
				.cloned()
				.collect(),
			None => offered
				.iter()
				.map(|agent| agent.definition.agent.clone())
				.collect(),
		};
		if agents.is_empty() {
			return Err(Error::Conflict(
				if last.is_some() {
					"The Agents of the last Task are no longer offered here. Name the Agents for this one."
				} else {
					"The Tenant has no Agent for this Workspace yet."
				}
				.into(),
			));
		}
		Ok(agents)
	}
}

impl TaskState {
	/// What the host keeps for a Run under `key`. It reaches no other Run's input.
	pub fn kept<T: serde::de::DeserializeOwned>(&self, run: RunId, key: &str) -> Result<Option<T>> {
		self.contexts
			.get(&run)
			.and_then(|context| context.get(key))
			.map(T::deserialize)
			.transpose()
			.map_err(Into::into)
	}

	pub fn keep<T: serde::Serialize>(&mut self, run: RunId, key: &str, value: &T) -> Result<()> {
		self.contexts
			.entry(run)
			.or_insert_with(|| serde_json::json!({}))
			.as_object_mut()
			.ok_or_else(|| Error::Invalid("invalid Run context".into()))?
			.insert(key.into(), serde_json::to_value(value)?);
		Ok(())
	}
}
