//! Current provider authority is identical for direct worker inference and resumed execution.
use crate::{Error, Result, ports::authorization::inference::InferenceScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunMetadata,
	registry::{AgentConfig, EntityRef},
};
pub async fn authorize(
	scope: &mut dyn InferenceScope,
	run: &RunMetadata,
	agent: &AgentConfig,
) -> Result<()> {
	let model = agent.run_model(&run.agent_id, &run.agent_version)?;
	if scope.remote() {
		if let Some(model) = model {
			scope.catalog(model, "model.infer").await?;
		}
		for skill in &agent.skills {
			scope.catalog(skill, "skill.use").await?;
		}
		return Ok(());
	}
	if agent.needs_context_authority() {
		scope.context_authority(run).await?;
	}
	let node = scope
		.node_id()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?
		.to_owned();
	scope
		.require_live(
			&node,
			run,
			&EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
		)
		.await?;
	if let Some(model) = model {
		scope.catalog(model, "model.infer").await?;
	}
	for skill in &agent.skills {
		scope.catalog(skill, "skill.use").await?;
	}
	if agent.memory.is_none()
		|| (!agent.conversation_memory && !agent.semantic_memory)
		|| !aidash_domain::tool::contract::AgentFlag::MemoryRead.permitted(agent)
	{
		return Ok(());
	}
	let resource = scope.memory_resource(run).await?;
	scope.require(&resource, "memory.read").await
}
#[cfg(test)]
mod tests;
