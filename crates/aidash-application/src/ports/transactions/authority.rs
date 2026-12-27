//! Control scopes retain the same policy, credential and visibility locks until the closure ends.
use crate::{Result, ports::transactions::TransactionAuthorityScope};
use aidash_domain::transactions::{
	CoordinatorTransition, Manifest,
	authority::{Binding, Origin, Preflight, Status},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use uuid::Uuid;

#[async_trait]
pub trait ControlScope: Send {
	fn authority(&mut self) -> &mut dyn TransactionAuthorityScope;
	fn audit(&mut self, enabled: bool);
	async fn gate(&mut self) -> Result<()>;
	async fn status(&mut self, id: Uuid) -> Result<Status>;
	async fn match_origin(&mut self, id: Uuid, origin: &Origin) -> Result<()>;
	async fn bind(&mut self, id: Uuid, binding: &Binding) -> Result<()>;
	async fn trusted(&mut self, node: &str) -> Result<()>;
	async fn insert_attempt(&mut self, id: Uuid, node: &str) -> Result<()>;
	async fn pending_attempt(&mut self, id: Uuid, node: &str) -> Result<bool>;
	/// Lock the transaction's row before the checks of a transition, which lock
	/// later rows.
	async fn hold(&mut self, id: Uuid) -> Result<()>;
	/// Continue submission writes on this exact transaction without releasing its authority locks.
	fn submission(&mut self) -> Result<&mut dyn SubmissionScope>;
}

#[async_trait]
pub trait SubmissionScope: Send {
	/// Store a new manifest sealed with `seed`; an existing one keeps its own.
	async fn submit(&mut self, manifest: &Manifest, seed: &str, origin: &Origin) -> Result<Status>;
	async fn bind(&mut self, id: Uuid, binding: &Binding) -> Result<()>;
	/// Arbitrate the immutable decision and its audit under this transaction's row lock.
	async fn transition(
		&mut self,
		id: Uuid,
		change: CoordinatorTransition,
		detail: &str,
	) -> Result<()>;
	async fn status(&mut self, id: Uuid) -> Result<Status>;
}

/// Whether the source is accepting new user work or serving an existing protocol step.
pub enum SourcePurpose {
	Submission,
	Protocol,
}

#[async_trait]
pub trait AuthorityRepository: Send + Sync {
	fn node_id(&self) -> &str;
	/// The Node an inbound request is for, once the transport admitted it.
	fn receiver(&self) -> Option<&str> {
		None
	}
	/// The Tenant that holds `node`, when `node` is a Node of this Deployment.
	async fn node_tenant(&self, node: &str) -> Result<Option<String>>;
	fn validate(&self, manifest: &Manifest) -> Result<()>;
	/// The seed that seals `manifest` (ADR 0151): the same for the same
	/// manifest, so a resubmission matches the preflights already sent.
	fn seed(&self, manifest: &Manifest) -> Result<String>;
	async fn origin(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Option<Origin>>;
	async fn binding(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Option<Binding>>;
	/// Run `work` inside a closure-scoped source authority transaction.
	async fn with_source(
		&self,
		origin: &Origin,
		purpose: SourcePurpose,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()>;
	/// Run `work` inside a closure-scoped mapped authority transaction.
	async fn with_mapped(
		&self,
		input: &Preflight,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()>;
	async fn remote_preflight(&self, node: &str, input: &Preflight) -> Result<()>;
	async fn remote_access(&self, node: &str, input: &Preflight) -> Result<()>;
	async fn remote_ticket(&self, node: &str, id: Uuid) -> Result<Preflight>;
	async fn fault(&self, id: Uuid, point: &str) -> Result<()>;
	fn wake(&self);
}
