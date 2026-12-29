//! Resuming a Run borrows one transaction through grant locking, mutation, audit and commit.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	RawRun, RunInspection,
	identity::execution::{ExecutionGrant, ExecutionPrincipal},
	policy::Resource,
	run_state::RunReadsBlock,
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait RunControlScope: Send {
	/// The Node this scope runs on, which decides whether a Run is local.
	fn node_id(&self) -> &str;
	fn identity(&self) -> ExecutionPrincipal;
	/// Whether the acting identity is a human user (`SubjectKind::User`), not an Agent or Service.
	fn is_human(&self) -> bool;
	fn set_context(&mut self, context: Value);
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn run(&mut self, id: Uuid) -> Result<Option<RawRun>>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn run_visible(&mut self, run: &RunInspection) -> Result<bool>;
	/// What the failed [`Self::run_visible`] found in the Run's reads, in terms
	/// this reader may see. `None` when the reader's own policy hides the Run.
	async fn run_reads_block(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>>;
	/// What the Run's own reads say against letting it go on, without asking whether this reader
	/// may read the Run. `None` when nothing stops it (#763).
	async fn run_reads_stop(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>>;
	/// The first definition the Run uses that it may no longer use (the Use Recheck), as
	/// this caller may see it. `None` for a Run of another Home. A Run whose Binding
	/// snapshot cannot be read is checked for its own Agent only, as its next boundary is.
	async fn use_block(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>>;
	/// Locks the grant of `id` if that Run acts for the caller, before the Thread, which ranks
	/// after it (ADR 0256). It decides nothing and finds nothing for anybody else.
	async fn hold_own_grant(&mut self, id: Uuid) -> Result<()>;
	/// The resume grant remains locked FOR UPDATE until the surrounding transaction finishes.
	/// A grant that [`Self::hold_own_grant`] did not lock is not waited for.
	async fn lock_execution_grant(&mut self, id: Uuid) -> Result<Option<ExecutionGrant>>;
	async fn update_credential(&mut self, id: Uuid, credential: Uuid) -> Result<()>;
	async fn resume_run(&mut self, id: Uuid) -> Result<RunInspection>;
	async fn recompact_run(&mut self, id: Uuid, pause_id: Uuid) -> Result<RunInspection>;
	/// Answer the call `id` is paused on as declined and let the Run go on, in this transaction.
	/// `Conflict` when the Run is no longer paused on that call.
	async fn decline_call(
		&mut self,
		id: Uuid,
		call: &str,
		rest_of_run: bool,
	) -> Result<RunInspection>;
}
/// Work that borrows one [`RunControlScope`] and leaves the transaction with its scope.
pub type RunControlScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn RunControlScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// Only a control that can adopt a credential prepares a fresh login binding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlPurpose {
	Inspect,
	MayRenew,
}

pub trait RunControlRepository: Send + Sync {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		purpose: ControlPurpose,
		work: RunControlScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	fn committed(&self, _run: &RunInspection) {}
	fn notify(&self);
}
