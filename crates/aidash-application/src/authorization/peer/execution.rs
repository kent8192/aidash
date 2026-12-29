//! Pinned dependency checks are shared by HTTP preflight, admission and worker refresh.
use crate::{Error, Result, ports::authorization::peer::PeerInspectionScope};
use aidash_domain::{
	federation::{
		execution::{
			Definition, Inspection, PublicTool, ReceiverRefusal, Refusal, ToolListSide,
			admission::InspectInput,
		},
		tool_lists::ToolList,
	},
	policy::SubjectKind,
	registry::{
		AgentConfig, EntityRef, Entry,
		bindings::{BindingOrigin, BindingSnapshot},
		rules::digest,
	},
	tool::{ToolReach, builtin_reach},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
/// `saved` is the definition the snapshot pinned: an earlier Run keeps the built-in
/// Memory it was admitted with, also in the returned metadata (ADR 0202).
async fn definition(
	access: &mut dyn PeerInspectionScope,
	reference: &EntityRef,
	kind: &str,
	action: &str,
	users: &[EntityRef],
	saved: Option<&Entry>,
	definitions: &mut BTreeMap<(String, String), Definition>,
) -> Result<Entry> {
	let entry = if users.is_empty() {
		access.entry(reference, action).await
	} else {
		access.closure_entry(reference, action, users).await
	}
	.map_err(|error| match error {
		// A definition this Node lacks is refused like an unapproved one, so a peer
		// cannot tell the two apart (#813 keeps `NotFound` for local callers only).
		Error::ForbiddenBecause(_) | Error::NotFound(_) => Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::CatalogApproval,
		),
		Error::AuthorityRefused(_) => {
			Error::RemoteExecutionRefused(aidash_domain::federation::execution::Refusal::Policy)
		}
		other => other,
	})?;
	access
		.require(&access.entry_resource(&entry), "registry.read")
		.await?;
	if entry.kind != kind {
		return Err(Error::Invalid(
			"executor dependency has the wrong kind".into(),
		));
	}
	let entry = match saved {
		Some(saved) => aidash_domain::registry::bindings::memory_defaults::as_pinned(entry, saved),
		None => entry,
	};
	definitions.insert(
		(entry.id.clone(), entry.version.clone()),
		Definition {
			entry: reference.clone(),
			kind: entry.kind.clone(),
			digest: digest(&serde_json::to_value(&entry)?),
			metadata: entry.clone(),
		},
	);
	Ok(entry)
}
async fn inspect_in(
	access: &mut dyn PeerInspectionScope,
	node: &str,
	input: &InspectInput,
	pinned: Option<&Inspection>,
) -> Result<Inspection> {
	if input.agent.id == crate::registry::system::configurator::ID {
		return Err(Error::RemoteExecutionRefused(Refusal::InvalidExecutor));
	}
	// Receiving external execution is separate from advertising metadata.
	let resource = access.receiver_resource().await?;
	access
		.require(&resource, "federation.execute")
		.await
		.map_err(|error| match error {
			Error::ForbiddenBecause(_) => {
				Error::RemoteExecutionRefused(aidash_domain::federation::execution::Refusal::Policy)
			}
			other => other,
		})?;
	let resolved;
	let input = if input.agent.is_latest() {
		if pinned.is_some() {
			return Err(Error::RemoteExecutionRefused(Refusal::DefinitionChanged));
		}
		resolved = InspectInput {
			agent: access.latest_agent(&input.agent).await?,
			..input.clone()
		};
		&resolved
	} else {
		input
	};
	// The agent runs on the receiving Node, whose address names its subject.
	let executor = aidash_domain::agent_subject(
		&access.receiver_address(),
		&input.agent.id,
		&input.agent.version,
	);
	let valid_executor = access
		.bundle()
		.subjects
		.get(&executor)
		.is_some_and(|subject| subject.kind == SubjectKind::Agent);
	let invalid_kind = access
		.bundle()
		.subjects
		.get(&executor)
		.is_some_and(|subject| subject.kind != SubjectKind::Agent);
	let generation = access.generation(node, input).await?;
	access.push_subject(executor);
	if invalid_kind {
		access.invalid_executor(&resource).await?;
		return Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::InvalidExecutor,
		));
	}
	let authorized = access.require(&resource, "federation.execute").await;
	// Only this Node's Catalog Approval creates the executor subject. A missing
	// subject is still evaluated above so its denial is audited, but the refusal
	// names the missing approval instead of an authority-approval pause.
	if !valid_executor {
		return match authorized {
			Ok(()) | Err(Error::ForbiddenBecause(_) | Error::RemoteExecutionRefused(_)) => {
				Err(Error::RemoteExecutionRefused(
					aidash_domain::federation::execution::Refusal::CatalogApproval,
				))
			}
			Err(other) => Err(other),
		};
	}
	authorized.map_err(|error| match error {
		Error::ForbiddenBecause(_) => {
			Error::RemoteExecutionRefused(aidash_domain::federation::execution::Refusal::Policy)
		}
		other => other,
	})?;
	let mut definitions = BTreeMap::new();
	let entry = definition(
		access,
		&input.agent,
		"agent",
		"agent.execute",
		&[],
		pinned.map(|p| &p.agent),
		&mut definitions,
	)
	.await?;
	if pinned.is_none() && !access.active_installation(&entry).await? {
		return Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::InstallationInactive,
		));
	}
	access.pinned_installation(&entry).await?;
	if !input.requirements.matches(&entry) {
		return Err(Error::Invalid(
			"executor does not satisfy task requirements".into(),
		));
	}
	let selected = if let Some(pinned) = pinned {
		pinned.task_model.clone()
	} else if input.agent.id == aidash_domain::tool::conductor::ID {
		let model = access
			.conductor_model()
			.await?
			.ok_or(Error::RemoteExecutionRefused(Refusal::Policy))?;
		if input.task_model.as_ref().is_some_and(|m| m != &model) {
			return Err(Error::RemoteExecutionRefused(Refusal::DefinitionChanged));
		}
		Some(model)
	} else {
		input.task_model.clone()
	};
	let snapshot = if let Some(pinned) = pinned {
		pinned.binding_snapshot.validate()?;
		pinned.binding_snapshot.clone()
	} else {
		match access.bindings(&entry, selected.as_ref()).await {
			Ok(snapshot) => snapshot,
			Err(Error::RemoteExecutionRefused(Refusal::ReceiverRefused(reason))) => {
				return Err(record_binding_refusal(access, &resource, reason).await?);
			}
			Err(
				error @ (Error::Invalid(_)
				| Error::Conflict(_)
				| Error::Domain(
					aidash_domain::Error::Invalid(_) | aidash_domain::Error::Conflict(_),
				)
				| Error::Json(_)),
			) => {
				tracing::warn!(%error, "remote Agent configuration refused");
				return Err(record_binding_refusal(
					access,
					&resource,
					ReceiverRefusal::BindingInvalid,
				)
				.await?);
			}
			Err(error) => return Err(error),
		}
	};
	if !snapshot.remote
		|| snapshot.agent.registry_deployment != access.node_id()
		|| snapshot.agent.local() != input.agent
	{
		return Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::ExecutorMismatch,
		));
	}
	let pinned_agent = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
	aidash_domain::registry::execution_exposure(pinned_agent.exposure)
		.map_err(Error::ExposureRetired)?;
	aidash_domain::registry::execution_contract(
		pinned_agent.projection_version,
		pinned_agent.harness_contract,
	)
	.map_err(Error::ProjectionRetired)?;
	// A delegated agent's own dependencies are restricted to that agent.
	let delegated = snapshot.delegated_users()?;
	for pinned in &snapshot.definitions {
		if pinned.identity.registry_deployment != access.node_id() {
			return Err(Error::RemoteExecutionRefused(
				aidash_domain::federation::execution::Refusal::ExecutorMismatch,
			));
		}
		if pinned.identity.id == "aidash.capability_unload"
			&& pinned.identity.version == "1.0.0"
			&& aidash_domain::registry::bindings::is_retired_capability_unload_pinned(
				&pinned.definition,
				&pinned.digest,
			) {
			definitions.insert(
				(
					pinned.definition.id.clone(),
					pinned.definition.version.clone(),
				),
				Definition {
					entry: pinned.identity.local(),
					kind: pinned.definition.kind.clone(),
					digest: pinned.digest.clone(),
					metadata: pinned.definition.clone(),
				},
			);
			continue;
		}
		let action = match pinned.definition.kind.as_str() {
			"agent" => "agent.execute",
			"model" => "model.infer",
			"cluster" => "cluster.execute",
			"skill" => "skill.use",
			"tool"
				if snapshot.bindings.iter().any(|binding| {
					binding.identity == pinned.identity && binding.excluded_reason.is_none()
				}) =>
			{
				"tool.invoke"
			}
			_ => "registry.read",
		};
		let users = delegated
			.get(&pinned.identity)
			.map(|users| users.iter().map(|user| user.local()).collect::<Vec<_>>())
			.unwrap_or_default();
		let current = definition(
			access,
			&pinned.identity.local(),
			&pinned.definition.kind,
			action,
			&users,
			Some(&pinned.definition),
			&mut definitions,
		)
		.await?;
		access.pinned_installation(&current).await?;
		if digest(&serde_json::to_value(current)?) != pinned.digest {
			tracing::warn!(
				dependency = %pinned.identity.id,
				version = %pinned.identity.version,
				"pinned dependency digest changed on the receiving Node"
			);
			return Err(Error::RemoteExecutionRefused(
				aidash_domain::federation::execution::Refusal::DefinitionChanged,
			));
		}
	}
	if input.agent.id == aidash_domain::tool::conductor::ID && input.tool_request.is_none() {
		return Err(Error::RemoteExecutionRefused(Refusal::Policy));
	}
	if let Some(request) = &input.tool_request {
		let lists = access.federation_tool_lists(node).await?;
		let mut required = required_binding_tools(&snapshot)?;
		if input.agent.id == aidash_domain::tool::conductor::ID {
			if lists.is_none() {
				return Err(Error::RemoteExecutionRefused(Refusal::Policy));
			}
			required.extend(aidash_domain::tool::conductor::TEAM_TOOLS.iter().copied());
		}
		if let Some(tool) = required
			.iter()
			.find(|tool| snapshot.operation(tool).is_err())
		{
			tracing::warn!(%tool, "remote Agent lacks a required tool Binding");
			let error =
				record_binding_refusal(access, &resource, ReceiverRefusal::BindingInvalid).await?;
			return Err(if lists.is_none() {
				Error::RemoteExecutionRefused(Refusal::Policy)
			} else {
				error
			});
		}
		if let Some((allowance, block)) = lists
			&& let Some(reason) = missing_binding_tool(required, request, &allowance, &block)
		{
			return Err(record_binding_refusal(access, &resource, reason).await?);
		}
	}
	let source_subject = access.context()["source_subject"].clone();
	Ok(Inspection {
		task_model: selected,
		binding_snapshot: snapshot,
		generation,
		lineage: access.lineage().await?,
		node_id: access.receiver_address(),
		authority_digest: digest(
			&json!({"source_node":node,"source_subject":source_subject,"tenant":access.identity().tenant,"credential_id":access.identity().credential_id,"subjects":access.subjects()}),
		),
		agent: entry,
		definitions: definitions.into_values().collect(),
		semantic_memory: aidash_domain::semantic::remote::VERSION,
	})
}

