//! Authorized local claim and delegation use the same atomic scope for HTTP and workers.
use crate::{Error, Result, ports::authorization::admission::ExecutionAdmissionSession};
use aidash_domain::{
	Task, TaskStatus,
	federation::Delegation,
	identity::execution::ExecutionGrant,
	qualified_agent,
	registry::{AgentConfig, EntityRef},
};
use uuid::Uuid;
pub async fn admit(
	scope: &mut dyn ExecutionAdmissionSession,
	task_id: Uuid,
	revision: Option<i64>,
	agent: &EntityRef,
	delegation: bool,
) -> Result<Task> {
	admit_pinned(scope, task_id, revision, agent, delegation)
		.await
		.map(|(task, _)| task)
}

async fn admit_pinned(
	scope: &mut dyn ExecutionAdmissionSession,
	task_id: Uuid,
	revision: Option<i64>,
	requested: &EntityRef,
	delegation: bool,
) -> Result<(Task, EntityRef)> {
	let task = scope.task(task_id).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::ThreadVisibilityDenied,
	))?;
	let agent = if requested.is_latest() {
		let thread = scope.thread(task.thread_id).await?;
		scope.set_context(thread.attributes.clone());
		let resource = scope.task_resource(&task).await?;
		scope.require(&resource, "task.read").await?;
		scope.require(&thread, "thread.read").await?;
		scope.thread_node(task.thread_id).await?;
		scope.latest_executor(requested).await?
	} else {
		requested.clone()
	};
	let agent = &agent;
	scope.subnode_admission(&task, agent).await?;
	let inherited = super::inherit(scope, task_id).await?;
	if agent.id == crate::registry::system::configurator::ID {
		let identity = scope.identity();
		if inherited == super::Inherited::Remote {
			return Err(Error::Invalid(
				"tenant_configurator_remote_grant_forbidden".into(),
			));
		}
		if scope.subjects() != [identity.subject.clone()]
			|| scope
				.dashboard_origin(identity.credential_id)
				.await?
				.is_none()
			|| !aidash_domain::identity::tenant_administration::configurator_administrator(
				scope.bundle(),
				&identity.subject,
				scope.node_id(),
			) {
			return Err(Error::Invalid(
				"tenant_configurator_administrator_required".into(),
			));
		}
	}
	let thread = scope.thread(task.thread_id).await?;
	scope.set_context(thread.attributes.clone());
	let task_resource = scope.task_resource(&task).await?;
	scope.require(&task_resource, "task.read").await?;
	scope.require(&thread, "thread.read").await?;
	if task.status != TaskStatus::Open {
		return Err(Error::Conflict("task is already assigned".into()));
	}
	if delegation {
		scope.require(&task_resource, "task.delegate").await?;
	}
	scope.require_live_agent(task_id, agent).await?;
	let node = scope.thread_node(task.thread_id).await?;
	let subject = qualified_agent(&node, &agent.id, &agent.version);
	super::require_agent(scope.bundle(), &subject)?;
	if agent.id == crate::registry::system::conductor::ID {
		let identity = scope.identity();
		if agent.version != crate::registry::system::conductor::VERSION
			|| task.parent_id.is_some()
			|| inherited != super::Inherited::None
			|| scope.subjects() != [identity.subject.clone()]
			|| thread.attributes["conducted"] != true
			|| thread.attributes["owner"].as_str() != Some(&identity.subject)
			|| scope
				.bundle()
				.subjects
				.get(&identity.subject)
				.is_none_or(|s| s.kind != aidash_domain::policy::SubjectKind::User)
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::PolicyDenied,
			));
		}
	} else {
		let mut subjects = scope.subjects().to_vec();
		subjects.push(subject.clone());
		scope.set_subjects(subjects);
	}
	scope.require(&thread, "thread.read").await?;
	let entry = scope.executable_entry(agent).await?;
	if !scope.active_installation(&entry).await? {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::CapabilityUnapproved,
		));
	}
	if entry.kind != "agent" {
		return Err(Error::Invalid("executor must be an agent".into()));
	}
	scope.check_pinned_installation(&entry).await?;
	scope.require(&task_resource, "task.execute").await?;
	let snapshot = scope.bindings(task.task_model.as_ref(), &entry).await?;
	let config = AgentConfig::from_snapshot(&snapshot)?;
	config.required_model()?;
	// The existing thread/tombstone lock precedes claim's event lock.
	let thread = scope.prepare_thread(&task, &config, &agent.id).await?;
	let claimed = scope
		.claim(
			&task,
			revision.unwrap_or(task.revision),
			&subject,
			&entry,
			&snapshot,
		)
		.await?;
	let run_id = scope.claimed_run(task.id).await?;
	let identity = scope.identity();
	let grant = ExecutionGrant {
		run_id,
		task_id: task.id,
		thread_id: task.thread_id,
		tenant: identity.tenant,
		credential_id: identity.credential_id,
		root_subject: identity.subject,
		subject_chain: scope.subjects().to_vec(),
	};
	scope.persist_grant(&grant).await?;
	scope
		.admit_plan_connections(&grant, &snapshot, inherited == super::Inherited::Remote)
		.await?;
	if let Some((identity_id, mapping_id)) = scope.dashboard_origin(grant.credential_id).await? {
		scope
			.persist_dashboard_origin(run_id, identity_id, mapping_id)
			.await?;
	}
	scope
		.admit_thread(&task, run_id, thread, &config, &agent.id)
		.await?;
	Ok((claimed, EntityRef::from(&entry)))
}
pub async fn delegate(
	scope: &mut dyn ExecutionAdmissionSession,
	task: Uuid,
	agent: &EntityRef,
) -> Result<Delegation> {
	let (admitted, exact) = admit_pinned(scope, task, None, agent, true).await?;
	let delegation = scope.local_delegation(task, &exact).await?;
	scope
		.delegation_event(admitted.thread_id, &delegation)
		.await?;
	Ok(delegation)
}
#[cfg(test)]
mod tests;
