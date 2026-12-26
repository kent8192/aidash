//! Foreign Run disclosure rechecks viewer, mapped source and exact definitions.
use crate::{Error, Result, ports::federation::foreign_reads::ForeignRunReadScope};
use aidash_domain::{RunControl, RunMetadata, policy::SubjectKind, registry::rules::digest};
use serde_json::json;

pub async fn visible(scope: &mut dyn ForeignRunReadScope, run: &RunMetadata) -> Result<bool> {
	let Some(record) = scope.admission(run).await? else {
		return Ok(false);
	};
	let d = record.description;
	if d.source_node != run.home_node
		|| d.target_node != format!("{}/{}", scope.node(), run.node)
		|| d.task.id != run.task_id
		|| d.task.thread_id != run.thread_id
		|| d.inspection.agent.id != run.agent_id
		|| d.inspection.agent.version != run.agent_version
		|| d.expires_at <= scope.now()
	{
		return Ok(false);
	}
	// The admission's trusted source attributes, as every later check of the
	// same resources carries them; a policy conditioned on them must match here.
	let source = json!({
		"source_thread_id": d.task.thread_id,
		"source_task_id": d.task.id,
		"source_task_revision": d.task.revision,
	});
	let with_source = |mut attributes: serde_json::Value| {
		if let (Some(attributes), Some(source)) = (attributes.as_object_mut(), source.as_object()) {
			attributes.extend(source.clone());
		}
		attributes
	};
	let thread = scope.resource(
		"thread",
		&format!("{}/threads/{}", run.home_node, run.thread_id),
		with_source(json!({})),
	);
	let task = scope.resource(
		"task",
		&format!("{}/tasks/{}", run.home_node, run.task_id),
		with_source(json!({"created_by":d.task.created_by,"requirements":d.task.requirements})),
	);
	let memory = scope.resource(
		"memory",
		&run.agent_id,
		with_source(json!({
			"created_by":run.executor_subject(scope.node()),
			"version":run.agent_version,
		})),
	);
	if !scope.decide(&thread, "thread.read").await?
		|| !scope.decide(&task, "task.read").await?
		|| !scope
			.decide(
				&scope.resource("run", &run.id.to_string(), with_source(json!({}))),
				"run.read",
			)
			.await?
		|| !scope.decide(&memory, "memory.read").await?
	{
		return Ok(false);
	}
	if scope.mapped_credential(run, &d).await? != Some(record.credential_id) {
		return Ok(false);
	}
	let Some(root) = record.subjects.first() else {
		return Ok(false);
	};
	let mut snapshot = match scope.source_snapshot(record.credential_id, root).await {
		Ok(snapshot) => snapshot,
		Err(Error::Unauthorized | Error::ForbiddenBecause(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	};
	let terminal_statuses: &[&str] = match run.phase.as_str() {
		"COMPLETED" => &["COMPLETED"],
		"FAILED" => &["FAILED"],
		"CANCELLED" => &["STOPPED", "EXPIRED"],
		_ if run.control == RunControl::Cancelled => &["STOPPED", "EXPIRED"],
		_ => &[],
	};
	let historical = if !terminal_statuses.is_empty() && d.inspection.generation.is_some() {
		scope
			.retired_definition(run, &d, record.credential_id, terminal_statuses)
			.await?
	} else {
		None
	};
	if historical.is_some() {
		let executor = run.executor_subject(scope.node());
		let Some(subject) = snapshot.bundle.subjects.get_mut(&executor) else {
			return Ok(false);
		};
		if subject.kind != SubjectKind::Agent || record.subjects.last() != Some(&executor) {
			return Ok(false);
		}
		// The exact retirement fence allows historical disclosure while current
		// roles, denies and every delegator continue to govern this read only.
		subject.enabled = true;
	}
	let mut source = scope.source_authority(snapshot, record.subjects);
	if !source.decide(&thread, "thread.read").await?
		|| !source.decide(&task, "task.read").await?
		|| !source.decide(&task, "task.execute").await?
		|| (!d.semantic.disabled() && !source.decide(&thread, "semantic.use").await?)
	{
		return Ok(false);
	}
	for definition in &d.inspection.definitions {
		if definition.entry.id == "aidash.capability_unload"
			&& definition.entry.version == "1.0.0"
			&& definition.kind == "tool"
			&& aidash_domain::registry::bindings::is_retired_capability_unload_pinned(
				&definition.metadata,
				&definition.digest,
			) {
			continue;
		}
		let entry = if let Some(entry) = historical.as_ref().filter(|entry| {
			entry.id == definition.entry.id && entry.version == definition.entry.version
		}) {
			if !source
				.decide(&source.catalog_resource(entry), "registry.read")
				.await?
			{
				return Ok(false);
			}
			entry.clone()
		} else {
			let current = source
				.catalog_entry(&definition.entry, "registry.read")
				.await;
			match current {
				Ok(entry) => aidash_domain::registry::bindings::memory_defaults::as_pinned(
					entry,
					&definition.metadata,
				),
				Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
					return Ok(false);
				}
				Err(error) => return Err(error),
			}
		};
		let action = match entry.kind.as_str() {
			"agent" => "agent.execute",
			"model" => "model.infer",
			"tool" => "tool.invoke",
			"skill" => "skill.use",
			"cluster" => "cluster.execute",
			"bundle" | "memory" | "source" | "embedding" | "reranker" | "tokenizer"
			| "external_service" => "registry.read",
			_ => return Ok(false),
		};
		if digest(&serde_json::to_value(&entry)?) != definition.digest
			|| !source
				.decide(&source.catalog_resource(&entry), action)
				.await?
		{
			return Ok(false);
		}
	}
	Ok(true)
}

#[cfg(test)]
mod tests;
