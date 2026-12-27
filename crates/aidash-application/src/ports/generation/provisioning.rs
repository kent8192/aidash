//! Provisioning sessions own the original authority locks and transaction boundaries.
use crate::{Result, ports::generation::publication::GenerationPublication};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::{policy::Policy, requests::Request},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait GenerationActivationScope: GenerationPublication {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	fn now(&self) -> DateTime<Utc>;
	fn replace_subjects(&mut self, subjects: Vec<String>);
	async fn load(&mut self, tenant: &str, id: Uuid) -> Result<Request>;
	/// Visibility without the Read dependencies of the Task, which
	/// [`GenerationProvisioning::visible_shared`] has checked: this scope holds
	/// the policy row exclusively, where other Nodes cannot be asked (#751).
	async fn visible_row(&mut self, job: &Request) -> Result<bool>;
	async fn require_request(&mut self, job: &Request) -> Result<()>;
	async fn current_policy(&mut self, job: &Request) -> Result<Policy>;
	async fn pinned_policy(&mut self, job: &Request) -> Result<Value>;
	async fn catalog_entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	/// Makes the request `ACTIVE` in this same authority transaction, without
	/// its event.
	async fn activate(&mut self, job: &Request, actor: &str, reason: &str) -> Result<()>;
	async fn delegate(&mut self, task: Uuid, agent: &EntityRef) -> Result<()>;
	/// Sends the event of [`Self::activate`], after every lock of the delegation.
	async fn announce_active(&mut self, job: &Request) -> Result<()>;
}

#[async_trait]
pub trait GenerationTerminalScope: Send {
	async fn load(&mut self, tenant: &str, id: Uuid) -> Result<Request>;
	async fn run_phase(&mut self, job: &Request) -> Result<Option<String>>;
	/// Whether another chain of the root person who generated the agent still
	/// uses it: an unfinished Run of any of their Tasks, or a Duty of theirs
	/// that names it and has not stopped for good (#1012 decision 49).
	async fn in_use(&mut self, _job: &Request) -> Result<bool> {
		Ok(false)
	}
	/// Invoke the lifecycle use case while retaining the exclusive authority lock.
	async fn transition(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> Result<()>;
}

#[async_trait]
pub trait GenerationProvisionRead: Send {
	/// Keep the Visibility Epoch active throughout this bounded scan.
	async fn jobs(&mut self, outside: &mut crate::OutsideTx) -> Result<Vec<Request>>;
	fn notify(&self);
}

/// Work that borrows one [`GenerationTerminalScope`] and leaves the transaction with its scope.
pub type GenerationTerminalScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationTerminalScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// Work that borrows one [`GenerationActivationScope`] and leaves the transaction with its scope.
pub type GenerationActivationScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationActivationScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait GenerationProvisioning: Send + Sync {
	fn now(&self) -> DateTime<Utc>;
	async fn dispatch_remote(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	async fn reconcile_foreign(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Resume Subnode cleanup recorded by committed generation retirements.
	async fn reconcile_retirements(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	async fn begin_read(
		&self,
		outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn GenerationProvisionRead>>;
	/// Whether the job's requester may still see its Task, with the Task's Read
	/// dependencies checked under a shared lease. A Node that does not answer is
	/// `Error::NodeUnreachable`, not `false`.
	async fn visible_shared(&self, outside: &mut crate::OutsideTx, job: &Request) -> Result<bool>;
	fn with_activation<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		job: &'o Request,
		work: GenerationActivationScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// Acquire the exclusive authority lock before reloading the request.
	fn with_terminal<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		job: &'o Request,
		work: GenerationTerminalScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}
