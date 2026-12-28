//! A live policy/credential lease used by typed execution boundaries.
use super::{
	Authorization, Snapshot as PolicySnapshot,
	identity::SubjectIdentity,
	policy::{Decision, Effect, Evaluation, PolicyBundle, Resource},
};
use crate::apps::identity::models::{AuthorizationDecision, DecisionOwner, DecisionRow};
use crate::apps::identity::repositories::visibility::journals::RegistryReads;
use crate::database::native::{Opening, Pool, SavepointMark};
use crate::{Error, Result, store::Store};
use aidash_application::authorization::refusal_note;
use aidash_domain::tool::RefusalCheck;
use futures_util::future::BoxFuture;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use uuid::Uuid;

#[path = "access/auxiliary.rs"]
mod auxiliary;
pub(crate) use auxiliary::{StepHandle, audit_worker_step, before_effect as before_worker_effect};

#[path = "access/drive.rs"]
mod drive;

#[path = "access/pinned.rs"]
mod pinned;
pub(crate) use pinned::PinnedAuthority;

#[path = "visibility.rs"]
mod visibility;

pub(crate) fn subnode_thread_write(action: &str) -> bool {
	matches!(
		action,
		"thread.update"
			| "thread.share"
			| "task.create"
			| "task.update"
			| "task.claim"
			| "task.delegate"
			| "task.execute"
			| "task.complete"
			| "task.abandon"
			| "message.create"
			| "message.update"
			| "run.message"
			| "run.control"
			| "run.decline_call"
			| "file.write"
			| "file.delete"
			| "file.restore"
			| "file.receive"
			| "file.transfer"
			| "file.share"
			| "semantic.index.manage"
	)
}

/// Every input of one catalog admission decision: who decides, under which policy
/// revision and inherited fence, with which evaluation context and audit mode, for
/// which definition. A decision first made unaudited or with deferred audit is never
/// reused where it must be recorded durably.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CatalogAdmission {
	tenant: String,
	node: Option<aidash_domain::nodes::NodeName>,
	subject: String,
	revision: i64,
	inherited_lease: bool,
	audit: bool,
	durable_audit: bool,
	authority: String,
	id: String,
	version: String,
	action: String,
}

/// What makes two audit rows of one Access the same row.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RecordedKey {
	owner: Option<DecisionOwner>,
	coalesced: bool,
	subject: String,
	action: String,
	kind: String,
	id: String,
	revision: i64,
	allowed: bool,
}

impl RecordedKey {
	fn new(
		owner: Option<DecisionOwner>,
		coalesced: bool,
		input: &Evaluation,
		decision: &Decision,
	) -> Self {
		Self {
			owner,
			coalesced,
			subject: input.subject.clone(),
			action: input.action.clone(),
			kind: input.resource.kind.clone(),
			id: input.resource.id.clone(),
			revision: decision.revision,
			allowed: decision.allowed,
		}
	}
}

/// A repeated read hands over nothing a recorded row does not already say.
fn read_action(action: &str) -> bool {
	action.ends_with(".read") || action == "thread.events"
}

/// Membership facts for this transaction. Delivered inputs still need their
/// parent Threads and permissions checked under each reader's authority.
#[derive(Clone, Default)]
pub(super) struct RunThreads {
	pub(super) owned: Arc<BTreeSet<Uuid>>,
	pub(super) delivered: Arc<[Uuid]>,
}

type QueueStarts = Box<crate::authorization::execution::conductor::work_queues::PendingStarts>;

/// Tells rustc that a borrow of `'o` outlives `'a`, so a closure that is given
/// an `Access` for any `'a` can also use what it captured by reference.
pub(crate) type Within<'a, 'o> = PhantomData<&'a &'o ()>;

pub(crate) struct AccessTransaction {
	pub(crate) queue_starts: Option<QueueStarts>,
	transaction: crate::database::native::Transaction,
	/// Admissions proven on this physical transaction. Their distribution, catalog and
	/// policy locks last exactly as long, so the record ends with the transaction or
	/// with a savepoint rollback that may have released them (its lock epoch).
	admissions: std::collections::BTreeMap<CatalogAdmission, crate::registry::Entry>,
	admissions_epoch: u64,
	// Node deletion takes the policy lock exclusively. A successful check is
	// valid only while this transaction retains its policy lease.
	live_nodes: std::collections::BTreeSet<(String, String)>,
	live_nodes_epoch: u64,
	// One walk reaches the same Thread once per read. Its owner is held by the
	// share lock when `lock` was asked for, and neither fact changes for a live
	// row. Its Duty is read in the same statement but is not locked: a Duty
	// deleted while this transaction runs may still show here (#1008).
	thread_owners: std::collections::BTreeMap<
		(Uuid, bool),
		aidash_application::ports::authorization::threads::ThreadOwner,
	>,
	thread_nodes: std::collections::BTreeMap<Uuid, String>,
	threads_epoch: u64,
	subnode_threads: std::collections::BTreeMap<Uuid, RunThreads>,
	subnode_creators: std::collections::BTreeMap<Uuid, Option<Uuid>>,
}

impl AccessTransaction {
	fn new(transaction: crate::database::native::Transaction) -> Self {
		Self {
			transaction,
			queue_starts: None,
			admissions: Default::default(),
			admissions_epoch: 0,
			live_nodes: Default::default(),
			live_nodes_epoch: 0,
			thread_owners: Default::default(),
			thread_nodes: Default::default(),
			threads_epoch: 0,
			subnode_threads: Default::default(),
			subnode_creators: Default::default(),
		}
	}

	/// Independent evidence is a prerequisite of any effect on this transaction.
	async fn audit_dependency(&mut self, write: impl Future<Output = Result<()>>) -> Result<()> {
		self.transaction.require_audit(write).await
	}

	/// The distribution lock this physical transaction holds.
	pub(crate) fn distribution_hold(&self) -> crate::database::native::distribution::Hold {
		self.transaction.distribution().clone()
	}

	/// The native transaction, for a trait object that cannot use the wrapper's
	/// `Deref` coercion directly.
	pub(crate) fn native_mut(&mut self) -> &mut crate::database::native::Transaction {
		&mut self.transaction
	}

	#[cfg(test)]
	fn replace(
		&mut self,
		transaction: crate::database::native::Transaction,
	) -> crate::database::native::Transaction {
		self.queue_starts = None;
		self.admissions.clear();
		self.live_nodes.clear();
		self.forget_threads();
		std::mem::replace(&mut self.transaction, transaction)
	}

	fn into_transaction(self) -> (crate::database::native::Transaction, Option<QueueStarts>) {
		(self.transaction, self.queue_starts)
	}

	fn forget_threads(&mut self) {
		self.thread_owners.clear();
		self.thread_nodes.clear();
		self.subnode_threads.clear();
		self.subnode_creators.clear();
	}

	/// A savepoint rollback may have released the locks these facts rest on.
	fn current_threads(&mut self) {
		let epoch = self.transaction.lock_epoch();
		if epoch != self.threads_epoch {
			self.forget_threads();
			self.threads_epoch = epoch;
		}
	}

	pub(super) async fn run_threads(&mut self, tenant: &str, run: Uuid) -> Result<RunThreads> {
		self.current_threads();
		if let Some(threads) = self.subnode_threads.get(&run) {
			return Ok(threads.clone());
		}
		let rows = crate::apps::execution::models::subnodes::SubnodeRecord::threads_of_run(
			self.native_mut(),
			tenant,
			run,
		)
		.await?;
		let mut owned = BTreeSet::new();
		let mut delivered = Vec::new();
		for (id, input) in rows {
			if input {
				delivered.push(id);
			} else {
				owned.insert(id);
			}
		}
		let threads = RunThreads {
			owned: Arc::new(owned),
			delivered: delivered.into(),
		};
		self.subnode_threads.insert(run, threads.clone());
		Ok(threads)
	}

	/// A single Task Plan apply may create several Subnodes for the same Run.
	/// Only extend a complete index. A cold lookup must still load older rows.
	pub(crate) fn remember_subnode(&mut self, run: Uuid, thread: Uuid) {
		self.current_threads();
		if let Some(threads) = self.subnode_threads.get_mut(&run) {
			Arc::make_mut(&mut threads.owned).insert(thread);
		}
		self.subnode_creators.insert(thread, Some(run));
	}

	#[cfg(test)]
	pub(super) async fn subnode_creator(
		&mut self,
		tenant: &str,
		thread: Uuid,
	) -> Result<Option<Uuid>> {
		self.current_threads();
		if let Some(creator) = self.subnode_creators.get(&thread) {
			return Ok(*creator);
		}
		let creator = crate::apps::execution::models::subnodes::SubnodeRecord::creator_of_thread(
			self.native_mut(),
			tenant,
			thread,
		)
		.await?;
		self.subnode_creators.insert(thread, creator);
		Ok(creator)
	}

	pub(crate) fn thread_owner(
		&mut self,
		id: Uuid,
		lock: bool,
	) -> Option<aidash_application::ports::authorization::threads::ThreadOwner> {
		self.current_threads();
		self.thread_owners
			.get(&(id, lock))
			.or_else(|| {
				(!lock)
					.then(|| self.thread_owners.get(&(id, true)))
					.flatten()
			})
			.cloned()
	}

	pub(crate) fn remember_thread_owner(
		&mut self,
		id: Uuid,
		lock: bool,
		owner: &aidash_application::ports::authorization::threads::ThreadOwner,
	) {
		self.current_threads();
		self.thread_owners.insert((id, lock), owner.clone());
	}

	/// Forgets the owner held for a Thread whose owner this transaction just
	/// changed (#1011), so the next check reads the new one.
	pub(crate) fn forget_thread_owner(&mut self, id: Uuid) {
		self.thread_owners.remove(&(id, false));
		self.thread_owners.remove(&(id, true));
	}

	async fn require_live_node(&mut self, tenant: &str, node: &str) -> Result<()> {
		let epoch = self.transaction.lock_epoch();
		if epoch != self.live_nodes_epoch {
			self.live_nodes.clear();
			self.live_nodes_epoch = epoch;
		}
		let key = (tenant.to_owned(), node.to_owned());
		if !self.live_nodes.contains(&key) {
			crate::apps::identity::repositories::nodes::require_live(&mut **self, tenant, node)
				.await?;
			self.live_nodes.insert(key);
		}
		Ok(())
	}

	pub(crate) fn admitted(&self, admission: &CatalogAdmission) -> Option<crate::registry::Entry> {
		if self.transaction.lock_epoch() != self.admissions_epoch {
			return None;
		}
		self.admissions.get(admission).cloned()
	}

	pub(crate) fn admit(&mut self, admission: CatalogAdmission, entry: crate::registry::Entry) {
		let epoch = self.transaction.lock_epoch();
		if epoch != self.admissions_epoch {
			self.admissions.clear();
			self.admissions_epoch = epoch;
		}
		self.admissions.insert(admission, entry);
	}
}

/// Scoped transfer to an authority adapter. Dropping a cancelled lookup
/// also returns the executor, including any interrupted statement status.
pub(crate) struct BorrowedAccess<'a> {
	access: Option<Access>,
	finished: bool,
	owner: &'a mut crate::database::native::Transaction,
	audit_owner: Option<&'a mut Vec<(DecisionRow, SavepointMark)>>,
}

impl Deref for BorrowedAccess<'_> {
	type Target = Access;
	fn deref(&self) -> &Access {
		self.access
			.as_ref()
			.expect("borrowed access remains active until drop")
	}
}
impl DerefMut for BorrowedAccess<'_> {
	fn deref_mut(&mut self) -> &mut Access {
		self.access
			.as_mut()
			.expect("borrowed access remains active until drop")
	}
}
impl BorrowedAccess<'_> {
	/// Finish the loan only after its pending audit reaches the owner.
	pub(crate) async fn finish_borrow(mut self) -> Result<()> {
		let access = self
			.access
			.as_mut()
			.expect("borrowed access remains active until drop");
		if let Some(owner) = self.audit_owner.take() {
			// Keep the original subject, Run and savepoint mark. The owner
			// records denials even if it has to roll back a later delivery.
			owner.append(&mut access.pending_decisions);
		} else {
			access.flush_audit().await?;
		}
		self.finished = true;
		Ok(())
	}
}

impl Drop for BorrowedAccess<'_> {
	fn drop(&mut self) {
		if let Some(mut access) = self.access.take() {
			if !self.finished {
				// An interrupted reader cannot authorize any further work. Its
				// completed refusals still belong to the owner's failure audit.
				if let Some(owner) = self.audit_owner.take() {
					owner.extend(
						access
							.pending_decisions
							.drain(..)
							.filter(|(row, _)| !row.decision.allowed),
					);
				}
				let (mut lent, _starts) = access.tx.into_transaction();
				lent.cancel_borrow();
				self.owner.restore(lent);
			} else {
				let (lent, _starts) = access.tx.into_transaction();
				self.owner.restore(lent);
			}
		}
	}
}

impl Deref for AccessTransaction {
	type Target = crate::database::native::Transaction;

	fn deref(&self) -> &Self::Target {
		&self.transaction
	}
}

impl DerefMut for AccessTransaction {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.transaction
	}
}

/// Outcome of checking one row or Participant Read dependency against access
/// policy and silent-Node disclosure boundaries (ADR 0116 / ADR 0133).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RowVisibility {
	Visible,
	Hidden,
	Unconfirmed(String),
}

impl RowVisibility {
	// A refusal on either dependency hides the whole participant, including
	// any evidence that a different dependency could not be reached.
	pub(crate) fn and(&self, other: &Self) -> RowVisibility {
		use RowVisibility::*;
		match (self, other) {
			(Hidden, _) | (_, Hidden) => Hidden,
			(Unconfirmed(node), _) | (_, Unconfirmed(node)) => Unconfirmed(node.clone()),
			(Visible, Visible) => Visible,
		}
	}
}

/// Where an authority's silent-Node and denial counts stood when a call began
/// (see [`Access::call_mark`]).
#[derive(Clone, Copy, Default)]
pub(crate) struct CallMark {
	silent: u64,
	denials: u64,
}

