//! Durable execution bindings retain the admitted subject chain and credential fence.
use crate::{RunMetadata, entities::agent_subject};
use uuid::Uuid;

/// Authenticated authority metadata, never constructed by request deserialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPrincipal {
	pub tenant: String,
	pub subject: String,
	pub credential_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionGrant {
	pub run_id: Uuid,
	pub task_id: Uuid,
	pub thread_id: Uuid,
	pub tenant: String,
	pub credential_id: Uuid,
	pub root_subject: String,
	pub subject_chain: Vec<String>,
}
impl ExecutionGrant {
	fn agent_matches(&self, node: &str, run: &RunMetadata) -> bool {
		if run.agent_id == crate::tool::conductor::ID {
			return crate::tool::conductor::supports_version(&run.agent_version)
				&& self.run_id == run.id
				&& self.subject_chain.as_slice() == std::slice::from_ref(&self.root_subject);
		}
		self.subject_chain.first() == Some(&self.root_subject)
			&& self.subject_chain.last()
				== Some(&agent_subject(node, &run.agent_id, &run.agent_version))
	}
	fn external_chain_matches(&self) -> bool {
		self.subject_chain.first() == Some(&self.root_subject) && !self.subject_chain.is_empty()
	}
	pub fn matches_worker(&self, deployment: &str, run: &RunMetadata) -> bool {
		run.is_local(deployment)
			&& self.run_id == run.id
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.agent_matches(&run.home_node, run)
	}
	/// Worker grant match for a direct External Agent seat, which retains the
	/// delegating requester's chain without a synthetic internal Agent subject (ADR 0238).
	pub fn matches_external_worker(&self, deployment: &str, run: &RunMetadata) -> bool {
		run.is_local(deployment)
			&& self.run_id == run.id
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.external_chain_matches()
	}
	pub fn matches_inherited(&self, identity: &ExecutionPrincipal, run: &RunMetadata) -> bool {
		self.tenant == identity.tenant
			&& self.root_subject == identity.subject
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.agent_matches(&run.home_node, run)
	}
	/// Inherited grant match for a direct External Agent seat (ADR 0238).
	pub fn matches_external_inherited(
		&self,
		identity: &ExecutionPrincipal,
		run: &RunMetadata,
	) -> bool {
		self.tenant == identity.tenant
			&& self.root_subject == identity.subject
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.external_chain_matches()
	}
	pub fn matches_refreshed(
		&self,
		deployment: &str,
		identity: &ExecutionPrincipal,
		run: &RunMetadata,
	) -> bool {
		self.run_id == run.id
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.tenant == identity.tenant
			&& self.root_subject == identity.subject
			&& self.credential_id == identity.credential_id
			&& self.agent_matches(&format!("{deployment}/{}", run.node), run)
	}
	/// Refreshed grant match for a direct External Agent seat (ADR 0238).
	pub fn matches_external_refreshed(
		&self,
		identity: &ExecutionPrincipal,
		run: &RunMetadata,
	) -> bool {
		self.run_id == run.id
			&& self.task_id == run.task_id
			&& self.thread_id == run.thread_id
			&& self.tenant == identity.tenant
			&& self.root_subject == identity.subject
			&& self.credential_id == identity.credential_id
			&& self.external_chain_matches()
	}
	/// Credential rotation and chain changes force a retry at the authority boundary.
	pub fn same_source(&self, initial: &Self) -> bool {
		self.credential_id == initial.credential_id && self.subject_chain == initial.subject_chain
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOrigin {
	pub tenant: String,
	pub root_subject: String,
	pub subject_chain: Vec<String>,
}
impl TaskOrigin {
	pub fn compatible(&self, identity: &ExecutionPrincipal, current: &[String]) -> bool {
		self.tenant == identity.tenant
			&& self.root_subject == identity.subject
			&& (current.len() <= 1 || current == self.subject_chain)
	}
}
impl From<(String, String, Vec<String>)> for TaskOrigin {
	fn from((tenant, root_subject, subject_chain): (String, String, Vec<String>)) -> Self {
		Self {
			tenant,
			root_subject,
			subject_chain,
		}
	}
}

/// A task's original producer and authority remain immutable across retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedTaskOrigin {
	pub source_run_id: Uuid,
	pub authority: TaskOrigin,
}

#[cfg(test)]
mod tests;
