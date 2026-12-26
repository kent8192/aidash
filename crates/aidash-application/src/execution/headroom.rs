//! Corrections share the registered model window with task and pinned Skill context.
use crate::{
	Result,
	ports::execution::headroom::{Definitions, PromptSources},
};
use aidash_domain::{RunMetadata, model::ModelConfig, registry::AgentConfig};
use serde_json::{Value, json};

pub async fn request(scope: &dyn PromptSources, run: &RunMetadata) -> Result<usize> {
	let snapshot = scope.snapshot(run).await?;
	let agent = AgentConfig::from_snapshot(&snapshot)?;
	let mut sources = vec![];
	for binding in &snapshot.bindings {
		if binding.definition.kind == "source"
			&& binding.definition.config.get("schema_version").is_some()
		{
			let source: aidash_domain::registry::bindings::sources::NativeContext =
				serde_json::from_value(binding.definition.config.clone())?;
			if matches!(
				source.source,
				aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences { .. }
			) {
				sources.push(binding.definition.clone());
			}
		}
	}
	// One value for all Sources, so the choice between the documents and their
	// table of contents counts all of them together, as a Run does.
	let documents = if sources.is_empty() {
		Value::Null
	} else {
		let budget = crate::registry::personal::reference_budget(&snapshot)?;
		scope.documents(run, &sources, &budget).await?
	};
	let empty = documents.is_null() || documents.as_array().is_some_and(Vec::is_empty);
	let private_context = if empty {
		Value::Null
	} else {
		json!({"reference_documents":documents})
	};
	let standing = scope.standing_instructions(run).await?;
	let available =
		scope
			.validation()
			.bound_prompt_headroom_under(&snapshot, &private_context, &standing)?;

	// Deferred registration already reserves the full exposure budgets, and a
	// deferred Run never marks pinned Skills loaded.
	if !agent.core_capabilities.skills || agent.exposure_policy().is_deferred() {
		return Ok(available);
	}
	Ok(available.saturating_sub(scope.pinned_headroom(run.id).await?))
}

/// The most bytes one message to a Run may have, however large its window is.
const MESSAGE_CEILING: usize = 16_384;

pub async fn message_limit(scope: &dyn PromptSources, run: &RunMetadata) -> Result<usize> {
	// A harness outside Aidash holds a seat's window, so only the ceiling applies.
	if scope.external_agent_seat(run).await? {
		return Ok(MESSAGE_CEILING);
	}
	// The ledger still needs room for a message reference and a catch-up
	// summary when fixed instructions consume the entire planning quota.
	Ok((request(scope, run).await? / 4).clamp(1024, MESSAGE_CEILING))
}

pub async fn media_routes(scope: &dyn Definitions, run: &RunMetadata) -> Result<Vec<Vec<String>>> {
	if !run.is_local(scope.node()) {
		return Ok(vec![]);
	}
	// A seat runs no Aidash model, so there is no route to name.
	if scope.external_agent_seat(run).await? {
		return Ok(vec![]);
	}
	let snapshot = scope.snapshot(run).await?;
	let agent = AgentConfig::from_snapshot(&snapshot)?;
	let entry = snapshot
		.definitions
		.iter()
		.find(|d| {
			Some(d.identity.local()) == agent.model
				&& d.identity.registry_deployment == snapshot.agent.registry_deployment
		})
		.ok_or_else(|| crate::Error::Internal("binding snapshot holds no model definition".into()))?
		.definition
		.clone();
	let model: ModelConfig = ModelConfig::from_stored(entry.config)?;
	let mut routes = model.current_media_input_routes();
	for route in &mut routes {
		if route.iter().any(|mime| mime == "audio/wav") {
			for mime in [
				"audio/mpeg",
				"audio/mp4",
				"audio/x-m4a",
				"audio/aac",
				"audio/ogg",
				"audio/webm",
				"audio/flac",
				"audio/x-flac",
			] {
				if !route.iter().any(|accepted| accepted == mime) {
					route.push(mime.to_owned());
				}
			}
		}
	}
	Ok(routes)
}

#[cfg(test)]
mod tests;