/// What a refusal is read against: everything this authority has seen, or one call's.
#[derive(Clone, Copy)]
enum Scope {
	Authority,
	Call(CallMark),
}

pub(crate) struct Access {
	pub marketplace_audit: Option<serde_json::Value>,
	pub core_gc_complete: bool,
	pub(super) remote_read_cache: std::collections::BTreeMap<
		(Uuid, String),
		aidash_application::ports::federation::registry_reads::RemoteReads,
	>,
	/// Nodes that did not answer a check within this authority (#751). They
	/// are not asked again, and no negative verdict is kept while any is set.
	pub(super) unavailable_peers: std::collections::BTreeSet<String>,
	/// The Node the row being checked gave up on, if any (#770). A list loop
	/// clears it when a row starts and takes it when the row is not visible, so a
	/// refusal is never counted and a silent Node is, once per row.
	pub(crate) row_silence: Option<String>,
	/// Whether this authority serves a list, search or event read, which leaves
	/// a Node alone for a while after it did not answer (#770). A single read, a
	/// Read Recheck and an inference stream always ask.
	pub(crate) lists: bool,
	/// Whether a `require` of this authority has denied. Such a denial is a
	/// real refusal, so it is never reported as a Node that could not answer.
	pub(super) denied: bool,
	/// How often a check of this authority met a Node that did not answer, and the
	/// Node it met last. One authority serves several calls, so a call tells its own
	/// silence from an earlier call's by comparing these with a [`CallMark`].
	pub(super) silent_events: u64,
	pub(super) silent_last: Option<String>,
	/// How often a `require` of this authority has denied.
	pub(super) denial_events: u64,
	pub(super) checking_reads: aidash_application::authorization::visits::ReadVisits,
	pub(crate) read_verdicts: aidash_application::authorization::visits::ReadVerdicts,
	/// The first read that stopped a walk in this authority boundary.
	pub(crate) read_block:
		Option<aidash_application::authorization::visibility::provenance::ReadBlock>,
	/// Live Deployment gate for the ADR 0240 Conductor Request contract, shared
	/// with `Store` so `conductor_ask` exposure matches intake admission.
	pub(crate) conductor_requests: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// How this authority's reads reach other Nodes. A transaction lent to a
	/// disclosure check holds none, so its remote proofs are unavailable.
	pub(crate) wire: Option<crate::apps::federation::remote::services::wire::Wire>,
	pub(crate) node_id: String,
	/// The Node of the Thread or Run this authority serves, once known.
	/// Catalog Approvals are per Node; an Access with no Node yet uses the
	/// Tenant's default Node.
	pub(crate) node: Option<aidash_domain::nodes::NodeName>,
	/// The address of `node`, which Federation references name Nodes by.
	pub(crate) node_address: Option<String>,
	pub(crate) dependency_frontier: Option<Vec<super::peer::dependencies::Reference>>,
	/// Each open Run lends only its own Threads to the current walk.
	pub(crate) recheck_threads: Vec<Arc<BTreeSet<Uuid>>>,
	/// Threads confirmed non-conducted in this transaction so repeated checks
	/// skip re-locking `threads` after higher-ranked locks are held.
	plain_threads: BTreeSet<Uuid>,
	/// The checks answer what a page shows and no write follows, so they lock
	/// neither the Thread nor its Subnode.
	shown: bool,
	/// The check begins a claim, which holds the Subnode itself.
	claiming: bool,
	pub tx: AccessTransaction,
	pub identity: SubjectIdentity,
	pub snapshot: PolicySnapshot,
	pub subjects: Vec<String>,
	/// The subject an execution admission appended to the chain, which is the Agent a task is
	/// delegated to. Its refusals are named in the refusal note; the Run's own chain never is.
	pub(crate) delegated_subject: Option<String>,
	pub durable_audit: bool,
	pub audit: bool,
	pub context: Value,
	pub inherited_lease: bool,
	/// The lease this authority inherited has ended. The lease still confines the
	/// catalog, but its locks are gone, so this authority takes its own.
	lease_ended: bool,
	pub approved_catalog: std::collections::BTreeSet<(String, String)>,
	pub cached_runs: std::collections::BTreeMap<(Uuid, Uuid), bool>,
	pub cached_humans: std::collections::BTreeMap<Uuid, bool>,
	pending_decisions: Vec<(DecisionRow, SavepointMark)>,
	/// Whether what this authority decides is used only after its transaction
	/// ended. Its audit then waits for that end and never needs a second
	/// connection: it commits with the transaction, or alone after a rollback
	/// (ADR 0220, ADR 0234).
	audit_at_end: bool,
	/// Registry reads that wait for the end of an [`Self::audit_at_end`] authority.
	pending_reads: Vec<RegistryReads>,
	/// Rows this Access has queued or written, so a repeat adds none.
	recorded_decisions: std::collections::BTreeMap<RecordedKey, SavepointMark>,
	/// The Run a Continuation Check or the loop's Read Recheck is made for, while
	/// it is being made (`rechecking`). Every allow under it is a repeat of the same
	/// question (ADR 0116).
	pub(crate) recheck_owner: Option<DecisionOwner>,
	/// The Run or Remote Grant whose reads are being walked for this reader.
	pub(super) walk_root: Option<DecisionOwner>,
	pub(crate) read_lookups: read_lookups::ReadLookups,
	pub(crate) last_policy_explicit_deny: bool,
	pub(crate) decision_serial: u64,
	pub(super) pool: Pool,
	pub(crate) journal_cache: std::sync::Arc<crate::cache::JournalCache>,
	pub read_run: Option<Uuid>,
	/// The Run whose recorded reads the walk in progress is checking, if one is.
	pub(crate) walking_run: Option<Uuid>,
	pub read_grant: Option<Uuid>,
	pub(crate) grant_dependency_checks:
		Option<aidash_application::authorization::source::grants::DependencyChecks>,
	/// A batchable read loads its Working Area and records without excluding concurrent reads.
	pub shared_area: bool,
	/// A remote worker's Home Thread corpus digest, from the describe reply
	/// that refreshed this authority (#191). `None` for every other Access.
	pub(crate) home_corpus_digest: Option<String>,
	/// The tools the Home's Description requests, from the same reply. `None` when it carries
	/// none (the Home shares the receiver's Tenant) and for every other Access.
	pub(crate) home_tool_request:
		Option<aidash_domain::federation::tool_lists::FederationToolRequest>,
	pub(super) environment: Value,
}

/// How an authority is used, beyond whose it is. An operation that ends its
/// transaction around each provider call carries this to its next one: the
/// transport its policies are asked for, and the Run or Remote Grant whose
/// inputs limit its reads and whose journal records them (ADR 0116, ADR 0234).
#[derive(Clone)]
pub(crate) struct Posture {
	environment: Value,
	context: Value,
	pub(crate) lists: bool,
	pub(crate) durable_audit: bool,
	read_run: Option<Uuid>,
	read_grant: Option<Uuid>,
}

/// All identity-sensitive caches are isolated across selected-disclosure checks.
pub(crate) struct PublicationContext {
	identity: SubjectIdentity,
	inherited_lease: bool,
	subjects: Vec<String>,
	context: Value,
	environment: Value,
	read_run: Option<Uuid>,
	read_grant: Option<Uuid>,
	approved_catalog: std::collections::BTreeSet<(String, String)>,
	cached_runs: std::collections::BTreeMap<(Uuid, Uuid), bool>,
	cached_humans: std::collections::BTreeMap<Uuid, bool>,
	remote_read_cache: std::collections::BTreeMap<
		(Uuid, String),
		aidash_application::ports::federation::registry_reads::RemoteReads,
	>,
	/// The reader's silent Nodes and its own denial (#751): a mark made under
	/// the publisher's identity must never name a Node to the reader.
	unavailable_peers: std::collections::BTreeSet<String>,
	row_silence: Option<String>,
	denied: bool,
	silent_events: u64,
	silent_last: Option<String>,
	denial_events: u64,
	checking_reads: aidash_application::authorization::visits::ReadVisits,
	read_verdicts: aidash_application::authorization::visits::ReadVerdicts,
	read_block: Option<aidash_application::authorization::visibility::provenance::ReadBlock>,
	dependency_frontier: Option<Vec<super::peer::dependencies::Reference>>,
	recheck_owner: Option<DecisionOwner>,
	walk_root: Option<DecisionOwner>,
	read_lookups: read_lookups::ReadLookups,
}

/// Drop restores identity even when a caller cancels a publication check.
pub(crate) struct PublicationView<'a> {
	access: &'a mut Access,
	old: Option<PublicationContext>,
}
impl Deref for PublicationView<'_> {
	type Target = Access;
	fn deref(&self) -> &Access {
		self.access
	}
}
impl DerefMut for PublicationView<'_> {
	fn deref_mut(&mut self) -> &mut Access {
		self.access
	}
}
impl Drop for PublicationView<'_> {
	fn drop(&mut self) {
		if let Some(old) = self.old.take() {
			self.access.leave_publisher(old);
		}
	}
}

/// An Access while it makes the Continuation Check or the Read Recheck of one Run
/// (ADR 0116). Every allow made through it repeats the same question. Dropping it
/// ends that, on every path, so what the Access is asked afterwards is recorded as
/// it is today.
pub(crate) struct Rechecking<'a> {
	access: &'a mut Access,
	previous: Option<DecisionOwner>,
}
impl Deref for Rechecking<'_> {
	type Target = Access;
	fn deref(&self) -> &Access {
		self.access
	}
}
impl DerefMut for Rechecking<'_> {
	fn deref_mut(&mut self) -> &mut Access {
		self.access
	}
}
impl Drop for Rechecking<'_> {
	fn drop(&mut self) {
		self.access.recheck_owner = self.previous.take();
	}
}

/// When a new authority transaction proves its identity.
pub(crate) enum Proof {
	/// Lock the policy, the credential and the session as it opens.
	Now { exclusive: bool },
	/// The same locks for an authority taken again, whose identity may hold no
	/// credential ([`SubjectIdentity::lock_saved`]).
	Saved,
	/// Leave every lock to [`Access::refresh_execution`], which follows at once.
	AtRefresh(Uuid),
}

impl Access {
	/// Refuses every Subject but a User, for what only a person may do.
	pub(crate) fn require_user(&self) -> Result<()> {
		if self
			.snapshot
			.bundle
			.subjects
			.get(&self.identity.subject)
			.is_none_or(|subject| subject.kind != aidash_domain::policy::SubjectKind::User)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		Ok(())
	}

