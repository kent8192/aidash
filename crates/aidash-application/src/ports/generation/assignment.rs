//! Admission ports retain the caller's authority, policy lock and atomic reservation.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	Task,
	approval_rules::Settings,
	federation::Delegation,
	generation::{
		policy::{Allowances, Policy},
		requests::Request,
	},
	policy::{PolicyBundle, Resource},
	registry::{EntityRef, Entry, Search},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub struct Creation<'a> {
	pub id: Uuid,
	pub task: &'a Task,
	pub policy: &'a Policy,
	pub definition: &'a Entry,
	pub status: GenerationStatus,
	/// Typed provenance of an approval given in advance; never a human label.
	pub given_by: Option<aidash_domain::approval_rules::GivenBy>,
	pub reason: &'a str,
	pub depth: i32,
	pub lifetime_seconds: f64,
	/// The Home's request for a foreign generation; none for a local one.
	pub foreign_intent: Option<Value>,
}
#[async_trait]
pub trait GenerationCreationScope: Send {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	fn tenant(&self) -> &str;
	fn subject(&self) -> &str;
	fn subjects(&self) -> &[String];
	fn bundle(&self) -> &PolicyBundle;
	fn node_id(&self) -> &str;
	/// The address of the Node the Thread belongs to.
	async fn thread_node(&mut self, thread: Uuid) -> Result<aidash_domain::nodes::NodeAddress>;
	fn now(&self) -> DateTime<Utc>;
	fn request_id(&self) -> Uuid;
	async fn catalog_entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	async fn previous_depth(&mut self) -> Result<Option<i32>>;
	async fn active(&mut self, policy_id: &str) -> Result<i64>;
	async fn insert(&mut self, creation: &Creation<'_>) -> Result<Request>;
	async fn allocate(&mut self, policy: &Policy, allowances: &Allowances) -> Result<()>;
	async fn budget(&mut self, id: Uuid, allowances: &Allowances) -> Result<()>;
	async fn history(&mut self, id: Uuid, status: GenerationStatus, reason: &str) -> Result<()>;
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()>;
	async fn visible(&mut self, job: &Request) -> Result<bool>;
	/// The Approval Mode and Approval Rules of the person the chain starts at.
	/// `None` unless that person is an enabled User subject of this Tenant
	/// (ADR 0076).
	async fn approval_settings(&mut self) -> Result<Option<Settings>>;
	/// Whether the Tenant's policy allows `action` on the resource `kind` and
	/// `id`, with `attributes`, to the person the chain starts at, judged alone.
	async fn root_allows(
		&mut self,
		kind: &str,
		id: &str,
		attributes: Value,
		action: &str,
	) -> Result<bool>;
}
#[async_trait]
pub trait GenerationAssignmentScope: GenerationCreationScope {
	fn context(&mut self, value: Value);
	fn replace_subjects(&mut self, subjects: Vec<String>);
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn task(&mut self, id: Uuid) -> Result<Task>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn inherit_task_origin(&mut self, id: Uuid) -> Result<bool>;
	async fn task_resource(&mut self, task: &Task) -> Result<Resource>;
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool>;
	/// The policy as it is now, not held. Only [`Self::policy`] may be spent
	/// from.
	async fn read_policy(&mut self, id: &str) -> Result<Policy>;
	/// The policy, held exclusively until the transaction ends. A delegation
	/// locks rows that rank before it, so take it only once no Agent was found
	/// to delegate to (ADR 0256).
	async fn policy(&mut self, id: &str) -> Result<Policy>;
	async fn existing(&mut self, task_id: Uuid) -> Result<Option<Request>>;
	async fn existing_run(
		&mut self,
		task_id: Uuid,
	) -> Result<Option<(String, String, Vec<String>)>>;
	async fn catalog(&mut self, search: &Search) -> Result<Vec<Entry>>;
	async fn generated(&mut self, entry: &Entry) -> Result<bool>;
	/// Whether a generated `entry` is reused here: a live, local agent that a
	/// chain of this scope's root person generated (#1012 decision 49). Nothing
	/// is held yet, see [`Self::hold_reusable`].
	async fn reusable(&mut self, entry: &Entry) -> Result<bool>;
	/// [`Self::reusable`], checked again after the Task was delegated to the
	/// agent. The adapter share-locks its generation request until the
	/// transaction ends, so the agent is not retired while this assignment
	/// commits.
	async fn hold_reusable(&mut self, entry: &Entry) -> Result<bool>;
	async fn delegate(&mut self, task_id: Uuid, agent: &EntityRef) -> Result<Delegation>;
}
/// Work that borrows one [`GenerationAssignmentScope`] and leaves the transaction with its scope.
pub type GenerationAssignmentScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationAssignmentScope,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait GenerationAssignments: Send + Sync {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: GenerationAssignmentScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	fn notify(&self);
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn GenerationAssignments,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn GenerationAssignmentScope,
		Within<'s, 'o>,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("assignment scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("assignment scope slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}