async fn record_binding_refusal(
	access: &mut dyn PeerInspectionScope,
	resource: &aidash_domain::policy::Resource,
	reason: ReceiverRefusal,
) -> Result<Error> {
	tracing::warn!(receiver = %access.receiver_address(), ?reason, "remote Agent binding refused");
	access
		.record_binding_refusal(resource, reason.code())
		.await?;
	Ok(Error::RemoteExecutionRefused(Refusal::ReceiverRefused(
		reason,
	)))
}

fn required_binding_tools(snapshot: &BindingSnapshot) -> Result<BTreeSet<&str>> {
	let config = AgentConfig::from_snapshot(snapshot)?;
	let mut required: BTreeSet<_> = snapshot
		.bindings
		.iter()
		.filter(|binding| {
			binding.definition.kind == "tool"
				&& matches!(
					binding.origin,
					BindingOrigin::Required | BindingOrigin::SkillSupport
				)
		})
		.filter_map(|binding| binding.identity.id.strip_prefix("aidash."))
		.collect();
	if !config.reference_attachments.is_empty() {
		required.insert("file_read");
	}
	if config.core_capabilities.skills || !config.skills.is_empty() {
		required.extend(config.exposure_policy()?.skill_support_tools());
	}
	Ok(required)
}

/// Required bindings cannot enter a Run that cannot use them. Ordinary optional tools
/// stay candidates for a per-call ask. A Block is equivalent to absence from the Allowance.
fn missing_binding_tool(
	required: BTreeSet<&str>,
	request: &ToolList,
	allowance: &ToolList,
	block: &ToolList,
) -> Option<ReceiverRefusal> {
	for operation in required {
		if builtin_reach(operation).is_none_or(|reach| reach == ToolReach::Run) {
			continue;
		}
		let side = if !request.matches(operation) {
			ToolListSide::Home
		} else if !allowance.matches(operation) || block.matches(operation) {
			ToolListSide::Receiver
		} else {
			continue;
		};
		if let Some(tool) = PublicTool::new(operation) {
			return Some(ReceiverRefusal::RequiredToolNotListed { tool, side });
		}
	}
	None
}

pub async fn inspect(
	access: &mut dyn PeerInspectionScope,
	node: &str,
	input: &InspectInput,
) -> Result<Inspection> {
	inspect_in(access, node, input, None).await
}
pub async fn inspect_retained(
	access: &mut dyn PeerInspectionScope,
	node: &str,
	input: &InspectInput,
	pinned: &Inspection,
) -> Result<Inspection> {
	inspect_in(access, node, input, Some(pinned)).await
}

#[cfg(test)]
mod tests;