	/// Check `run` as its Continuation Check or Read Recheck until the guard drops.
	pub(crate) fn rechecking(&mut self, run: Uuid) -> Rechecking<'_> {
		let previous = self.recheck_owner.replace(DecisionOwner::Run(run));
		Rechecking {
			access: self,
			previous,
		}
	}

	/// A producer's private discovery only rechecks under its own Run authority.
	pub(crate) fn checks_own_discovery(&self, run: Uuid) -> bool {
		self.discovery_reader() == Some(DecisionOwner::Run(run))
	}

	fn discovery_reader(&self) -> Option<DecisionOwner> {
		self.recheck_owner
			.or_else(|| self.read_run.map(DecisionOwner::Run))
	}

	/// The scope of every transaction this authority opens: its subject's Tenant.
	pub(crate) fn tenancy(&self) -> Result<aidash_application::tenancy::TenancyScope> {
		self.identity.tenancy()
	}

	/// Native ports may update transport facts only after completing current authority checks.
	pub(crate) fn environment_mut(&mut self) -> &mut Value {
		&mut self.environment
	}

	/// Read membership uses a durable commit separate from the live authority lease.
	pub(crate) async fn commit_read_membership(
		&mut self,
		write: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> Result<()>,
	) -> Result<()> {
		let scope = self.tenancy()?;
		let pool = &self.pool;
		self.tx
			.native_mut()
			.require_audit(async {
				let mut journal = pool.begin_audit(&scope).await?;
				crate::database::native::borrowed(write(&mut journal)).await?;
				journal.commit().await
			})
			.await
	}

	/// Use this authority only for a transaction that ends before its answer is
	/// used; see [`Self::audit_at_end`].
	pub(in crate::apps::identity) fn defer_audit(&mut self) {
		self.audit_at_end = true;
	}

	/// Record the registry entries a Run read, before anyone can use them.
	pub(crate) async fn record_registry_reads(&mut self, reads: RegistryReads) -> Result<()> {
		if self.audit_at_end {
			self.pending_reads.push(reads);
			return Ok(());
		}
		self.commit_read_membership(async |tx| reads.write(tx).await)
			.await
	}

	// The same compound operation can narrow its subject chain or change the
	// thread context. Never reuse a read decision from its earlier authority.
	pub(crate) fn authority_context(&self) -> String {
		crate::registry::digest(
			&json!({"subjects":self.subjects,"context":self.context,"environment":self.environment,
			"tenant":self.identity.tenant, "subject":self.identity.subject, "revision":self.snapshot.revision,
			"epoch":self.tx.transaction.lock_epoch(),
			"discovery_reader":self.discovery_reader().and_then(|owner| match owner {
				DecisionOwner::Run(run) => Some(run),
				DecisionOwner::RemoteGrant(_) => None,
			})}),
		)
	}
	pub(crate) fn catalog_admission(
		&self,
		reference: &crate::registry::EntityRef,
		action: &str,
	) -> CatalogAdmission {
		CatalogAdmission {
			tenant: self.identity.tenant.clone(),
			node: self.node.clone(),
			subject: self.identity.subject.clone(),
			revision: self.snapshot.revision,
			inherited_lease: self.inherited_lease,
			audit: self.audit,
			durable_audit: self.durable_audit,
			authority: self.authority_context(),
			id: reference.id.clone(),
			version: reference.version.clone(),
			action: action.into(),
		}
	}
	/// Open an `Access` transaction under `outside`, returning `Ok(None)` when
	/// opening fails without an unconfirmed physical disposal (ADR 0234).
	pub(crate) async fn scoped_if_available<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<Option<T>> {
		Self::scoped_with_setup(
			outside,
			async |opening| match Self::open_with_lock(&opening, store, identity, false).await {
				Ok(access) => Ok(Some(access)),
				Err(error) if crate::database::native::is_unconfirmed_disposal(&error) => {
					Err(error)
				}
				Err(_) => Ok(None),
			},
			work,
		)
		.await
	}

	/// Open an `Access` transaction under `outside`, run `work`, commit on `Ok`
	/// or roll back (preserving durable denials) on `Err`, and confirm physical
	/// transaction disposal before running any post-commit hooks on `outside`
	/// (ADR 0234).
	pub async fn scoped<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_setup(
			outside,
			async |opening| {
				Ok(Some(
					Self::open_with_lock(&opening, store, identity, false).await?,
				))
			},
			work,
		)
		.await
		.map(|value| value.expect("ordinary Access::scoped always opens"))
	}

	/// [`Self::scoped`] for the saved identity of a Run, which holds no
	/// credential when another Node of the same Tenant handed the Run over
	/// (#2744). `work` must check the Run: the identity alone proves only that
	/// its subject is still live.
	pub(crate) async fn scoped_saved<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_setup(
			outside,
			async |opening| Ok(Some(Self::open_saved(&opening, store, identity).await?)),
			work,
		)
		.await
		.map(|value| value.expect("saved Access::scoped always opens"))
	}

	/// Boxed `Send` counterpart of [`Self::scoped_saved`].
	pub(crate) fn scoped_boxed_saved<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let store = store.clone();
		let identity = identity.clone();
		let setup = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				Self::open_saved(&opening, &store, &identity)
					.await
					.map(Some)
			})
		};
		let scoped = Self::scoped_boxed(outside, setup, work);
		Box::pin(async move {
			scoped
				.await
				.map(|value| value.expect("saved Access::scoped_boxed always opens"))
		})
	}

	/// Open an ordinary or exclusive `Access` transaction under `outside` (ADR 0234).
	pub(crate) async fn scoped_exclusive_mode<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		exclusive: bool,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_setup(
			outside,
			async |opening| {
				Ok(Some(
					Self::open_with_lock(&opening, store, identity, exclusive).await?,
				))
			},
			work,
		)
		.await
		.map(|value| value.expect("mode Access::scoped always opens"))
	}

	/// Open an Authority Change `Access` transaction under `outside` (ADR 0121, ADR 0234).
	pub(crate) async fn scoped_change<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		actions: &[&str],
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		let read = Self::policy_before_change(outside, store, identity).await?;
		Self::scoped_with_setup(
			outside,
			async |opening| {
				Self::open_change(&opening, store, identity, actions, &read)
					.await
					.map(Some)
			},
			work,
		)
		.await
		.map(|value| value.expect("change Access::scoped always opens"))
	}

	/// Open a credential-less Tenant subject `Access` transaction under `outside` (ADR 0064, ADR 0234).
	pub(crate) async fn scoped_subject<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		tenant: &str,
		subject: &str,
		exclusive: bool,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_setup(
			outside,
			async |opening| {
				Ok(Some(
					Self::open_subject(&opening, store, tenant, subject, exclusive).await?,
				))
			},
			work,
		)
		.await
		.map(|value| value.expect("subject Access::scoped always opens"))
	}

	/// Open a read-only recovery-proof `Access` transaction under `outside` (ADR 0234).
	pub(crate) async fn scoped_proof<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_setup(
			outside,
			async |opening| Ok(Some(Self::open_proof(&opening, store, identity).await?)),
			work,
		)
		.await
		.map(|value| value.expect("proof Access::scoped always opens"))
	}

	/// Open an `Access` transaction (ordinary or recovery-proof) under `outside`
	/// with a boxed `Send` future whose borrow ends at the closure boundary (ADR 0234).
	pub(crate) fn scoped_boxed_mode<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		proof: bool,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup_store = store.clone();
		let setup_identity = identity.clone();
		let operation = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				let opened = if proof {
					Self::open_proof(&opening, &setup_store, &setup_identity).await
				} else {
					Self::open_with_lock(&opening, &setup_store, &setup_identity, false).await
				};
				let mut access = match opened {
					Ok(access) => access,
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access, PhantomData).await;
				access.settle(outcome).await
			})
		};
		Box::pin(async move {
			let (value, starts) = crate::database::native::with_disposal_fence(
				outside,
				if proof {
					"Access::scoped_proof"
				} else {
					"Access::scoped"
				},
				operation,
			)
			.await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value.expect("mode Access::scoped_boxed_mode always opens"))
		})
	}

	/// Open an `Access` transaction (ordinary or exclusive) under `outside`
	/// with a boxed `Send` future whose borrow ends at the closure boundary (ADR 0234).
	pub(crate) fn scoped_boxed_exclusive<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		exclusive: bool,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup_store = store.clone();
		let setup_identity = identity.clone();
		let operation = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				let mut access =
					match Self::open_with_lock(&opening, &setup_store, &setup_identity, exclusive)
						.await
					{
						Ok(access) => access,
						Err(error) => {
							let disposed =
								!crate::database::native::is_unconfirmed_disposal(&error);
							return (Err(error), disposed);
						}
					};
				let outcome = work(&mut access, PhantomData).await;
				access.settle(outcome).await
			})
		};
		Box::pin(async move {
			let (value, starts) = crate::database::native::with_disposal_fence(
				outside,
				if exclusive {
					"Access::scoped_exclusive"
				} else {
					"Access::scoped"
				},
				operation,
			)
			.await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value.expect("Access::scoped_boxed_exclusive always opens"))
		})
	}

	/// Open a credential-less Tenant subject `Access` transaction under `outside`
	/// with a boxed `Send` future whose borrow ends at the closure boundary (ADR 0064, ADR 0234).
	pub(crate) fn scoped_boxed_subject<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		tenant: &str,
		subject: &str,
		exclusive: bool,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup_store = store.clone();
		let setup_tenant = tenant.to_owned();
		let setup_subject = subject.to_owned();
		let operation = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				let mut access = match Self::open_subject(
					&opening,
					&setup_store,
					&setup_tenant,
					&setup_subject,
					exclusive,
				)
				.await
				{
					Ok(access) => access,
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access, PhantomData).await;
				access.settle(outcome).await
			})
		};
		Box::pin(async move {
			let (value, starts) = crate::database::native::with_disposal_fence(
				outside,
				"Access::scoped_subject",
				operation,
			)
			.await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value.expect("Access::scoped_boxed_subject always opens"))
		})
	}

	/// Open an ordinary or exclusive `Access` transaction on a peer's mapped
	/// credential under an already-held outer `Access` lease (ADR 0234 Under-lease).
	pub(crate) async fn scoped_on_under_lease<T>(
		lease: &mut Self,
		store: &Store,
		identity: &SubjectIdentity,
		exclusive: bool,
		work: impl for<'a, 'b> AsyncFnOnce(&'a mut Self, &'b mut Self) -> Result<T>,
	) -> Result<T> {
		lease.tx.ensure_usable()?;
		let mut tx = store.pool.begin_under_lease(&identity.tenancy()?).await?;
		tx.origins = lease.tx.origins.clone();
		tx.inherit_distribution(lease.tx.distribution_hold());
		let snapshot = match identity.lock_with_mode(&mut tx, exclusive).await {
			Ok(snapshot) => snapshot,
			Err(error) => return Err(tx.abandon(error).await),
		};
		let mut access = Self::from_transaction(
			tx,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, exclusive)),
			identity,
			snapshot,
		);
		let outcome = work(lease, &mut access).await;
		access.finish(outcome).await
	}

	/// Open a credential-less Tenant subject `Access` transaction under an
	/// already-held outer `Access` lease (ADR 0064, ADR 0234 Under-lease).
	pub(crate) async fn scoped_subject_under_lease<T>(
		lease: &mut Self,
		store: &Store,
		tenant: &str,
		subject: &str,
		exclusive: bool,
		work: impl for<'a, 'b> AsyncFnOnce(&'a mut Self, &'b mut Self) -> Result<T>,
	) -> Result<T> {
		lease.tx.ensure_usable()?;
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: Uuid::nil(),
			tenant: tenant.into(),
			subject: subject.into(),
		};
		let mut tx = store.pool.begin_under_lease(&identity.tenancy()?).await?;
		tx.origins = lease.tx.origins.clone();
		tx.inherit_distribution(lease.tx.distribution_hold());
		let snapshot = match Authorization::load_with_mode(&mut tx, tenant, exclusive).await {
			Ok(snapshot) => snapshot,
			Err(error) => return Err(tx.abandon(error).await),
		};
		if let Err(error) =
			super::identity::require_live_subject(&mut *tx, &snapshot, subject).await
		{
			return Err(tx.abandon(error).await);
		}
		let mut access = Self::from_transaction(
			tx,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, exclusive)),
			&identity,
			snapshot,
		);
		let outcome = work(lease, &mut access).await;
		access.finish(outcome).await
	}

	/// Open an `Access` transaction (ordinary or Authority Change for `actions`)
	/// under `outside` with a boxed `Send` future whose borrow ends at the closure
	/// boundary (ADR 0234).
	pub(crate) fn scoped_boxed_change<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		actions: Option<&[&str]>,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup_store = store.clone();
		let setup_identity = identity.clone();
		let actions: Option<Vec<String>> =
			actions.map(|items| items.iter().map(|item| (*item).to_owned()).collect());
		let label = if actions.is_some() {
			"Access::scoped_change"
		} else {
			"Access::scoped"
		};
		Box::pin(async move {
			let change = match actions {
				Some(actions) => Some((
					actions,
					Self::policy_before_change(outside, &setup_store, &setup_identity).await?,
				)),
				None => None,
			};
			let operation = move |opening: Opening| -> BoxFuture<'_, _> {
				Box::pin(async move {
					let opened = match &change {
						Some((actions, read)) => {
							let refs: Vec<&str> = actions.iter().map(String::as_str).collect();
							Self::open_change(&opening, &setup_store, &setup_identity, &refs, read)
								.await
						}
						None => {
							Self::open_with_lock(&opening, &setup_store, &setup_identity, false)
								.await
						}
					};
					let mut access = match opened {
						Ok(access) => access,
						Err(error) => {
							let disposed =
								!crate::database::native::is_unconfirmed_disposal(&error);
							return (Err(error), disposed);
						}
					};
					let outcome = work(&mut access, PhantomData).await;
					access.settle(outcome).await
				})
			};
			let (value, starts) =
				crate::database::native::with_disposal_fence(outside, label, operation).await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value.expect("Access::scoped_boxed_change always opens"))
		})
	}

	/// [`Self::scoped`] for a yes/no answer to one person's request: a `false`
	/// reached while a Node did not answer is that Node's silence, so it is
	/// `Error::NodeUnreachable` and not a refusal (#751).
	pub(crate) async fn scoped_deciding(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<bool>,
	) -> Result<bool> {
		let (value, starts) = crate::database::native::with_disposal_fence(
			outside,
			"Access::scoped_deciding",
			async |opening| {
				let mut access = match Self::open_with_lock(&opening, store, identity, false).await
				{
					Ok(access) => access,
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access).await;
				let silent = match (
					&outcome,
					access.named(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::PolicyDenied,
					)),
				) {
					(Ok(false), Error::NodeUnreachable { node, .. }) => Some(node),
					_ => None,
				};
				let (settled, disposed) = access.settle(outcome).await;
				let settled = match (settled, silent) {
					(Ok((Some(_), _)), Some(node)) => Err(Error::NodeUnreachable {
						node,
						after_effect: false,
					}),
					(other, _) => other,
				};
				(settled, disposed)
			},
		)
		.await?;
		if let Some(starts) = starts {
			starts.after_commit(outside).await;
		}
		Ok(value.expect("Access::scoped_deciding always opens"))
	}

	/// Variant of [`Self::scoped`] allowing a caller-supplied setup phase (for
	/// example `access_for_run` binding a worker grant or proof mode) while
	/// guaranteeing disposal and post-commit hook ordering on `outside`.
	pub(crate) async fn scoped_with_setup<T>(
		outside: &mut aidash_application::OutsideTx,
		setup: impl AsyncFnOnce(Opening) -> Result<Option<Self>>,
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> Result<T>,
	) -> Result<Option<T>> {
		let (value, starts) = crate::database::native::with_disposal_fence(
			outside,
			"Access::scoped",
			async |opening| {
				let mut access = match setup(opening).await {
					Ok(Some(access)) => access,
					Ok(None) => return (Ok((None, None)), true),
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access).await;
				access.settle(outcome).await
			},
		)
		.await?;
		if let Some(starts) = starts {
			starts.after_commit(outside).await;
		}
		Ok(value)
	}

	/// Open a transaction on `pool` under `scope`, let `prepare` build an
	/// [`Access`] (and an optional transaction whose locks are held until
	/// `access.settle` completes), and run `work` inside the disposal fence.
	/// `work` learns whether such a transaction is held.
	pub(crate) async fn scoped_with_opened_tx<T>(
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		scope: &aidash_application::tenancy::TenancyScope,
		prepare: impl AsyncFnOnce(
			crate::database::native::Transaction,
		) -> Result<(Self, Option<crate::database::native::Transaction>)>,
		work: impl for<'a> AsyncFnOnce(&'a mut Self, bool) -> Result<T>,
	) -> Result<T> {
		let (settled, outside) = pool
			.begin_with(outside, scope)
			.await?
			.end(async |tx| {
				let (mut access, held) = match prepare(tx).await {
					Ok(pair) => pair,
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access, held.is_some()).await;
				let (settled, mut disposed) = access.settle(outcome).await;
				if let Some(held) = held
					&& let Err(error) = held.rollback().await
				{
					tracing::warn!(%error, "releasing a held authority failed");
					disposed = false;
				}
				(settled, disposed)
			})
			.await;
		let (value, starts) = settled?;
		if let Some(starts) = starts {
			starts.after_commit(outside).await;
		}
		Ok(value.expect("Access::scoped_with_opened_tx always opens"))
	}

	/// [`Self::scoped_with_setup`] for a caller whose own future must be
	/// `Send`. Both phases come boxed, so that proof ends at each of them and
	/// does not go through async closures nested over a borrowed `Access`.
	pub(crate) fn scoped_boxed<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		setup: impl FnOnce(Opening) -> BoxFuture<'o, Result<Option<Self>>> + Send + 'o,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<Option<T>>> {
		let operation = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				let mut access = match setup(opening).await {
					Ok(Some(access)) => access,
					Ok(None) => return (Ok((None, None)), true),
					Err(error) => {
						let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let outcome = work(&mut access, PhantomData).await;
				access.settle(outcome).await
			})
		};
		Box::pin(async move {
			let (value, starts) =
				crate::database::native::with_disposal_fence(outside, "Access::scoped", operation)
					.await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value)
		})
	}

	/// Open an ordinary `Access` transaction under `outside`, run `prepare`
	/// before `work`, and complete with `Send` futures (ADR 0234).
	pub(crate) async fn scoped_boxed_with<T: Send + 'static>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		prepare: impl for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, Result<()>> + Send + 'static,
		work: impl for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, Result<T>> + Send + 'static,
	) -> Result<T> {
		let setup_store = store.clone();
		let setup_identity = identity.clone();
		let setup = move |opening: Opening| -> BoxFuture<'_, _> {
			Box::pin(async move {
				let mut access =
					Self::open_with_lock(&opening, &setup_store, &setup_identity, false).await?;
				if let Err(error) = prepare(&mut access).await {
					return Err(access.abandon(error).await);
				}
				Ok(Some(access))
			})
		};
		Self::scoped_boxed(outside, setup, move |access, _within| work(access))
			.await
			.map(|value| value.expect("ordinary Access::scoped_boxed_with always opens"))
	}

	/// End a scoped transaction by its outcome. The queue starts it leaves run
	/// only after a commit whose disposal is confirmed.
	pub(in crate::apps::identity) async fn settle<T>(
		self,
		outcome: Result<T>,
	) -> (Result<(Option<T>, Option<QueueStarts>)>, bool) {
		let (tx, starts, finisher) = self.into_disposal();
		let starts = starts.filter(|_| outcome.is_ok());
		let (completed, disposed) = Self::complete_disposing(tx, finisher, outcome).await;
		let starts = starts.filter(|_| completed.is_ok() && disposed);
		(completed.map(|value| (Some(value), starts)), disposed)
	}

	pub(crate) async fn open(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
	) -> Result<Self> {
		Self::open_with_lock(opening, store, identity, false).await
	}
	/// [`Self::open`] for [`Self::scoped_saved`] and a step of such a Run.
	pub(in crate::apps::identity) async fn open_saved(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
	) -> Result<Self> {
		Self::open_on(
			opening,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, false)),
			identity,
			Proof::Saved,
		)
		.await
	}
	/// Revalidate saved authority for recovery without auditing or retiring live identities.
	/// The same policy, credential and session locks still delimit the proof.
	pub(crate) async fn open_proof(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
	) -> Result<Self> {
		Self::open_checked(opening, store, identity, None, true).await
	}

	/// Open with the authorities of `focus`, a Run and the root of its Card,
	/// checked in advance even when the Run has ended.
	pub(in crate::apps::identity) async fn open_checked(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
		focus: Option<(Uuid, Option<Uuid>)>,
		proof: bool,
	) -> Result<Self> {
		if proof {
			identity
				.check_binding_read_only_opening(opening, &store.pool)
				.await?;
		} else {
			identity.check_binding_opening(opening, &store.pool).await?;
		}
		let scope = identity.tenancy()?;
		let subject = &identity.subject;
		let checks = match focus {
			Some((run, card)) => {
				super::identity::OriginChecks::for_run(
					opening,
					&store.pool,
					&scope,
					subject,
					run,
					card,
				)
				.await?
			}
			None => {
				super::identity::OriginChecks::prepare(opening, &store.pool, &scope, subject)
					.await?
			}
		};
		let mut tx = store.pool.open(opening, &scope).await?;
		tx.origins = checks;
		let snapshot = match identity.lock_with_mode(&mut tx, false).await {
			Ok(snapshot) => snapshot,
			Err(error) => return Err(tx.abandon(error).await),
		};
		let mut access = Self::from_transaction(
			tx,
			&store.pool,
			store.deployment.as_str(),
			Some(crate::apps::federation::remote::services::wire::Wire::of_store(store)),
			identity,
			snapshot,
		);
		if proof {
			access.audit = false;
		}
		Ok(access)
	}

	/// A new transaction for `identity` that proves nothing yet: it holds no
	/// policy or credential lock, and its empty policy allows nothing.
	/// [`Self::refresh_execution`] takes the locks and loads the policy.
	pub(in crate::apps::identity) async fn open_unproven(
		opening: &Opening,
		store: &Store,
		run: Uuid,
		identity: &SubjectIdentity,
	) -> Result<Self> {
		Self::open_on(
			opening,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, false)),
			identity,
			Proof::AtRefresh(run),
		)
		.await
	}

	/// The policy an Authority Change reads before it opens its transaction, to
	/// choose the lock that [`Self::open_change`] takes.
	async fn policy_before_change(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
	) -> Result<PolicyBundle> {
		let snapshot = Authorization {
			pool: store.pool.clone(),
		}
		.snapshot(outside, &identity.tenant)
		.await?;
		Ok(snapshot.bundle)
	}

	/// The authority of an Authority Change that needs one of `actions`. A
	/// subject that the policy `read` before the lock allows none of them takes
	/// the ordinary lock: its check then refuses it, and the Tenant's work never
	/// waits for it (ADR 0121). A policy committed since can allow one of the
	/// actions after all, and a change that holds the policy only shared would
	/// replace it with no flag and no limit, so that is answered like a stale
	/// revision: send the change again.
	pub(crate) async fn open_change(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
		actions: &[&str],
		read: &PolicyBundle,
	) -> Result<Self> {
		let may_allow = |bundle: &PolicyBundle| {
			actions
				.iter()
				.any(|action| bundle.may_allow(&identity.subject, action))
		};
		let exclusive = may_allow(read);
		let access = Self::open_with_lock(opening, store, identity, exclusive).await?;
		if !exclusive && may_allow(&access.snapshot.bundle) {
			return Err(access
				.abandon(Error::Conflict("authorization revision changed".into()))
				.await);
		}
		Ok(access)
	}

	async fn open_with_lock(
		opening: &Opening,
		store: &Store,
		identity: &SubjectIdentity,
		exclusive: bool,
	) -> Result<Self> {
		Self::open_on(
			opening,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, exclusive)),
			identity,
			Proof::Now { exclusive },
		)
		.await
	}

	/// How an authority that holds `store` reaches other Nodes. One that holds
	/// the policy row exclusively reaches none: the peer's own shared lock on
	/// that row would wait for the lock its caller holds (#751).
	fn wire_for(
		store: &Store,
		exclusive: bool,
	) -> crate::apps::federation::remote::services::wire::Wire {
		use crate::apps::federation::remote::services::wire::Wire;
		if exclusive {
			Wire::without_peers(store)
		} else {
			Wire::of_store(store)
		}
	}

	/// The authority of a subject of the Tenant's own policy that holds no
	/// credential: a Node of the same Tenant acting for one of its subjects
	/// (ADR 0064). Its policy snapshot is locked like any authority's; code
	/// that needs a credential, such as a durable Run identity, fails closed on
	/// the nil credential.
	pub(crate) async fn open_subject(
		opening: &Opening,
		store: &Store,
		tenant: &str,
		subject: &str,
		exclusive: bool,
	) -> Result<Self> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: Uuid::nil(),
			tenant: tenant.into(),
			subject: subject.into(),
		};
		let scope = identity.tenancy()?;
		let checks =
			super::identity::OriginChecks::prepare(opening, &store.pool, &scope, &identity.subject)
				.await?;
		let mut tx = store.pool.open(opening, &scope).await?;
		tx.origins = checks;
		let snapshot = match Authorization::load_with_mode(&mut tx, tenant, exclusive).await {
			Ok(snapshot) => snapshot,
			Err(error) => return Err(tx.abandon(error).await),
		};
		if let Err(error) =
			super::identity::require_live_subject(&mut *tx, &snapshot, subject).await
		{
			return Err(tx.abandon(error).await);
		}
		Ok(Self::from_transaction(
			tx,
			&store.pool,
			store.deployment.as_str(),
			Some(Self::wire_for(store, exclusive)),
			&identity,
			snapshot,
		))
	}

	/// Revalidate another saved disclosure authority using existing pool capacity.
	pub(crate) fn open_on<'a>(
		opening: &'a Opening,
		pool: &'a Pool,
		node: &'a str,
		wire: Option<crate::apps::federation::remote::services::wire::Wire>,
		identity: &'a SubjectIdentity,
		proof: Proof,
	) -> BoxFuture<'a, Result<Self>> {
		Box::pin(async move {
			let scope = identity.tenancy()?;
			let subject = &identity.subject;
			let checks = match proof {
				Proof::Now { .. } | Proof::Saved => {
					identity.check_binding_opening(opening, pool).await?;
					super::identity::OriginChecks::prepare(opening, pool, &scope, subject).await?
				}
				Proof::AtRefresh(run) => {
					identity
						.check_binding_read_only_opening(opening, pool)
						.await?;
					super::identity::OriginChecks::for_worker(opening, pool, &scope, subject, run)
						.await?
				}
			};
			let mut tx = pool.open(opening, &scope).await?;
			tx.origins = checks;
			let snapshot = match proof {
				Proof::Now { exclusive } => match identity.lock_with_mode(&mut tx, exclusive).await
				{
					Ok(snapshot) => snapshot,
					Err(error) => return Err(tx.abandon(error).await),
				},
				Proof::Saved => match identity.lock_saved(&mut tx).await {
					Ok(snapshot) => snapshot,
					Err(error) => return Err(tx.abandon(error).await),
				},
				Proof::AtRefresh(_) => PolicySnapshot {
					revision: 0,
					bundle: PolicyBundle {
						evaluation_chain: None,
						tenant: identity.tenant.clone(),
						subjects: Default::default(),
						groups: Default::default(),
						roles: Default::default(),
						policies: vec![],
					},
				},
			};
			Ok(Self::from_transaction(
				tx, pool, node, wire, identity, snapshot,
			))
		})
	}

	pub(crate) fn from_transaction(
		tx: crate::database::native::Transaction,
		pool: &Pool,
		node: &str,
		wire: Option<crate::apps::federation::remote::services::wire::Wire>,
		identity: &SubjectIdentity,
		snapshot: PolicySnapshot,
	) -> Self {
		debug_assert!(
			tx.scope()
				.is_none_or(|scope| scope.tenant_name().map(|name| name.as_str())
					== Some(identity.tenant.as_str())),
			"an authority transaction is opened in its subject's Tenant scope"
		);
		Self {
			marketplace_audit: None,
			core_gc_complete: false,
			remote_read_cache: Default::default(),
			unavailable_peers: Default::default(),
			row_silence: None,
			lists: false,
			denied: false,
			silent_events: 0,
			silent_last: None,
			denial_events: 0,
			checking_reads: Default::default(),
			read_verdicts: Default::default(),
			read_block: None,
			conductor_requests: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
			walking_run: None,
			dependency_frontier: None,
			recheck_threads: Default::default(),
			plain_threads: Default::default(),
			shown: false,
			claiming: false,
			wire,
			node_id: node.to_owned(),
			node: None,
			node_address: None,
			tx: AccessTransaction::new(tx),
			identity: identity.clone(),
			snapshot,
			subjects: crate::apps::identity::services::configurator::current(identity)
				.map(|c| c.subjects())
				.unwrap_or_else(|| vec![identity.subject.clone()]),
			delegated_subject: None,
			durable_audit: false,
			audit_at_end: false,
			pending_reads: vec![],
			audit: true,
			context: json!({}),
			inherited_lease: false,
			lease_ended: false,
			approved_catalog: Default::default(),
			cached_runs: Default::default(),
			cached_humans: Default::default(),
			pending_decisions: vec![],
			recorded_decisions: Default::default(),
			recheck_owner: None,
			walk_root: None,
			read_lookups: Default::default(),
			last_policy_explicit_deny: false,
			decision_serial: 0,
			pool: pool.clone(),
			journal_cache: pool.journal_cache().clone(),
			read_run: None,
			read_grant: None,
			grant_dependency_checks: None,
			shared_area: false,
			home_corpus_digest: None,
			home_tool_request: None,
			environment: json!({"node_id":node,"transport":"api"}),
		}
	}
	fn take_decisions(pending: &mut Vec<(DecisionRow, SavepointMark)>) -> Vec<DecisionRow> {
		std::mem::take(pending)
			.into_iter()
			.filter_map(|(row, mark)| mark.valid().then_some(row))
			.collect()
	}

	async fn flush_audit(&mut self) -> Result<()> {
		let rows = Self::take_decisions(&mut self.pending_decisions);
		Authorization::record_rows(&mut self.tx, &self.identity.tenant, rows).await?;
		self.written_decisions();
		Ok(())
	}
	pub(crate) fn borrow<'a>(
		owner: &'a mut crate::database::native::Transaction,
		node: &str,
		wire: Option<crate::apps::federation::remote::services::wire::Wire>,
		identity: &SubjectIdentity,
		snapshot: PolicySnapshot,
	) -> BorrowedAccess<'a> {
		let access =
			Self::from_transaction(owner.lend(), owner.pool(), node, wire, identity, snapshot);
		BorrowedAccess {
			access: Some(access),
			owner,
			finished: false,
			audit_owner: None,
		}
	}

	/// A recipient or admitting Run gets fresh authority and caches. The caller
	/// owns the transaction and writes the decisions under their original subjects.
	pub(super) fn borrow_recipient(
		&mut self,
		identity: &SubjectIdentity,
		snapshot: PolicySnapshot,
	) -> Result<BorrowedAccess<'_>> {
		if identity.tenant != self.identity.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mut reader = Self::borrow(
			self.tx.native_mut(),
			&self.node_id,
			self.wire.clone(),
			identity,
			snapshot,
		);
		reader.audit_owner = Some(&mut self.pending_decisions);
		Ok(reader)
	}
	/// Scope publisher checks on this physical transaction, preserving the reader's context.
	pub(crate) async fn enter_publisher(
		&mut self,
		identity: SubjectIdentity,
		subjects: Vec<String>,
	) -> Result<PublicationContext> {
		if identity.tenant != self.identity.tenant
			|| !subjects.contains(&identity.subject)
			|| subjects
				.iter()
				.any(|s| !super::identity::enabled(&self.snapshot, s))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		for subject in &subjects {
			for node in super::identity::subject_nodes(&self.snapshot, subject)? {
				self.tx
					.require_live_node(&self.snapshot.bundle.tenant, node)
					.await?;
			}
		}
		if identity.credential_id != self.identity.credential_id {
			identity
				.lock_credential(&mut self.tx)
				.await
				.map_err(|error| match error {
					// A publisher's suspension is not this Run's: it stays a plain
					// refusal rather than a pause that waits on another Account.
					Error::AccountSuspended { .. } => {
						Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
					}
					error => error,
				})?;
		}
		Ok(self.replace_publication_context(identity, subjects))
	}

	/// Evaluate a Scratch Space member's own read permissions under the same
	/// held Tenant policy and the current database transaction.
	pub(crate) async fn scratch_reader_view(
		&mut self,
		subject: String,
	) -> Result<PublicationView<'_>> {
		super::identity::require_live_subject(&mut *self.tx, &self.snapshot, &subject).await?;
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: Uuid::nil(),
			tenant: self.identity.tenant.clone(),
			subject: subject.clone(),
		};
		let old = self.replace_publication_context(identity, vec![subject]);
		// The destination reader uses its own authority. Keeping the Run's
		// inherited flag after clearing its context would make every Thread
		// unreachable, even for a reader who owns it.
		self.inherited_lease = false;
		Ok(PublicationView {
			access: self,
			old: Some(old),
		})
	}

	fn replace_publication_context(
		&mut self,
		identity: SubjectIdentity,
		subjects: Vec<String>,
	) -> PublicationContext {
		let old = PublicationContext {
			identity: std::mem::replace(&mut self.identity, identity),
			inherited_lease: self.inherited_lease,
			subjects: std::mem::replace(&mut self.subjects, subjects),
			context: std::mem::replace(&mut self.context, json!({})),
			environment: std::mem::replace(
				&mut self.environment,
				json!({"node_id":self.node_id,"transport":"worker"}),
			),
			read_run: self.read_run.take(),
			read_grant: self.read_grant.take(),
			approved_catalog: std::mem::take(&mut self.approved_catalog),
			cached_runs: std::mem::take(&mut self.cached_runs),
			cached_humans: std::mem::take(&mut self.cached_humans),
			remote_read_cache: std::mem::take(&mut self.remote_read_cache),
			unavailable_peers: std::mem::take(&mut self.unavailable_peers),
			row_silence: self.row_silence.take(),
			denied: std::mem::take(&mut self.denied),
			silent_events: std::mem::take(&mut self.silent_events),
			silent_last: self.silent_last.take(),
			denial_events: std::mem::take(&mut self.denial_events),
			checking_reads: std::mem::take(&mut self.checking_reads),
			read_verdicts: std::mem::take(&mut self.read_verdicts),
			read_block: self.read_block.take(),
			dependency_frontier: self.dependency_frontier.take(),
			recheck_owner: self.recheck_owner.take(),
			walk_root: self.walk_root.take(),
			read_lookups: std::mem::take(&mut self.read_lookups),
		};
		self.worker();
		old
	}
	pub(crate) async fn publisher_view(
		&mut self,
		identity: SubjectIdentity,
		subjects: Vec<String>,
	) -> Result<PublicationView<'_>> {
		let old = self.enter_publisher(identity, subjects).await?;
		Ok(PublicationView {
			access: self,
			old: Some(old),
		})
	}

	pub(crate) fn leave_publisher(&mut self, old: PublicationContext) {
		self.identity = old.identity;
		self.inherited_lease = old.inherited_lease;
		self.subjects = old.subjects;
		self.context = old.context;
		self.environment = old.environment;
		self.read_run = old.read_run;
		self.read_grant = old.read_grant;
		self.approved_catalog = old.approved_catalog;
		self.cached_runs = old.cached_runs;
		self.cached_humans = old.cached_humans;
		self.remote_read_cache = old.remote_read_cache;
		self.unavailable_peers = old.unavailable_peers;
		self.row_silence = old.row_silence;
		self.denied = old.denied;
		self.silent_events = old.silent_events;
		self.silent_last = old.silent_last;
		self.denial_events = old.denial_events;
		self.checking_reads = old.checking_reads;
		self.read_verdicts = old.read_verdicts;
		self.read_block = old.read_block;
		self.dependency_frontier = old.dependency_frontier;
		self.recheck_owner = old.recheck_owner;
		self.walk_root = old.walk_root;
		self.read_lookups = old.read_lookups;
	}

	// The caller retains the outer Access until this mutation commits. Reusing
	// its locks avoids queuing a second shared lock behind a waiting revoker.
	pub async fn under_lease(lease: &Self) -> Result<Self> {
		Self::under_lease_on(lease, &lease.pool).await
	}
	pub(crate) async fn under_lease_on(lease: &Self, pool: &Pool) -> Result<Self> {
		lease.tx.ensure_usable()?;
		let tx = pool.begin_under_lease(&lease.identity.tenancy()?).await?;
		Self::under_lease_with(lease, pool, tx)
	}
	/// [`Self::under_lease_on`] with a transaction of `pool` that the caller's
	/// Cross-Cell plan opened before the lease was taken.
	pub(crate) fn under_lease_with(
		lease: &Self,
		pool: &Pool,
		mut tx: crate::database::native::Transaction,
	) -> Result<Self> {
		lease.tx.ensure_usable()?;
		// The lease retains its distribution lock until this authority is done with it.
		tx.origins = lease.tx.origins.clone();
		tx.inherit_distribution(lease.tx.distribution_hold());
		Ok(Self::fork(lease, pool, AccessTransaction::new(tx), true))
	}

	fn fork(lease: &Self, pool: &Pool, tx: AccessTransaction, inherited_lease: bool) -> Self {
		Self {
			marketplace_audit: None,
			core_gc_complete: false,
			remote_read_cache: Default::default(),
			unavailable_peers: Default::default(),
			row_silence: None,
			lists: false,
			denied: false,
			silent_events: 0,
			silent_last: None,
			denial_events: 0,
			checking_reads: Default::default(),
			read_verdicts: Default::default(),
			read_block: None,
			conductor_requests: lease.conductor_requests.clone(),
			walking_run: None,
			dependency_frontier: None,
			recheck_threads: Default::default(),
			plain_threads: Default::default(),
			shown: false,
			claiming: false,
			wire: lease.wire.clone(),
			node_id: lease.node_id.clone(),
			node: lease.node.clone(),
			node_address: lease.node_address.clone(),
			tx,
			identity: lease.identity.clone(),
			snapshot: lease.snapshot.clone(),
			subjects: lease.subjects.clone(),
			delegated_subject: None,
			durable_audit: false,
			audit_at_end: false,
			pending_reads: vec![],
			audit: true,
			context: lease.context.clone(),
			inherited_lease,
			lease_ended: lease.lease_ended,
			approved_catalog: lease.approved_catalog.clone(),
			cached_runs: Default::default(),
			cached_humans: Default::default(),
			pending_decisions: vec![],
			recorded_decisions: Default::default(),
			recheck_owner: None,
			walk_root: None,
			read_lookups: Default::default(),
			last_policy_explicit_deny: false,
			decision_serial: 0,
			pool: pool.clone(),
			journal_cache: pool.journal_cache().clone(),
			read_run: lease.read_run,
			read_grant: lease.read_grant,
			grant_dependency_checks: None,
			shared_area: false,
			home_corpus_digest: None,
			home_tool_request: None,
			environment: lease.environment.clone(),
		}
	}

	/// Drop all writes of a conflicting worker transaction before obtaining a fresh lease.
	pub(crate) async fn rollback_attempt(self) -> Result<()> {
		let (tx, _starts) = self.tx.into_transaction();
		tx.rollback().await
	}

	/// Start a fresh execution authorization boundary on this live transaction.
	pub async fn refresh_execution(&mut self, run_id: Uuid) -> Result<()> {
		if self.durable_audit {
			self.commit_durable(vec![]).await?;
		}
		self.snapshot = self.identity.lock_with_mode(&mut self.tx, false).await?;
		self.tx.live_nodes.clear();
		if let Some(node) = &self.node {
			self.tx
				.require_live_node(&self.identity.tenant, node.as_str())
				.await?;
		}
		crate::apps::identity::models::DashboardExecutionOrigin::require_current(
			&mut self.tx,
			run_id,
		)
		.await?;
		self.tx.admissions.clear();
		self.remote_read_cache.clear();
		self.unavailable_peers.clear();
		self.row_silence = None;
		self.denied = false;
		self.checking_reads.clear();
		self.read_verdicts.clear();
		self.read_block = None;
		self.read_lookups = Default::default();
		// A cancelled read walk can skip leave_run and close_run_reads. The next
		// worker check must use its own item and only the Threads it opens.
		self.walking_run = None;
		self.recheck_threads.clear();
		self.plain_threads.clear();
		self.shown = false;
		self.walk_root = None;
		self.recheck_owner = None;
		self.dependency_frontier = None;
		self.subjects = vec![self.identity.subject.clone()];
		self.delegated_subject = None;
		self.durable_audit = true;
		self.audit = true;
		self.context = json!({});
		self.inherited_lease = false;
		self.lease_ended = false;
		self.approved_catalog.clear();
		self.cached_runs.clear();
		self.cached_humans.clear();
		self.pending_decisions.clear();
		self.written_decisions();
		self.last_policy_explicit_deny = false;
		self.read_run = Some(run_id);
		self.read_grant = None;
		self.worker();
		Ok(())
	}

	/// Roll back an authority whose refresh failed with `cause`, writing nothing.
	pub(in crate::apps::identity) async fn discard_failed_execution_refresh(
		self,
		cause: Error,
	) -> Error {
		let (tx, _starts) = self.tx.into_transaction();
		tx.abandon(cause).await
	}

	pub fn resource(&self, kind: &str, id: impl ToString, attributes: Value) -> Resource {
		aidash_application::authorization::lease::resource(
			&self.identity.tenant,
			&self.context,
			kind,
			&id.to_string(),
			attributes,
		)
	}

	/// Whether a live outer lease holds the catalog and distribution locks that
	/// this authority relies on.
	pub(crate) fn lease_holds_locks(&self) -> bool {
		self.inherited_lease && !self.lease_ended
	}

	pub(crate) fn posture(&self) -> Posture {
		Posture {
			environment: self.environment.clone(),
			context: self.context.clone(),
			lists: self.lists,
			durable_audit: self.durable_audit,
			read_run: self.read_run,
			read_grant: self.read_grant,
		}
	}

	/// Go on as `posture` in this new transaction. A Run may have lost the
	/// sign-in it was started from since the last one.
	pub(crate) async fn resume_posture(&mut self, posture: &Posture) -> Result<()> {
		if let Some(run) = posture.read_run {
			crate::apps::identity::models::DashboardExecutionOrigin::require_current(
				&mut self.tx,
				run,
			)
			.await?;
		}
		self.environment = posture.environment.clone();
		self.context = posture.context.clone();
		self.lists = posture.lists;
		self.durable_audit = posture.durable_audit;
		self.read_run = posture.read_run;
		self.read_grant = posture.read_grant;
		Ok(())
	}

	pub fn worker(&mut self) {
		self.environment["transport"] = json!("worker");
	}

	pub async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		let resource = aidash_application::authorization::threads::resource(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
		)
		.await?;
		let node = self.thread_node(id).await?;
		self.set_node(node);
		Ok(resource)
	}

	/// Names the Node this authority serves. Approvals proven for another Node
	/// do not carry over.
	pub(crate) fn set_node(&mut self, node: aidash_domain::nodes::NodeName) {
		if self.node.as_ref() != Some(&node) {
			self.approved_catalog.clear();
			self.node_address = Some(format!("{}/{node}", self.node_id));
			self.node = Some(node);
		}
	}

	/// Load an owned Node's policy resource in this authority transaction.
	pub(crate) async fn node_resource(
		&mut self,
		name: &aidash_domain::nodes::NodeName,
	) -> Result<Resource> {
		let node = crate::apps::identity::repositories::nodes::get_live(
			&mut *self.tx,
			&self.identity.tenant,
			name.as_str(),
		)
		.await?;
		Ok(self.resource(
			"node",
			node.name.as_str(),
			crate::apps::identity::repositories::nodes::policy_attributes(
				&node.label,
				node.default,
			),
		))
	}

	/// Authorize work on an owned Node using its current policy attributes,
	/// then select its Catalog and Federation identity.
	pub(crate) async fn use_node(&mut self, name: aidash_domain::nodes::NodeName) -> Result<()> {
		let resource = self
			.node_resource(&name)
			.await
			.map_err(|error| match error {
				Error::NotFound(_) => {
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
				}
				other => other,
			})?;
		self.require(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_USE,
		)
		.await?;
		self.set_node(name);
		Ok(())
	}

	/// The Node of a Thread of this Access's Tenant.
	pub(crate) async fn thread_node(
		&mut self,
		thread: Uuid,
	) -> Result<aidash_domain::nodes::NodeName> {
		self.tx.current_threads();
		let name: String = match self.tx.thread_nodes.get(&thread) {
			Some(name) => name.clone(),
			None => {
				let name: String = crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("node"))
						.from(Alias::new("threads"))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(thread)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **self.tx)
				.await?;
				self.tx.thread_nodes.insert(thread, name.clone());
				name
			}
		};
		self.tx
			.require_live_node(&self.identity.tenant, &name)
			.await?;
		Ok(aidash_domain::nodes::NodeName::parse(&name)?)
	}

	/// The Node whose Catalog Approvals apply: the Thread's or Run's once an
	/// operation has named it, the Tenant's default Node otherwise.
	pub(crate) async fn catalog_node(&mut self) -> Result<aidash_domain::nodes::NodeName> {
		if let Some(node) = &self.node {
			self.tx
				.require_live_node(&self.identity.tenant, node.as_str())
				.await?;
			return Ok(node.clone());
		}
		let name: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("name"))
				.from(Alias::new("nodes"))
				.and_where(
					Expr::col(Alias::new("tenant")).eq(Expr::value(self.identity.tenant.clone())),
				)
				.and_where(Expr::col(Alias::new("is_default")))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.tx)
		.await?;
		self.tx
			.require_live_node(&self.identity.tenant, &name)
			.await?;
		let node = aidash_domain::nodes::NodeName::parse(&name)?;
		self.set_node(node.clone());
		Ok(node)
	}

	/// The address of the Node whose Catalog Approvals apply.
	pub(crate) async fn catalog_address(&mut self) -> Result<aidash_domain::nodes::NodeAddress> {
		let node = self.catalog_node().await?;
		Ok(aidash_domain::nodes::NodeAddress {
			deployment: aidash_domain::nodes::DeploymentId::parse(&self.node_id)?,
			node,
		})
	}

	/// A dissolved Subnode Thread is retained for reading and citations.
	/// User mutations hold a shared Subnode lock until their transaction commits;
	/// dissolution takes the exclusive lock. A Run's writes are not checked here
	/// (see `decide`): each path that writes for a Run must call
	/// `subnodes::require_writable` first in its own transaction. `work` is the
	/// Task or Run written to, which ranks before the Subnode (ADR 0256).
	pub(crate) async fn ensure_thread_writable(
		&mut self,
		thread: Uuid,
		action: &str,
		work: Option<&Resource>,
	) -> Result<()> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		if !self.plain_threads.contains(&thread) {
			let state = if self.shown {
				crate::apps::workspaces::repositories::conducted::shown(&mut self.tx, thread)
					.await?
			} else {
				crate::apps::workspaces::repositories::conducted::check(&mut self.tx, thread)
					.await?
			};
			match state {
				crate::apps::workspaces::repositories::conducted::ThreadState::Plain => {
					self.plain_threads.insert(thread);
				}
				crate::apps::workspaces::repositories::conducted::ThreadState::Closed
					if action != "message.create"
						|| self.read_run.is_some()
						|| self.inherited_lease =>
				{
					return Err(crate::Error::Conflict("thread is closed".into()));
				}
				crate::apps::workspaces::repositories::conducted::ThreadState::Open
				| crate::apps::workspaces::repositories::conducted::ThreadState::Closed => {}
			}
		}
		let subnode_id: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("tenant").eq(self.identity.tenant.clone()))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(self.tx.native_mut())
		.await?;
		if let Some(subnode_id) = subnode_id {
			// orm-query-exception: the same statement also locks the row
			let state = Query::select()
				.column(Alias::new("state"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("tenant").eq(self.identity.tenant.clone()))
				.and_where(Expr::col("id").eq(Expr::value(subnode_id)))
				.to_owned();
			// A claim holds the Subnode itself, in its place among its own locks,
			// and checks the state and the members again there.
			let row = if self.shown || self.claiming {
				crate::database::native::query(&state.to_string(PostgresQueryBuilder))
					.fetch_optional(self.tx.native_mut())
					.await?
			} else {
				if let Some(work) = work {
					self.hold_work(work).await?;
				}
				lock_order::late::query_optional(
					self.tx.native_mut(),
					LockResource::Subnodes,
					vec![LockKey::Uuid(subnode_id)],
					LockMode::Share,
					state,
				)
				.await?
			};
			if let Some(row) = row
				&& row.try_get::<String>("state")? != "active"
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
		}
		Ok(())
	}

	/// Locks the Task that a write works on, or whose Run it works on, and then
	/// the Runs of that Task. The write locks some of them after its permission
	/// check, which holds the Subnode by then (ADR 0256). Rows this transaction
	/// holds already keep the lock they have.
	async fn hold_work(&mut self, work: &Resource) -> Result<()> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::query::Order;
		let Ok(id) = Uuid::parse_str(&work.id) else {
			return Ok(());
		};
		let tenant = self.identity.tenant.clone();
		let tx = self.tx.native_mut();
		let task = match work.kind.as_str() {
			"task" => id,
			"run" => {
				let task: Option<Uuid> = crate::database::native::query_scalar(
					// orm-query-exception: a model would load the Run's context
					&Query::select()
						.column(Alias::new("task_id"))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("tenant").eq(tenant.clone()))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?;
				let Some(task) = task else {
					return Ok(());
				};
				task
			}
			_ => return Ok(()),
		};
		let key = LockKey::Uuid(task);
		if !lock_order::is_held(tx, LockResource::Tasks, &key, LockMode::KeyShare) {
			lock_order::late::query_optional(
				&mut **tx,
				LockResource::Tasks,
				vec![key],
				LockMode::Update,
				// orm-query-exception: `lock_order` adds the row lock to this query
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("id").eq(Expr::value(task)))
					.to_owned(),
			)
			.await?;
		}
		let runs: Vec<Uuid> = crate::database::native::query_scalar(
			// orm-query-exception: a model would load the context of every Run
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(tenant.clone()))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.order_by(Alias::new("id"), Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		for run in runs {
			let key = LockKey::Uuid(run);
			if lock_order::is_held(tx, LockResource::TaskExecutions, &key, LockMode::KeyShare) {
				continue;
			}
			lock_order::late::query_optional(
				&mut **tx,
				LockResource::TaskExecutions,
				vec![key],
				LockMode::Update,
				// orm-query-exception: `lock_order` adds the row lock to this query
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_owned(),
			)
			.await?;
		}
		Ok(())
	}

	pub async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.decide_with_cause(resource, action)
			.await
			.map(|verdict| verdict == Verdict::Allowed)
	}

	/// Evaluate a display hint with the current authority and no decision audit.
	pub(crate) async fn decide_hint(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		let audit = std::mem::replace(&mut self.audit, false);
		let result = self.decide_shown(resource, action).await;
		self.audit = audit;
		result
	}

	/// [`Self::decide`] for what a page shows: it waits for no writer of the
	/// Thread. A write must decide again with [`Self::decide`] or
	/// [`Self::require`].
	pub(crate) async fn decide_shown(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		let shown = std::mem::replace(&mut self.shown, true);
		let result = self.decide(resource, action).await;
		self.shown = shown;
		result
	}

	/// [`Self::allowed`] in the manner of [`Self::decide_shown`].
	pub(crate) async fn allowed_shown(&mut self, thread: Uuid, action: &str) -> Result<bool> {
		let shown = std::mem::replace(&mut self.shown, true);
		let result = self.allowed(thread, action).await;
		self.shown = shown;
		result
	}

	/// [`Self::require`] for the check before a claim. It reads the Subnode of
	/// the Thread without a lock, because the claim locks and checks it again
	/// after the Task and its Runs. Nothing else may rely on this answer.
	pub(crate) async fn require_before_claim(
		&mut self,
		resource: &Resource,
		action: &str,
	) -> Result<()> {
		let claiming = std::mem::replace(&mut self.claiming, true);
		let result = self.require(resource, action).await;
		self.claiming = claiming;
		result
	}

	/// Requires again, in the transaction that acts on it, what an earlier one
	/// allowed and recorded. Only a refusal is recorded anew.
	pub(crate) async fn recheck(&mut self, resource: &Resource, action: &str) -> Result<()> {
		let audit = std::mem::replace(&mut self.audit, false);
		let allowed = self.decide(resource, action).await;
		self.audit = audit;
		if allowed? {
			return Ok(());
		}
		self.require(resource, action).await
	}

	async fn require_live_subjects(&mut self) -> Result<()> {
		for subject in &self.subjects {
			// Unknown subjects reach evaluation so their denial is audited.
			if self.snapshot.bundle.subjects.contains_key(subject) {
				for node in super::identity::subject_nodes(&self.snapshot, subject)? {
					self.tx
						.require_live_node(&self.snapshot.bundle.tenant, node)
						.await?;
				}
			}
		}
		Ok(())
	}

	/// [`Self::decide`], and whether a refusal comes from the Subnode read-only rule rather than
	/// from the Tenant's policy. The rule is structural: no change of policy lifts it.
	async fn decide_with_cause(&mut self, resource: &Resource, action: &str) -> Result<Verdict> {
		// Within one authority, a repeated allow needs no second evaluation. A
		// denial is evaluated and recorded every time. So is a write a Subnode can
		// fence: the fence closes between two identical checks.
		let repeat = (self.audit_class(action).1 && !subnode_thread_write(action))
			.then(|| self.repeat_key(resource, action));
		if let Some(key) = &repeat
			&& self.read_lookups.allowed.contains(key)
		{
			self.decision_serial = self
				.decision_serial
				.saturating_add(self.subjects.len() as u64);
			self.last_policy_explicit_deny = false;
			return Ok(Verdict::Allowed);
		}
		self.require_live_subjects().await?;
		// A Subnode creator reads, but never writes, the Subnode's Thread.
		if self.inherited_lease && subnode_thread_write(action) {
			let thread = resource
				.attributes
				.get("thread_id")
				.and_then(Value::as_str)
				.or_else(|| (resource.kind == "thread").then_some(resource.id.as_str()))
				.and_then(|id| Uuid::parse_str(id).ok());
			if thread.is_some_and(|thread| {
				aidash_application::authorization::threads::subnode_read_thread(
					&self.context,
					thread,
				)
			}) {
				return Ok(Verdict::SubnodeReadOnly);
			}
		}
		let mut allowed = aidash_application::authorization::lease::decide(
			&mut crate::bootstrap::run_visibility_scope(self),
			resource,
			action,
		)
		.await?;
		// A Node administrator reads every Thread of their Node and its events
		// (#1008, ADR 0140), unless a policy denies them the Thread by name. It
		// is a person's view: a Run's chain stays confined to its own Thread.
		let member_readable = resource.attributes.get("conducted") == Some(&Value::Bool(true));
		let member_only = member_readable
			&& resource.attributes.get("owner").and_then(Value::as_str)
				!= Some(self.identity.subject.as_str());
		let person_read = !self.inherited_lease
			&& self.read_run.is_none()
			&& matches!(action, "thread.read" | "thread.events");
		if resource.kind == "thread"
			&& ((allowed && member_only)
				|| (!allowed && person_read && !self.last_policy_explicit_deny))
			&& let Ok(thread) = Uuid::parse_str(&resource.id)
		{
			let node = self.thread_node(thread).await?;
			let node = self.node_resource(&node).await?;
			allowed = aidash_application::authorization::lease::decide(
				&mut crate::bootstrap::run_visibility_scope(self),
				&node,
				if member_readable {
					"node.use"
				} else {
					"node.administer"
				},
			)
			.await?;
		}
		if allowed && self.read_run.is_none() && subnode_thread_write(action) {
			let thread = resource
				.attributes
				.get("thread_id")
				.and_then(Value::as_str)
				.or_else(|| (resource.kind == "thread").then_some(resource.id.as_str()))
				.and_then(|id| Uuid::parse_str(id).ok());
			if let Some(thread) = thread {
				self.ensure_thread_writable(thread, action, Some(resource))
					.await?;
			}
		}
		if allowed && let Some(key) = repeat {
			self.read_lookups.allowed.insert(key);
		}
		Ok(if allowed {
			Verdict::Allowed
		} else {
			Verdict::Denied
		})
	}

	/// Everything an evaluation depends on besides the policy revision's bundle.
	fn repeat_key(&self, resource: &Resource, action: &str) -> String {
		json!({
			"revision": self.snapshot.revision,
			"subjects": self.subjects,
			"environment": self.environment,
			"audit": self.audit,
			"action": action,
			"resource": resource,
		})
		.to_string()
	}

	/// Who a check is made for and whether a repeated allow adds no row. Checks
	/// that start something stay on the record every time (ADR 0116).
	fn audit_class(&self, action: &str) -> (Option<DecisionOwner>, bool) {
		if let Some(owner) = self.recheck_owner {
			return (Some(owner), true);
		}
		let walking = !self.checking_reads.is_idle();
		let worker = match (self.read_run, self.read_grant) {
			(Some(run), _) => Some(DecisionOwner::Run(run)),
			(None, Some(grant)) => Some(DecisionOwner::RemoteGrant(grant)),
			(None, None) => None,
		};
		if let Some(owner) = worker {
			return (Some(owner), walking || read_action(action));
		}
		match self.walk_root {
			Some(root) if walking => (Some(root), true),
			_ => (None, false),
		}
	}

	/// Non-coalesced rows may be written again after a write, as an SSE frame does.
	fn written_decisions(&mut self) {
		self.recorded_decisions
			.retain(|key, mark| key.coalesced && mark.valid());
	}

	/// Mark the start of a walk over a reader's dependencies. Returns whether
	/// this call owns the walk and so must end it.
	pub(crate) fn begin_read_walk(&mut self, owner: DecisionOwner, outermost: bool) -> bool {
		if !outermost && self.walk_root.is_some() {
			return false;
		}
		self.walk_root = Some(owner);
		let authority = self.authority_context();
		self.read_lookups.start_walk(authority);
		true
	}

	/// End a walk. Rows it loaded must not outlive it, because this authority may
	/// go on to write. A worker's new rows commit here, once, before any effect.
	pub(crate) async fn end_read_walk(
		&mut self,
		started: bool,
		result: Result<bool>,
	) -> Result<bool> {
		if started {
			self.walk_root = None;
			// A cancelled or failed flush must leave no successful pass behind.
			let passes = self.read_lookups.take_walk_passes();
			let verdicts = std::mem::take(&mut self.read_verdicts);
			if self.durable_audit && result.is_ok() {
				self.commit_durable(vec![]).await?;
			}
			if self.audit_at_end {
				// The end of this authority finishes the increments.
			} else if result.is_ok() {
				self.tx.audit_dependency(auxiliary::before_effect()).await?;
			} else {
				// A failed business statement may already have poisoned the owner.
				// The refusal must still be eligible for its own durable record.
				auxiliary::before_effect().await?;
			}
			self.read_verdicts = verdicts;
			if matches!(result, Ok(true)) {
				self.read_lookups.restore_passes(passes);
			}
		}
		result
	}

	/// Commit queued rows and `immediate` on the audit's own connection. Rows
	/// already recorded are found in the transaction this authority already
	/// holds, so a repeat opens no connection and takes no audit lock.
	async fn commit_durable(&mut self, immediate: Vec<DecisionRow>) -> Result<()> {
		// Keep queued allows until the independent commit is confirmed. A
		// cancelled write can be retried under the existing unique indexes.
		let rows: Vec<_> = self
			.pending_decisions
			.iter()
			.filter(|(_, mark)| mark.valid())
			.map(|(row, _)| row.clone())
			.chain(immediate)
			.collect();
		if rows.is_empty() {
			self.pending_decisions.clear();
			return Ok(());
		}
		let rows =
			AuthorizationDecision::unrecorded(&mut **self.tx, &self.identity.tenant, rows).await?;
		if !rows.is_empty() {
			self.tx
				.audit_dependency(auxiliary::commit_rows(
					&self.pool,
					&self.identity.tenant,
					&rows,
				))
				.await?;
		}
		self.pending_decisions.clear();
		Ok(())
	}

	pub(crate) fn evaluation(
		&self,
		subject: &str,
		resource: &Resource,
		action: &str,
	) -> Evaluation {
		Evaluation {
			subject: subject.into(),
			action: action.into(),
			resource: resource.clone(),
			environment: self.environment.clone(),
		}
	}

	pub(crate) fn policy_explicit_deny(bundle: &PolicyBundle, decision: &Decision) -> bool {
		// Delegation failures retain the ancestor's matched policy IDs, but replace
		// its reason. A missing ancestor allow must remain an approval request.
		!decision.allowed
			&& (decision.reason == "explicit_deny"
				|| (decision.reason == "delegation_denied"
					&& bundle.policies.iter().any(|policy| {
						policy.effect == Effect::Deny
							&& decision.matched_policies.contains(&policy.id)
					})))
	}

	fn note_outcome(&mut self, records: &[(Evaluation, Decision)]) {
		self.decision_serial = self.decision_serial.saturating_add(records.len() as u64);
		self.last_policy_explicit_deny = records
			.iter()
			.any(|(_, decision)| Self::policy_explicit_deny(&self.snapshot.bundle, decision));
	}

	pub(crate) async fn record(&mut self, records: &[(Evaluation, Decision)]) -> Result<()> {
		self.note_outcome(records);
		self.record_rows(records).await
	}

	async fn record_rows(&mut self, records: &[(Evaluation, Decision)]) -> Result<()> {
		if !self.audit {
			return Ok(());
		}
		let mut immediate = vec![];
		for (input, decision) in records {
			let (owner, may_coalesce) = self.audit_class(&input.action);
			let coalesced = may_coalesce && decision.allowed;
			// A durable worker check stands on its own. Otherwise one request
			// writes one row per subject, action, resource and outcome.
			// Savepoint rollback discards pending allows and their repeat
			// keys. Denials and independent commits survive business rollback.
			let mark = if decision.allowed && (coalesced || !self.durable_audit) {
				self.tx.savepoint_mark()
			} else {
				SavepointMark::default()
			};
			if coalesced || !self.durable_audit {
				let key = RecordedKey::new(owner, coalesced, input, decision);
				if self
					.recorded_decisions
					.get(&key)
					.is_some_and(SavepointMark::valid)
				{
					continue;
				}
				self.recorded_decisions.insert(key, mark.clone());
			}
			let row = DecisionRow {
				input: input.clone(),
				decision: decision.clone(),
				owner,
				coalesced,
			};
			if self.durable_audit && !coalesced {
				immediate.push(row);
			} else {
				self.pending_decisions.push((row, mark));
			}
		}
		// A worker step spans the existing invocation-start/effect/result
		// commits. Keep authority locked for that entire boundary, and commit
		// its decision audit before effects so a killed worker cannot lose it.
		if !immediate.is_empty() {
			self.commit_durable(immediate).await?;
		}
		Ok(())
	}

	pub async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		match self.decide_with_cause(resource, action).await? {
			Verdict::Allowed => {
				// The last check wins: an allow supersedes an earlier policy refusal.
				refusal_note::clear_policy();
				Ok(())
			}
			// A structural refusal is no policy denial: it reaches the model as a Rejected Call.
			Verdict::SubnodeReadOnly => {
				self.denied = true;
				self.denial_events += 1;
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::SubnodeThreadReadOnly,
				))
			}
			Verdict::Denied => {
				self.denied = true;
				self.denial_events += 1;
				self.note_denial(resource, action);
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			}
		}
	}

	/// The error for a Run whose graph a memory step found invalid, for the call
	/// that began at `mark`. `Authority` and `Invalidated` both come from a read
	/// that was not confirmed, so when this call's own checks met a Node that did
	/// not answer they name that Node (#751). Otherwise the mapping is the old
	/// one. Limit: after such a meeting, an `Authority` that is a real refusal
	/// reads as silence; the Run still stops and Resume finds out.
	pub(crate) fn memory_failure_since(
		&self,
		mark: CallMark,
		reason: aidash_domain::semantic::Failure,
	) -> Error {
		use aidash_domain::semantic::Failure;
		match reason {
			Failure::Authority => self.named_since(
				mark,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
			),
			Failure::Invalidated => match self.named_since(
				mark,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
			) {
				silent @ Error::NodeUnreachable { .. } => silent,
				_ => Error::RemoteSemantic(Failure::Invalidated),
			},
			reason => Error::RemoteSemantic(reason),
		}
	}

	/// What an error of this authority says to its caller. A `Forbidden` that
	/// follows a Node that did not answer, with no `require` of this authority
	/// having denied, is that Node's silence and not a refusal (#751). For an
	/// authority that serves one call, such as the one behind a single request.
	pub(crate) fn named(&self, error: Error) -> Error {
		self.named_in(Scope::Authority, error)
	}

	/// Where this authority's counts stand as a call begins.
	pub(crate) fn call_mark(&self) -> CallMark {
		CallMark {
			silent: self.silent_events,
			denials: self.denial_events,
		}
	}

	/// [`Self::named`] for a call that shares this authority with others, such as
	/// one Tool Batch of a worker. A refusal of this call is that Node's silence
	/// only if this call's own checks met the Node, and no `require` of this call
	/// denied. A Node an earlier call found silent, or a denial it made, says
	/// nothing about this call's refusal: it would be retried as undelivered
	/// instead of reaching the model as the refusal it is (#751).
	pub(crate) fn named_since(&self, mark: CallMark, error: Error) -> Error {
		self.named_in(Scope::Call(mark), error)
	}

	fn named_in(&self, scope: Scope, error: Error) -> Error {
		let silent = match scope {
			Scope::Authority => (!self.denied)
				.then(|| self.unavailable_peers.first())
				.flatten(),
			Scope::Call(mark) => (self.silent_events > mark.silent
				&& self.denial_events == mark.denials)
				.then_some(self.silent_last.as_ref())
				.flatten(),
		};
		match (&error, silent) {
			(Error::ForbiddenBecause(_), Some(node)) => Error::NodeUnreachable {
				node: node.clone(),
				after_effect: false,
			},
			_ => error,
		}
	}

	/// Leave the call's refusal note for a denial. `decide` does not, because a task that is
	/// not visible reads as a Rejected Call, not an Authority Pause.
	fn note_denial(&self, resource: &Resource, action: &str) {
		let subject = self.delegated_subject.as_ref().filter(|delegated| {
			let input = self.evaluation(delegated, resource, action);
			!self.snapshot.bundle.evaluate(&input).allowed
		});
		refusal_note::set(
			refusal_note::Note::new(RefusalCheck::Policy, Some(action)).subject(subject.cloned()),
		);
	}

	/// Compare the refusals of a paused Run across automatic resume attempts.
	/// Canonicalize their order because the order of independent reads can vary.
	pub(crate) fn suspension_resume_refusal(&self, epoch: u64, refusal: &Error) -> String {
		let deny_rules: std::collections::BTreeSet<_> = self
			.snapshot
			.bundle
			.policies
			.iter()
			.filter(|policy| policy.effect == aidash_domain::policy::Effect::Deny)
			.map(|policy| &policy.id)
			.collect();
		let mut decisions: Vec<_> = self
			.pending_decisions
			.iter()
			.filter(|(row, _)| !row.decision.allowed)
			.map(|(row, _)| {
				let matched_denies: Vec<_> = row
					.decision
					.matched_policies
					.iter()
					.filter(|id| deny_rules.contains(id))
					.collect();
				crate::registry::digest(&json!([
					row.input.subject,
					row.input.action,
					row.input.resource.kind,
					row.input.resource.id,
					row.decision.reason,
					matched_denies,
				]))
			})
			.collect();
		decisions.sort_unstable();
		decisions.dedup();
		crate::registry::digest(&json!([epoch, format!("{refusal:?}"), decisions]))
	}

	pub(crate) fn discard_pending_decisions(&mut self) {
		self.pending_decisions.clear();
	}

	fn into_disposal(
		self,
	) -> (
		crate::database::native::Transaction,
		Option<QueueStarts>,
		AuditFinisher,
	) {
		let (tx, starts) = self.tx.into_transaction();
		let finisher = AuditFinisher {
			identity: self.identity,
			pool: self.pool,
			pending_decisions: self.pending_decisions,
			pending_reads: self.pending_reads,
			audit_at_end: self.audit_at_end,
			denied: self.denied,
			unavailable_peers: self.unavailable_peers,
		};
		(tx, starts, finisher)
	}

	/// Dispose of an authority whose setup failed before any work began. A
	/// refusal the setup met is still recorded.
	pub(crate) async fn abandon(self, cause: Error) -> Error {
		let (tx, _starts, mut finisher) = self.into_disposal();
		let cause = tx.abandon(cause).await;
		if !finisher.denied() || crate::database::native::is_unconfirmed_disposal(&cause) {
			return cause;
		}
		match finisher.write_alone(true).await {
			(Ok(()), _) => cause,
			(Err(error), _) => error,
		}
	}

	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		let (tx, starts, finisher) = self.into_disposal();
		let (value, disposed) = Self::complete_disposing(tx, finisher, result).await;
		let value = value?;
		if disposed
			&& let Some(starts) = starts
			&& let Err(error) = crate::database::provider_io::try_isolated_root(move |outside| {
				starts.after_commit(outside)
			})
			.await
		{
			tracing::warn!(%error, "post-commit queue starts deferred because supervisor is draining");
		}
		Ok(value)
	}

	/// A failed parent recheck consumes this Access so no rejected transaction
	/// can linger for a later commit. Applies the same rollback and denial rules as finish.
	pub(super) async fn reject_worker(self, error: Error) -> Result<()> {
		let (tx, _starts, finisher) = self.into_disposal();
		Self::complete_disposing(tx, finisher, Err(error)).await.0
	}

	/// Keep the policy and credential locks while transferring the same physical
	/// transaction to Reinhardt for the protected mutation and its audit.
	pub fn into_native(self) -> Result<NativeAccess> {
		Ok(NativeAccess { access: self })
	}

	async fn complete_disposing<T>(
		mut tx: crate::database::native::Transaction,
		mut finisher: AuditFinisher,
		result: Result<T>,
	) -> (Result<T>, bool) {
		// An abandoned reader may already have denied an operation. Detect
		// its poison before taking the rows for a commit that cannot succeed.
		let result = result.and_then(|value| {
			tx.ensure_usable()?;
			Ok(value)
		});
		let mut disposed = true;
		if result.is_ok() {
			if let Err(error) = finisher.write(&mut tx, true).await {
				disposed = match erased(tx.rollback()).await {
					Ok(()) => true,
					Err(rollback_error) => {
						tracing::warn!(%rollback_error, "rolling back after audit append failure failed");
						false
					}
				};
				return (Err(error), disposed);
			}
			if let Err(error) = erased(tx.commit()).await {
				disposed = !crate::database::native::is_unconfirmed_disposal(&error);
				return (Err(error), disposed);
			}
		} else {
			if let Err(error) = erased(tx.rollback()).await {
				// Keep the operation's cause and still attempt a durable denial.
				disposed = false;
				tracing::warn!(%error, "rolling back a failed authority operation failed");
			}
			// A denied decision survives whatever error the caller ends with, so a refusal that
			// reached the caller as another error can still be explained afterwards.
			let refused = finisher.denied()
				|| matches!(
					result,
					Err(Error::ForbiddenBecause(_)
						| Error::AuthorityRefused(_)
						| Error::RemoteExecutionRefused(_)
						| Error::ResumeBlocked(_)
						| Error::RunHidden(_))
				);
			if refused || !finisher.pending_reads.is_empty() {
				// Denials survive rollback with the evaluated policy revision.
				let (written, confirmed) = finisher.write_alone(refused).await;
				disposed &= confirmed;
				if let Err(error) = written {
					return (Err(error), disposed);
				}
			}
		}
		if finisher.audit_at_end
			&& disposed
			&& let Err(error) = erased(auxiliary::before_effect()).await
		{
			disposed = !crate::database::native::is_unconfirmed_disposal(&error);
			if result.is_ok() {
				return (Err(error), disposed);
			}
			tracing::warn!(%error, "counting the checks of a refused authority failed");
		}
		// The audit rule above looked at the original error; the caller sees
		// which Node could not answer.
		(result.map_err(|error| finisher.named(error)), disposed)
	}
}

