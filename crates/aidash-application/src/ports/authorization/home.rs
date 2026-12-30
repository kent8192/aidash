//! Source authority scopes retain policy, credential, grant and task locks until audited completion.
use crate::Result;
use aidash_domain::{
	NewTask, Task,
	federation::execution::{
		Description, PrepareInput, Prepared,
		admission::Admission,
		home::{Grant, HomeBinding},
	},
	identity::execution::ExecutionPrincipal,
	policy::Resource,
	semantic::{
		Failure,
		remote::{
			Binding,
			status::{Provenance, Status},
		},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait HomeScope: Send {
	fn identity(&self) -> ExecutionPrincipal;
	/// Whether the acting identity is a human user (`SubjectKind::User`), not an Agent or Service.
	fn is_human(&self) -> bool;
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource;
	/// Wait for the Thread of Task `id` before a write reads the Task. Without it, a write that
	/// meets another one in the same Thread is refused instead of waiting. It says nothing about
	/// the Task, so it may run before the caller is authorized.
	async fn hold_task(&mut self, id: Uuid) -> Result<()>;
	async fn task_read(&mut self, id: Uuid) -> Result<Task>;
	/// Load the Task for control, locking it for mutation when requested.
	async fn control_task(&mut self, id: Uuid, lock: bool) -> Result<Option<Task>>;
	async fn task_resource(&mut self, task: &Task) -> Result<Resource>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn human_requests(
		&mut self,
		grant: Uuid,
		admission: Uuid,
	) -> Result<Vec<aidash_domain::HumanRequest>>;
	/// Close Home-owned requests once the matching remote Run has ended.
	async fn close_human_requests(&mut self, grant: Uuid, admission: Uuid) -> Result<()>;
	async fn answer_human(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		id: Uuid,
		response: Value,
	) -> Result<aidash_domain::HumanRequest>;
	async fn requester_grant(&mut self, task: Uuid, grant: Uuid) -> Result<Option<Grant>>;
	/// The grant of `task` named `grant`, whoever asked for it. The caller's right to use it is
	/// decided separately; this only finds it (#763).
	async fn task_grant(&mut self, task: Uuid, grant: Uuid) -> Result<Option<Grant>>;
	/// Whether the policy allows `action` on `resource`, without writing a denial.
	async fn may(&mut self, resource: &Resource, action: &str) -> Result<bool>;
	/// Record on the Task's Thread that a person declined a call of a remote Run.
	async fn call_declined(&mut self, thread: Uuid, event: Value) -> Result<()>;
	async fn binding(&mut self, grant: Uuid) -> Result<Option<HomeBinding>>;
	/// [`Self::binding`] for a caller that goes on to write what the binding keeps.
	async fn binding_for_update(&mut self, grant: Uuid) -> Result<Option<HomeBinding>>;
	async fn grants(&mut self, task: Uuid) -> Result<Vec<Grant>>;
	/// Grants of other requesters, considered only for a content-free decline offer.
	async fn holder_grants(&mut self, task: Uuid) -> Result<Vec<Grant>>;
	async fn delegation_grants(&mut self, task: &Task, node: &str) -> Result<Vec<Grant>>;
	async fn insert_binding(
		&mut self,
		grant: Uuid,
		task: Uuid,
		admission: &Admission,
		description: &Description,
	) -> Result<()>;
	async fn revoke(&mut self, grant: Uuid) -> Result<()>;
	async fn delivered_inputs(&mut self, task: Uuid, admission: Uuid) -> Result<Vec<String>>;
	async fn cancel_task(
		&mut self,
		task: Uuid,
		revision: i64,
		owner: &str,
		admission: Uuid,
		keys: &[String],
	) -> Result<Task>;
	async fn binding_revision(&mut self, grant: Uuid, revision: i64) -> Result<()>;
	/// Record that the receiving Node confirmed it started this execution.
	async fn mark_activated(&mut self, grant: Uuid) -> Result<()>;
	async fn resume_semantic(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		thread: Uuid,
		subject: &str,
	) -> Result<()>;
	async fn remote_semantic_sources(&mut self, grant: Uuid) -> Result<()>;
	async fn grant_output_visible(&mut self, grant: Uuid) -> Result<bool>;
	async fn receipt(&mut self, grant: Uuid) -> Result<Option<Value>>;
	async fn provenance(&mut self, value: Option<Value>) -> Result<Option<Provenance>>;
	async fn create_task(
		&mut self,
		thread: Uuid,
		input: &NewTask,
		subject: &str,
		key: &str,
	) -> Result<Task>;
}
/// What one scope of [`HomeRepository::with_scope`] does.
pub type HomeWork =
	Box<dyn for<'s> FnOnce(&'s mut dyn HomeScope) -> BoxFuture<'s, Result<()>> + Send + 'static>;
/// What one scope of [`HomeRepository::with_description`] does.
pub type HomeDescriptionWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn HomeScope, Description) -> BoxFuture<'s, Result<()>> + Send + 'o,
>;

#[async_trait]
pub trait HomeRepository: Send + Sync {
	/// The address of the Node Home sends its requests as: the Node the
	/// Thread belongs to.
	async fn node_address(&self, outside: &mut crate::OutsideTx, thread: Uuid) -> Result<String>;
	fn identity(&self) -> Option<ExecutionPrincipal>;
	/// Runs `work` inside a Home authority scope. Rejected effects retain
	/// durable denial audit behavior; cancellation drops the physical transaction.
	fn with_scope<'o>(&'o self, work: HomeWork) -> BoxFuture<'o, Result<()>>;
	/// Runs `work` inside a described grant lease scope.
	fn with_description<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		node: String,
		grant: Uuid,
		work: HomeDescriptionWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// Deserialize directly from bounded response bytes to preserve strict wire decoding.
	async fn request<T: DeserializeOwned + Send>(
		&self,
		outside: &mut crate::OutsideTx,
		thread: Uuid,
		node: &str,
		path: &str,
		input: &Value,
	) -> Result<T>;
	async fn prepare(
		&self,
		outside: &mut crate::OutsideTx,
		task: Uuid,
		input: PrepareInput,
	) -> Result<Prepared>;
	/// Like [`Self::prepare`], but `input.task_model` is an inherited fallback
	/// that yields to any model already recorded on the Task.
	async fn prepare_inherited(
		&self,
		outside: &mut crate::OutsideTx,
		task: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		self.prepare(outside, task, input).await
	}
	async fn semantic_status(
		&self,
		outside: &mut crate::OutsideTx,
		grant: Uuid,
		binding: &Binding,
		reason: Option<Failure>,
	) -> Result<Status>;
}
