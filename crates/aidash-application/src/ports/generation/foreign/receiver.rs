//! The execution peer prepares one foreign executor inside its mapped policy lease.
use crate::Result;
use aidash_domain::{
	generation::{
		intent::{Intent, guards::Authority},
		policy::{Policy, Spec},
		requests::{Assignment, Request},
	},
	policy::Resource,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait ForeignGenerationReceiverScope: Send {
	fn authority(&self) -> Authority;
	/// The receiving Node policy resource, distinct from its transport address.
	async fn node_resource(&mut self) -> Result<Resource>;
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn policy(&mut self, id: &str) -> Result<Policy>;
	/// Read the nonterminal Home/task request under the original update lock.
	async fn existing(&mut self, source: &str, task: Uuid) -> Result<Option<Request>>;
	async fn replayed(&mut self, source: &str, id: Uuid) -> Result<bool>;
	async fn create(&mut self, intent: &Intent, policy: Policy) -> Result<Assignment>;
	async fn publish(&mut self, job: &Request, spec: &Spec) -> Result<()>;
	/// Keep the conditional QUEUED update in the same transaction as publication.
	async fn mark_prepared(&mut self, id: Uuid) -> Result<()>;
}
/// What one scope of [`ForeignGenerationReceiver::with_scope`] does.
pub type ForeignGenerationReceiverWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn ForeignGenerationReceiverScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait ForeignGenerationReceiver: Send + Sync {
	fn node_id(&self) -> &str;
	fn now(&self) -> DateTime<Utc>;
	async fn describe(
		&self,
		outside: &mut crate::OutsideTx,
		source: &str,
		id: Uuid,
	) -> Result<Intent>;
	/// Run `work` under the mapped authority of `subject` of `source` at the
	/// receiving Node this repository was built for.
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		source: String,
		subject: String,
		work: ForeignGenerationReceiverWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}