/// End a step's concrete type here, so that the generic
/// [`Access::complete_disposing`] does not repeat it for every `T` (#2245).
fn erased<'a, T>(step: impl Future<Output = T> + Send + 'a) -> BoxFuture<'a, T> {
	Box::pin(step)
}

struct AuditFinisher {
	identity: SubjectIdentity,
	pool: Pool,
	pending_decisions: Vec<(DecisionRow, SavepointMark)>,
	pending_reads: Vec<RegistryReads>,
	audit_at_end: bool,
	denied: bool,
	unavailable_peers: std::collections::BTreeSet<String>,
}

impl AuditFinisher {
	fn denied(&self) -> bool {
		self.pending_decisions
			.iter()
			.any(|(row, _)| !row.decision.allowed)
	}

	/// Write what waited in a transaction of its own, once the authority's
	/// transaction was rolled back. Also returns whether that transaction ended.
	fn write_alone(&mut self, decisions: bool) -> BoxFuture<'_, (Result<()>, bool)> {
		Box::pin(async move {
			let mut rolled_back = true;
			let written: Result<()> = async {
				let scope = self.identity.tenancy()?;
				let mut audit = self.pool.begin_audit(&scope).await?;
				if let Err(error) = self.write(&mut audit, decisions).await {
					rolled_back = audit.rollback().await.is_ok();
					return Err(error);
				}
				audit.commit().await
			}
			.await;
			let confirmed = rolled_back
				&& written
					.as_ref()
					.err()
					.is_none_or(|error| !crate::database::native::is_unconfirmed_disposal(error));
			(written, confirmed)
		})
	}

	/// Write the audit rows that waited for the end of the authority in `tx`.
	fn write<'a>(
		&'a mut self,
		tx: &'a mut crate::database::native::Transaction,
		decisions: bool,
	) -> BoxFuture<'a, Result<()>> {
		Box::pin(async move {
			for reads in std::mem::take(&mut self.pending_reads) {
				reads.write(tx).await?;
			}
			if decisions {
				let rows = Access::take_decisions(&mut self.pending_decisions);
				AuthorizationDecision::append_unrecorded(tx.as_mut(), &self.identity.tenant, rows)
					.await?;
			}
			Ok(())
		})
	}

	fn named(&self, error: Error) -> Error {
		let silent = (!self.denied)
			.then(|| self.unavailable_peers.first())
			.flatten();
		match (&error, silent) {
			(Error::ForbiddenBecause(_), Some(node)) => Error::NodeUnreachable {
				node: node.clone(),
				after_effect: false,
			},
			_ => error,
		}
	}
}

