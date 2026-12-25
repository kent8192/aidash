//! Execution authority reads borrow the existing policy/credential transaction.
use crate::Result;
use aidash_domain::{
	identity::execution::{ExecutionGrant, ExecutionPrincipal, TaskOrigin},
	policy::Resource,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait ExecutionGrantRepository: Send + Sync {
	fn node_id(&self) -> &str;
	/// Every Run executes under a grant; a Run without one belongs to no Tenant
	/// and is refused (ADR 0043).
	async fn grant(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
	) -> Result<Option<ExecutionGrant>>;
	/// True only when the Run's stored context pins a direct External Agent seat (ADR 0252).
	async fn is_external_agent_seat(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: Uuid,
	) -> Result<bool> {
		Ok(false)
	}
}

#[async_trait]
pub trait ExecutionGrantSession: Send {
	fn identity(&self) -> ExecutionPrincipal;
	fn subjects(&self) -> &[String];
	fn set_subjects(&mut self, subjects: Vec<String>);
	fn select_worker(&mut self, run: Uuid, durable_audit: Option<bool>);
	/// Refresh policy and credential before locking the current grant.
	async fn refresh(&mut self, run: Uuid) -> Result<()>;
	/// Both grant reads hold SHARE locks; required reads preserve missing-row errors.
	async fn required_grant(&mut self, run: Uuid) -> Result<ExecutionGrant>;
	async fn optional_grant(&mut self, run: Uuid) -> Result<Option<ExecutionGrant>>;
	/// True only when the Run's stored context pins a direct External Agent seat (ADR 0252).
	async fn is_external_agent_seat(&mut self, _run: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn local_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>>;
	async fn remote_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>>;
	/// Whether a remote grant's output starts the task's local creation chain:
	/// a Run admitted on such an output created it, or created a task whose Run
	/// did. A chain too long to walk to its start also counts, so admission
	/// fails closed.
	async fn federated_origin(&mut self, task: Uuid) -> Result<bool>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	fn set_context(&mut self, context: Value);
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
}

pub mod admission;

pub mod visibility;

pub mod lease;
pub mod threads;

pub mod projection;

pub mod journals;

pub mod stream;

pub mod records;

pub mod bounded_reads;
pub mod state;

pub mod worker_tasks;

pub mod tools;

pub mod guard;

pub mod runs;

pub mod run_details;

pub mod inference;

pub mod resume;

pub mod worker_entry;

pub mod commands;

pub mod peer;

pub mod home;

pub mod source;

pub mod dashboard;

pub mod desktop;
