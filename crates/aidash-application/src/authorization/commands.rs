//! Durable replay precedes mutation ownership and terminal-state checks.
use crate::{Error, Result, ports::authorization::commands::RemoteCommandScope};
use aidash_domain::{
	Task, TaskStatus,
	federation::tool_lists::FederationToolRequest,
	identity::commands::{self, Metadata},
	policy::Resource,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub struct Prepared {
	pub task: Task,
	pub owner: String,
	pub metadata: Metadata,
	pub key: String,
	pub task_resource: Resource,
}
pub enum Admission {
	Replay(Value),
	Ready(Box<Prepared>),
}
pub struct Command<'a> {
	pub grant_id: Uuid,
	pub admission_id: Uuid,
	pub operation: &'a str,
	pub data: &'a Value,
	pub node: &'a str,
	pub agent: &'a str,
	pub version: &'a str,
	/// The Home's current Federation Tool Request for the receiving Node, with this grant's
	/// Run-only answers, as the Description rebuilt for this command carries it. `None` for a
	/// receiver of the Home's own Tenant, where no lists apply (ADR 0139).
	pub request: Option<&'a FederationToolRequest>,
}
pub async fn prepare(scope: &mut dyn RemoteCommandScope, input: Command<'_>) -> Result<Admission> {
	let bound = scope
		.binding(input.grant_id)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	if bound.admission_id != input.admission_id {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	if let Some(run) = input.data.get("run_id")
		&& *run != json!(input.admission_id)
	{
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let task = scope.task(bound.task_id).await?;
	let owner = aidash_domain::agent_subject(input.node, input.agent, input.version);
	let metadata = commands::prepare(input.operation, input.data)?;
	if let Some(tool) = commands::builtin(input.operation) {
		// A Home-forwarded tool runs here, so the Home holds its own key to it: a receiving Node
		// that skipped its gate is refused as for a tool that does not exist (ADR 0139).
		if commands::requested(input.operation) {
			crate::authorization::peer::tool_request::require_requested(input.request, tool)?;
		}
		scope.require_builtin(tool).await?;
	}
	if metadata.mutation {
		if let Some((old, result)) = scope
			.previous(input.grant_id, &metadata.request_key)
			.await?
		{
			if old != metadata.digest {
				return Err(Error::Conflict(
					"remote command key binds different input".into(),
				));
			}
			return Ok(Admission::Replay(result));
		}
		if task.owner.as_deref().is_some_and(|saved| saved != owner) {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if matches!(
			task.status,
			TaskStatus::Completed
				| TaskStatus::Failed
				| TaskStatus::Cancelled
				| TaskStatus::Abandoned
		) {
			return Err(Error::Conflict("remote task is terminal".into()));
		}
	}
	let key = format!("scoped:{}:{}", input.grant_id, metadata.request_key);
	let task_resource = scope.task_resource(&task).await?;
	Ok(Admission::Ready(Box::new(Prepared {
		task,
		owner,
		metadata,
		key,
		task_resource,
	})))
}
#[cfg(test)]
mod tests;

pub mod effects;