/// The outcome of one authorization check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
	Allowed,
	/// The Tenant's policy denied it.
	Denied,
	/// The Subnode read-only rule refused it, which no policy lifts.
	SubnodeReadOnly,
}

pub(crate) struct NativeAccess {
	access: Access,
}
// Native ORM readers and memory proofs share the same physical transaction.
// Keeping one owner also lets publication proofs retain the caller's locks.
impl std::ops::Deref for NativeAccess {
	type Target = Access;
	fn deref(&self) -> &Access {
		&self.access
	}
}
impl std::ops::DerefMut for NativeAccess {
	fn deref_mut(&mut self) -> &mut Access {
		&mut self.access
	}
}

impl NativeAccess {
	pub(crate) async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access.require(resource, action).await
	}

	pub fn set_context(&mut self, context: Value) {
		self.access.context = context;
	}

	/// Open an ordinary `NativeAccess` transaction under `outside` with a
	/// boxed `Send` future whose borrow ends at the closure boundary (ADR 0234).
	pub(crate) fn scoped_boxed_ordinary<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
		identity: &SubjectIdentity,
		work: impl for<'a> FnOnce(&'a mut Self, Within<'a, 'o>) -> BoxFuture<'a, Result<T>> + Send + 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup_store = store.clone();
		let setup_identity = identity.clone();
		let operation = move |opening: Opening| -> BoxFuture<'o, _> {
			Box::pin(async move {
				let mut access =
					match Access::open_with_lock(&opening, &setup_store, &setup_identity, false)
						.await
						.and_then(Access::into_native)
					{
						Ok(access) => access,
						Err(error) => {
							let disposed =
								!crate::database::native::is_unconfirmed_disposal(&error);
							return (Err(error), disposed);
						}
					};
				let outcome = work(&mut access, PhantomData).await;
				access.access.settle(outcome).await
			})
		};
		Box::pin(async move {
			let (value, starts) = crate::database::native::with_disposal_fence(
				outside,
				"NativeAccess::scoped",
				operation,
			)
			.await?;
			if let Some(starts) = starts {
				starts.after_commit(outside).await;
			}
			Ok(value.expect("ordinary NativeAccess::scoped_boxed_ordinary always opens"))
		})
	}

	pub fn resource(&self, kind: &str, id: impl ToString, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}

	pub async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access.decide(resource, action).await
	}

	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		self.access.finish(result).await
	}
	pub(crate) async fn rollback(self) -> Result<()> {
		let (tx, _starts) = self.access.tx.into_transaction();
		tx.rollback().await
	}
}

impl<'o> crate::database::native::Open<'o, Access> {
	/// End the authority with the outcome of its work, as [`Access::finish`]
	/// does, and start the queues it left on the same token.
	pub(crate) async fn finish<T>(self, outcome: Result<T>) -> Result<T> {
		self.finish_with(outcome).await.0
	}

	/// [`Self::finish`], for a caller that goes on with the token.
	pub(crate) async fn finish_with<T>(
		self,
		outcome: Result<T>,
	) -> (Result<T>, &'o mut aidash_application::OutsideTx) {
		let (ended, outside) = self
			.end(async move |access| access.settle(outcome).await)
			.await;
		let ended = match ended {
			Ok((value, starts)) => {
				if let Some(starts) = starts {
					starts.after_commit(outside).await;
				}
				Ok(value.expect("an authority that succeeded has a value"))
			}
			Err(error) => Err(error),
		};
		(ended, outside)
	}
}

impl Access {
	/// No check of any kind is in progress.
	pub(crate) fn reads_idle(&self) -> bool {
		self.checking_reads.is_idle()
	}

	pub(crate) fn output_visit(
		&self,
		grant: Uuid,
	) -> Option<aidash_application::authorization::visits::ReadVisit> {
		self.checking_reads.enter((
			self.node_id.clone(),
			grant,
			format!("remote:{}", self.authority_context()),
		))
	}
}

impl NativeAccess {
	pub(crate) fn tenant_transaction(&mut self) -> (&mut dyn TransactionExecutor, &str) {
		(self.access.tx.as_mut(), &self.access.identity.tenant)
	}
}

impl NativeAccess {
	pub(crate) fn remote_identity(&self) -> (&str, &str) {
		(&self.access.identity.tenant, &self.access.identity.subject)
	}
	pub(crate) fn reach(&self) -> crate::apps::federation::remote::services::wire::Reach {
		self.access.reach()
	}
	pub(crate) fn cached_remote_read(
		&self,
		run: Uuid,
	) -> Option<aidash_application::ports::federation::registry_reads::RemoteReads> {
		self.access.cached_remote_read(run)
	}
	pub(crate) fn remember_remote_read(
		&mut self,
		run: Uuid,
		reads: aidash_application::ports::federation::registry_reads::RemoteReads,
	) {
		self.access.remember_remote_read(run, reads);
	}
	pub(crate) fn peer_unavailable(&self, node: &str) -> bool {
		self.access.peer_unavailable(node)
	}
	pub(crate) fn mark_peer_unavailable(&mut self, node: &str) {
		self.access.mark_peer_unavailable(node);
	}
	pub(crate) fn skip_peer(&mut self, node: &str) {
		self.access.skip_peer(node);
	}
	pub(crate) fn peer_answered(&mut self, node: &str) {
		self.access.peer_answered(node);
	}
}

impl Access {
	/// How this authority asks other Nodes: through its transport, inside the
	/// distribution lock its transaction holds, so that a Node of this Deployment
	/// reached in process shares that lock and does not queue for it again (#751).
	pub(crate) fn reach(&self) -> crate::apps::federation::remote::services::wire::Reach {
		crate::apps::federation::remote::services::wire::Reach(
			self.wire.clone(),
			self.tx.distribution_hold(),
		)
	}
	pub(crate) fn cached_remote_read(
		&self,
		run: Uuid,
	) -> Option<aidash_application::ports::federation::registry_reads::RemoteReads> {
		self.remote_read_cache
			.get(&(run, self.authority_context()))
			.cloned()
	}
	pub(crate) fn remember_remote_read(
		&mut self,
		run: Uuid,
		reads: aidash_application::ports::federation::registry_reads::RemoteReads,
	) {
		// A refusal reached while a Node did not answer may be that Node's
		// silence, so it is asked again and not remembered (#751).
		if reads != aidash_application::ports::federation::registry_reads::RemoteReads::Visible
			&& !self.unavailable_peers.is_empty()
		{
			return;
		}
		self.remote_read_cache
			.insert((run, self.authority_context()), reads);
	}
	pub(crate) fn has_silent_peers(&self) -> bool {
		!self.unavailable_peers.is_empty()
	}
	pub(crate) fn peer_unavailable(&self, node: &str) -> bool {
		self.unavailable_peers.contains(node) || self.recently_silent(node)
	}
	/// A check met a Node that did not answer: now, or earlier in this authority,
	/// when it was not asked again. Each meeting counts for the call that made it.
	pub(crate) fn mark_peer_unavailable(&mut self, node: &str) {
		self.skip_peer(node);
		if let Some(silent) = self.silence_memory() {
			silent.note(&self.identity.tenant, node);
		}
	}
	/// The row being checked stops at a Node known to be silent, without asking
	/// it again. Unlike a mark, this does not extend the process's memory.
	pub(crate) fn skip_peer(&mut self, node: &str) {
		self.unavailable_peers.insert(node.into());
		self.silent_events += 1;
		self.silent_last = Some(node.into());
		self.row_silence.get_or_insert_with(|| node.into());
	}
	/// A Node answered, with a verdict or a refusal.
	pub(crate) fn peer_answered(&mut self, node: &str) {
		if let Some(silent) = self.wire.as_ref().map(|wire| &wire.silent) {
			silent.clear(&self.identity.tenant, node);
		}
	}
	/// The process's memory of silent Nodes, only for an authority that can ask
	/// another Node at all: one built without peers asks nobody, so it neither
	/// reads the memory nor blames a Node nobody asked (#751).
	fn silence_memory(
		&self,
	) -> Option<&crate::apps::federation::remote::services::wire::SilentNodes> {
		self.wire
			.as_ref()
			.filter(|wire| wire.runtime.is_some())
			.map(|wire| wire.silent.as_ref())
	}
	fn recently_silent(&self, node: &str) -> bool {
		self.lists
			&& self
				.silence_memory()
				.is_some_and(|silent| silent.recent(&self.identity.tenant, node))
	}
	/// A list loop's row begins.
	pub(crate) async fn classify_row(&mut self, outcome: Result<bool>) -> Result<RowVisibility> {
		match outcome {
			Ok(true) => Ok(RowVisibility::Visible),
			Ok(false) | Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
				Ok(match self.take_row_silence() {
					Some(node) => RowVisibility::Unconfirmed(node),
					None => RowVisibility::Hidden,
				})
			}
			Err(Error::NodeUnreachable { node, .. }) => {
				let resource =
					self.resource("node", &node, serde_json::json!({ "remote_node": node }));
				if self.decide(&resource, "federation.discover").await? {
					Ok(RowVisibility::Unconfirmed(node))
				} else {
					Ok(RowVisibility::Hidden)
				}
			}
			Err(error) => Err(error),
		}
	}

	pub(crate) fn begin_row(&mut self) {
		// A prior row may have cached a partial pass before a peer fell silent.
		// Recheck each following row under the same authority; the silence memory
		// avoids another network wait, but cannot authorize its dependencies.
		if !self.unavailable_peers.is_empty() {
			self.read_verdicts.clear();
			self.read_lookups.forget_passes();
			self.remote_read_cache.clear();
		}
		self.row_silence = None;
	}
	/// The Node the row being checked gave up on, if any.
	pub(crate) fn row_silence(&self) -> Option<String> {
		self.row_silence.clone()
	}
	/// The Node the row gave up on, after its check.
	pub(crate) fn take_row_silence(&mut self) -> Option<String> {
		self.row_silence.take()
	}
	/// Put back, or clear, the Node the row gave up on.
	pub(crate) fn set_row_silence(&mut self, node: Option<String>) {
		self.row_silence = node;
	}
}

impl Access {
	pub(crate) fn environment(&self) -> &Value {
		&self.environment
	}
}
impl NativeAccess {
	pub(crate) fn thread_context(&self) -> &Value {
		&self.access.context
	}
}

impl Access {
	/// How a Federation reference names the Node this authority serves: its
	/// address once the Node is known, the Deployment id before.
	pub(crate) fn node_reference(&self) -> &str {
		self.node_address.as_deref().unwrap_or(&self.node_id)
	}

	/// Read the same current policy environment used by worker inference decisions.
	pub(in crate::apps::identity) fn execution_node(&self) -> Option<&str> {
		self.environment["node_id"].as_str()
	}
}

impl Access {
	/// Owned recursion leases retain the current native credential and policy context key.
	pub(crate) fn authority_read_visit(
		&self,
		kind: &str,
		id: Uuid,
	) -> Option<aidash_application::authorization::visits::ReadVisit> {
		self.checking_reads.enter((
			self.node_id.clone(),
			id,
			format!("{kind}:{}", self.authority_context()),
		))
	}
}

#[path = "access/read_lookups.rs"]
pub(crate) mod read_lookups;

#[cfg(test)]
#[path = "access/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "access/read_recheck_tests.rs"]
mod read_recheck_tests;
