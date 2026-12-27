//! ADR 0256. A scope checks local order at monomorphization. Reopening a
//! scope cannot reset the physical executor's high-water mark.
#![allow(dead_code)] // Remaining repository callers migrate in #2016 PRs 3–4.

pub(crate) mod late;
pub(crate) mod queries;
mod resources;
#[cfg(any(test, debug_assertions))]
mod survey;
use super::native::{SavepointMark, Transaction};
use crate::{Error, Result};
pub(crate) use queries::{
	GatewayLock, advisory_xact_late, execute_built_row_update, execute_checked_child_insert_for,
	execute_checked_insert_for, execute_fresh_row_returning_optional,
	execute_insert_returning_optional, execute_ordered_update, execute_ordered_update_ids,
	execute_row_update, execute_table_dml, execute_update_returning_optional, gateway_found_late,
	gateway_rows, lock_event_keys, locked_ids, query_all_models, query_optional_columns,
};
pub use queries::{
	advisory_xact, advisory_xact_shared, execute_delete_for, execute_fresh_row,
	execute_insert_for_mode, execute_update_for, execute_update_for_mode, query_all, query_one,
	query_optional, scalar_all, scalar_one, scalar_optional, try_advisory_xact,
	try_advisory_xact_shared,
};
use reinhardt::db::backends::{Row, TransactionExecutor};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
pub use resources::{LockResource, Rank};
use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet},
	marker::PhantomData,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockKey {
	Int(i64),
	Text(String),
	Uuid(Uuid),
	Pair(Uuid, Uuid),
	Range(Uuid, i64, i64),
	All,
}

/// Declared weakest first. PostgreSQL's conflict sets nest in this order, so
/// a transaction that holds one mode is granted every weaker mode at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockMode {
	KeyShare,
	Share,
	NoKeyUpdate,
	Update,
}

impl LockMode {
	pub fn covers(self, required: Self) -> bool {
		self >= required
	}
	pub(crate) fn sql(self) -> LockType {
		match self {
			Self::KeyShare => LockType::KeyShare,
			Self::Share => LockType::Share,
			Self::NoKeyUpdate => LockType::NoKeyUpdate,
			Self::Update => LockType::Update,
		}
	}
}

mod sealed {
	pub trait Marker: 'static {}
}
pub(crate) trait Mode: sealed::Marker {
	const MODE: LockMode;
	const SQL: LockType;
}
macro_rules! modes {
    ($($name:ident),*) => {$(
        pub(crate) struct $name;
        impl sealed::Marker for $name {}
        impl Mode for $name {
            const MODE: LockMode = LockMode::$name;
            const SQL: LockType = LockType::$name;
        }
    )*}
}
modes!(KeyShare, Share, NoKeyUpdate, Update);

pub(crate) trait Level: sealed::Marker {
	const RANK: Rank;
}
pub(crate) struct Start;
impl sealed::Marker for Start {}
impl Level for Start {
	const RANK: Rank = Rank(0);
}

pub(crate) trait Entity: Level {
	const RESOURCE: LockResource;
	const KEY: &'static str;
	const TABLE: &'static str = Self::RESOURCE.name();
}
macro_rules! entities {
    ($($name:ident => $key:literal),*) => {$(
        pub(crate) struct $name;
        impl sealed::Marker for $name {}
        impl Level for $name {const RANK: Rank = LockResource::$name.rank();}
        impl Entity for $name {
            const RESOURCE: LockResource = LockResource::$name;
            const KEY: &'static str = $key;
        }
    )*}
}
entities!(CardHeads => "card_id", Threads => "id", AuthorizationThreads => "thread_id",
    AuthorizationRemoteGrants => "id", OauthConnections => "id", Tasks => "id",
    TaskExecutions => "id", Subnodes => "id", Messages => "id", HumanRequests => "id",
    Drives => "id", DriveEntries => "id", DriveIndexRequests => "id",
    DriveIndexBuilds => "id", DriveIndexInputs => "id",
    MemoryBanks => "id", MemoryTaskParticipants => "task_id",
    MemoryRunBindings => "run_id", MemoryParticipants => "id",
    SemanticIndexes => "thread_id", SemanticEntries => "id", SemanticPoints => "id",
    SemanticVectors => "id", MemoryJournalProofs => "id", MemoryRemoteReadGates => "grant_id",
    MemoryLearningEnrollments => "id", MemoryModelOperations => "id",
    MemoryModelAttempts => "id", SemanticRemoteOperations => "id", MemoryEngineJobs => "id",
    RunInboxHeads => "run_id");

#[derive(Debug, PartialEq, Eq)]
pub struct SortedIds<T>(Vec<T>);
impl<T: Ord> FromIterator<T> for SortedIds<T> {
	fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
		let mut keys: Vec<_> = iter.into_iter().collect();
		keys.sort_unstable();
		keys.dedup();
		Self(keys)
	}
}
impl<T> SortedIds<T> {
	pub fn new(iter: impl IntoIterator<Item = T>) -> Self
	where
		T: Ord,
	{
		iter.into_iter().collect()
	}
	pub fn as_slice(&self) -> &[T] {
		&self.0
	}
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
	pub fn iter(&self) -> std::slice::Iter<'_, T> {
		self.0.iter()
	}
}

pub(crate) struct LockProof<'tx, E, M> {
	owner: u64,
	id: Uuid,
	mark: SavepointMark,
	kind: PhantomData<&'tx (E, M)>,
}

/// Owned handle for a verified row lock carried across mutable `Lease` borrows.
/// Still bound at runtime to the owning physical transaction, entity ID,
/// savepoint mark, and PostgreSQL lock-mode lattice.
pub(crate) struct HeldProof<E, M> {
	owner: u64,
	id: Uuid,
	mark: SavepointMark,
	kind: PhantomData<(E, M)>,
}

impl<E: Entity, M: Mode> LockProof<'_, E, M> {
	pub fn id(&self) -> Uuid {
		self.id
	}
	pub fn into_held(self) -> HeldProof<E, M> {
		HeldProof {
			owner: self.owner,
			id: self.id,
			mark: self.mark,
			kind: PhantomData,
		}
	}
	pub fn require<N: Mode>(&self, tx: &mut Transaction, id: Uuid) -> Result<()> {
		require_proof::<E, M, N>(tx, self.owner, self.id, &self.mark, id)
	}
}

impl<E: Entity, M: Mode> HeldProof<E, M> {
	pub fn id(&self) -> Uuid {
		self.id
	}
	pub fn require<N: Mode>(&self, tx: &mut Transaction, id: Uuid) -> Result<()> {
		require_proof::<E, M, N>(tx, self.owner, self.id, &self.mark, id)
	}
}

fn require_proof<E: Entity, M: Mode, N: Mode>(
	tx: &mut Transaction,
	owner: u64,
	proof_id: Uuid,
	mark: &SavepointMark,
	id: Uuid,
) -> Result<()> {
	let tracker = tx.lock_tracker();
	tracker.usable()?;
	if owner != tracker.id || proof_id != id || !mark.valid() || !M::MODE.covers(N::MODE) {
		return tracker.reject(E::RESOURCE);
	}
	Ok(())
}

/// Read-only inspection of whether the current transaction already holds a
/// lock covering `required` on `(resource, key)`.
pub(crate) fn is_held(
	tx: &mut Transaction,
	resource: LockResource,
	key: &LockKey,
	required: LockMode,
) -> bool {
	tx.lock_tracker().history.holds(resource, key, required)
}

/// [`is_held`] for a caller that has only the erased executor of its
/// transaction: the `keys` whose lock does not cover `required` yet.
pub(crate) async fn not_held_in(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	required: LockMode,
) -> Result<Vec<LockKey>> {
	ask(tx, move |history| {
		keys.into_iter()
			.filter(|key| !history.holds(resource, key, required))
			.collect()
	})
	.await
}

/// Read-only inspection of whether this transaction inserted `key` as a new
/// uncommitted row via `execute_fresh_row` or `execute_checked_insert_for`.
pub(crate) fn is_created(tx: &mut Transaction, resource: LockResource, key: &LockKey) -> bool {
	tx.lock_tracker()
		.history
		.created
		.contains(&(resource, key.clone()))
}

#[cfg(test)]
pub(crate) fn set_production(tx: &mut Transaction, production: bool) {
	tx.lock_tracker().production = production;
}

/// Read-only inspection of whether `resource` is strictly below the current
/// transaction's high-water mark (so a late-discovered row must use `NOWAIT`).
pub(crate) fn below_high_water(
	tx: &mut Transaction,
	resource: LockResource,
	key: Option<&LockKey>,
) -> bool {
	let Some((last_res, last_key)) = tx.lock_tracker().history.last_committed() else {
		return false;
	};
	match key {
		Some(key) => (*last_res, last_key) > (resource, key),
		None => *last_res > resource,
	}
}

/// ADR 0256 section 1.8 for a row that only its caller's earlier reads could
/// name. `None` keeps the ordinary wait: every key is held already or follows
/// what this transaction holds. `Some` asks for a refusal instead of a wait,
/// because one key precedes a lock held now. The owner then gets `55P03`, rolls
/// back and starts over, so no caller may turn that error into a result.
///
/// Take a known row at its rank instead. This is not a way around the order.
pub(crate) fn late(
	tx: &mut Transaction,
	resource: LockResource,
	keys: &[LockKey],
) -> Option<NonBlocking> {
	tx.lock_tracker()
		.history
		.late(keys.iter().map(|key| (resource, key)))
}

/// Nonwaiting checks performed by the event gateway and statement trigger
/// in 0305_event_publication.sql. Neither takes the publication sequence.
pub(crate) enum LateGuard {
	EventKeys,
	AtomicGate,
}
impl LateGuard {
	pub fn targets(self) -> (&'static [LockResource], LockMode, NonBlocking) {
		use LockResource::*;
		match self {
			Self::EventKeys => (
				&[Tenants, NodeNames, Threads],
				LockMode::KeyShare,
				NonBlocking::Nowait,
			),
			Self::AtomicGate => (&[AtomicGate], LockMode::Share, NonBlocking::Nowait),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonBlocking {
	Nowait,
	SkipLocked,
}
pub(crate) struct LockedTx<'tx, R> {
	tx: &'tx mut Transaction,
	rank: PhantomData<R>,
}
/// [`late`] for a caller that has only the erased executor of its transaction.
pub(crate) async fn late_in(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: &[LockKey],
) -> Result<Option<NonBlocking>> {
	late_entries(tx, keys.iter().map(|key| (resource, key.clone())).collect()).await
}

async fn late_entries(
	tx: &mut dyn TransactionExecutor,
	entries: Vec<(LockResource, LockKey)>,
) -> Result<Option<NonBlocking>> {
	ask(tx, move |history| {
		history.late(entries.iter().map(|(resource, key)| (*resource, key)))
	})
	.await
}

/// Asks the tracker behind an erased executor what the transaction holds.
async fn ask<T: Send + Sync + 'static>(
	tx: &mut dyn TransactionExecutor,
	question: impl FnOnce(&History) -> T + Send + 'static,
) -> Result<T> {
	use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let answer = Arc::new(std::sync::OnceLock::new());
	let reply = answer.clone();
	let question = Question(Box::new(move |history| {
		let _ = reply.set(question(history));
	}));
	// The statement never reaches PostgreSQL: the tracker answers for it.
	let unsent = Query::select()
		.expr(Expr::value(1))
		.to_string(PostgresQueryBuilder);
	QUESTION
		.scope(
			RefCell::new(Some(question)),
			tx.fetch_optional(&unsent, vec![]),
		)
		.await?;
	Arc::into_inner(answer)
		.and_then(std::sync::OnceLock::into_inner)
		.ok_or(Error::LockOrderViolation)
}

/// Refuse an executor that no tracker watches, before any lock statement is
/// sent to it. [`Transaction`] is always tracked; an erased executor may not be.
async fn require_tracker(tx: &mut dyn TransactionExecutor) -> Result<()> {
	late_entries(tx, Vec::new()).await.map(|_| ())
}

impl Transaction {
	pub(crate) fn lock_scope(&mut self) -> LockedTx<'_, Start> {
		LockedTx {
			tx: self,
			rank: PhantomData,
		}
	}
}
/// Test probe for the tracker behind an erased executor. Production code locks
/// through [`Transaction`], whose executor is always tracked.
#[cfg(test)]
pub(crate) async fn lock_erased<E: Entity, M: Mode>(
	tx: &mut dyn TransactionExecutor,
	ids: SortedIds<Uuid>,
) -> Result<Vec<LockProof<'_, E, M>>> {
	acquire(tx, ids, None).await
}

/// Lock one entity row inside a transaction and return an owned proof handle.
pub(crate) async fn lock_one_held<E: Entity, M: Mode>(
	tx: &mut Transaction,
	id: Uuid,
) -> Result<Option<HeldProof<E, M>>> {
	let ids: SortedIds<Uuid> = [id].into_iter().collect();
	Ok(acquire::<E, M>(tx.as_mut(), ids, None)
		.await?
		.into_iter()
		.next()
		.map(LockProof::into_held))
}

impl<'tx, R: Level> LockedTx<'tx, R> {
	pub fn transaction(&mut self) -> &mut Transaction {
		self.tx
	}
	pub async fn lock<E: Entity, M: Mode>(
		self,
		ids: SortedIds<Uuid>,
	) -> Result<(LockedTx<'tx, E>, Vec<LockProof<'tx, E, M>>)> {
		const {
			assert!(R::RANK.0 <= E::RANK.0, "blocking lock inversion");
		}
		let proofs = acquire(self.tx.as_mut(), ids, None).await?;
		Ok((
			LockedTx {
				tx: self.tx,
				rank: PhantomData,
			},
			proofs,
		))
	}

	pub async fn try_escalate_nowait<E: Entity, M: Mode>(
		&mut self,
		ids: SortedIds<Uuid>,
		behavior: NonBlocking,
	) -> Result<Vec<LockProof<'tx, E, M>>> {
		acquire(self.tx.as_mut(), ids, Some(behavior)).await
	}
}

// Only the generated statement carries this metadata, including across a
// dyn executor. The task local lives for exactly one future, never holds
// transaction state, and is consumed before polling the driver.
tokio::task_local! {
	static REQUEST: RefCell<Option<Request>>;
}
tokio::task_local! {
	static QUESTION: RefCell<Option<Question>>;
}
/// What [`ask`] sends to the tracker behind an erased executor. The executor
/// answers it and sends no statement.
pub(super) struct Question(Box<dyn FnOnce(&History) + Send>);
impl Question {
	pub(super) fn answer(self, history: &History) {
		(self.0)(history);
	}
}
pub(super) fn question() -> Option<Question> {
	QUESTION
		.try_with(|slot| slot.borrow_mut().take())
		.ok()
		.flatten()
}
pub(super) fn pending() -> Option<Request> {
	REQUEST
		.try_with(|slot| slot.borrow_mut().take())
		.ok()
		.flatten()
}

#[derive(Clone, Debug)]
pub(super) struct RequestEntry {
	pub(super) resource: LockResource,
	pub(super) key: LockKey,
	pub(super) mode: LockMode,
}

#[derive(Clone, Debug)]
pub(crate) enum FreshInsert {
	Root,
	ChildOf(LockResource, LockKey),
	Checked,
}

struct Receipt {
	owner: u64,
	mark: SavepointMark,
	ids: Vec<Uuid>,
}
type Reply = Arc<std::sync::OnceLock<Result<Receipt>>>;
enum ReturnedKeys {
	Uuids(LockResource, LockMode, &'static str),
	Definitions,
}

pub(super) struct Request {
	entries: Vec<RequestEntry>,
	blocking: bool,
	proof_column: Option<&'static str>,
	returned_keys: Option<ReturnedKeys>,
	record_true_only: bool,
	record_if_affected: bool,
	fresh_insert: Option<FreshInsert>,
	reply: Reply,
}

async fn run_scoped<T, F>(request: Request, reply: Reply, fut: F) -> Result<(T, Option<Receipt>)>
where
	F: std::future::Future<Output = reinhardt::db::backends::error::Result<T>>,
{
	let result = REQUEST.scope(RefCell::new(Some(request)), fut).await;
	let receipt = Arc::into_inner(reply).and_then(|cell| cell.into_inner());
	if matches!(receipt, Some(Err(_))) {
		return Err(Error::LockOrderViolation);
	}
	let value = result?;
	let receipt = receipt.transpose()?;
	Ok((value, receipt))
}

async fn acquire<'tx, E: Entity, M: Mode>(
	tx: &mut dyn TransactionExecutor,
	ids: SortedIds<Uuid>,
	behavior: Option<NonBlocking>,
) -> Result<Vec<LockProof<'tx, E, M>>> {
	if ids.0.is_empty() {
		return Ok(Vec::new());
	}
	let mut query = Query::select();
	query
		.expr_as(Expr::col(Alias::new(E::KEY)), Alias::new("locked_id"))
		.from(Alias::new(E::TABLE))
		.and_where(Expr::col(Alias::new(E::KEY)).is_in(ids.0.iter().copied().map(Expr::value)))
		.order_by(Alias::new(E::KEY), Order::Asc)
		.lock(M::SQL);
	let blocking = behavior.is_none();
	if let Some(wait) = behavior {
		query.lock_behavior(match wait {
			NonBlocking::Nowait => LockBehavior::Nowait,
			NonBlocking::SkipLocked => LockBehavior::SkipLocked,
		});
	}
	let reply = Reply::default();
	let request = Request {
		entries: ids
			.0
			.into_iter()
			.map(|id| RequestEntry {
				resource: E::RESOURCE,
				key: LockKey::Uuid(id),
				mode: M::MODE,
			})
			.collect(),
		blocking,
		proof_column: Some("locked_id"),
		returned_keys: None,
		record_true_only: false,
		record_if_affected: false,
		fresh_insert: None,
		reply: reply.clone(),
	};
	require_tracker(tx).await?;
	let (_, receipt) = run_scoped(
		request,
		reply,
		tx.fetch_all_generated(query.build(PostgresQueryBuilder), None),
	)
	.await?;
	let receipt = receipt.ok_or(Error::LockOrderViolation)?;
	Ok(receipt
		.ids
		.into_iter()
		.map(|id| LockProof {
			owner: receipt.owner,
			id,
			mark: receipt.mark.clone(),
			kind: PhantomData,
		})
		.collect())
}

/// Retain the acquisition span even when disposal runs outside the request.
/// A savepoint clones the history, so rolling back to it ends only the
/// identity lock interval that began after that savepoint.
struct IdentityLock {
	span: tracing::Span,
	mode: LockMode,
	wait: std::time::Duration,
	acquired: std::time::Instant,
}

impl Drop for IdentityLock {
	fn drop(&mut self) {
		tracing::debug!(
			parent: &self.span,
			mode = ?self.mode,
			wait_us = self.wait.as_micros() as u64,
			held_us = self.acquired.elapsed().as_micros() as u64,
			"dashboard identity lock interval ended"
		);
	}
}

#[derive(Clone, Default)]
pub(super) struct History {
	identity_lock: Option<Arc<IdentityLock>>,
	held: Arc<BTreeMap<(LockResource, LockKey), LockMode>>,
	created: Arc<BTreeSet<(LockResource, LockKey)>>,
}

impl History {
	fn last_committed(&self) -> Option<(&LockResource, &LockKey)> {
		self.held
			.iter()
			.rev()
			.find(|(key, _)| !self.created.contains(*key))
			.map(|((res, key), _)| (res, key))
	}

	fn holds(&self, resource: LockResource, key: &LockKey, required: LockMode) -> bool {
		let pair = (resource, key.clone());
		self.created.contains(&pair)
			|| self
				.held
				.get(&pair)
				.is_some_and(|mode| mode.covers(required))
	}

	/// The same order `Tracker::check` enforces for a waiting request.
	fn late<'a>(
		&self,
		entries: impl IntoIterator<Item = (LockResource, &'a LockKey)>,
	) -> Option<NonBlocking> {
		let mut high = self
			.last_committed()
			.map(|(resource, key)| (*resource, key.clone()));
		for (resource, key) in entries {
			let pair = (resource, key.clone());
			if self.held.contains_key(&pair) || self.created.contains(&pair) {
				continue;
			}
			let follows = high.as_ref().is_none_or(|last| {
				if matches!(key, LockKey::All) {
					last.0 < resource
				} else {
					*last < pair
				}
			});
			if !follows {
				return Some(NonBlocking::Nowait);
			}
			high = Some(pair);
		}
		None
	}
}

/// Carries [`Error::LockOrderViolation`] through framework errors.
pub(crate) const VIOLATION_CODE: &str = "aidash_lock_order_violation";
pub(super) static VIOLATIONS: AtomicU64 = AtomicU64::new(0);
pub(super) struct Tracker {
	identity_wait: Option<(LockMode, std::time::Instant)>,
	id: u64,
	pub(super) history: History,
	poisoned: bool,
	#[cfg(test)]
	production: bool,
}

impl Default for Tracker {
	fn default() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(1);
		Self {
			id: NEXT.fetch_add(1, Ordering::Relaxed),
			identity_wait: None,
			history: History::default(),
			poisoned: false,
			#[cfg(test)]
			production: false,
		}
	}
}

impl Tracker {
	pub(super) fn usable(&self) -> Result<()> {
		if self.poisoned {
			Err(Error::LockOrderViolation)
		} else {
			Ok(())
		}
	}

	fn reject<T>(&mut self, resource: LockResource) -> Result<T> {
		self.poisoned = true;
		metrics::counter!("aidash_lock_order_violations_total", "resource" => resource.name())
			.increment(1);
		let total = VIOLATIONS.fetch_add(1, Ordering::Relaxed) + 1;
		tracing::error!(?resource, total, "database lock order violation");
		#[cfg(test)]
		let panic = !self.production;
		#[cfg(not(test))]
		let panic = cfg!(debug_assertions);
		assert!(!panic, "database lock order violation at {resource:?}");
		Err(Error::LockOrderViolation)
	}

	pub(super) fn check(&mut self, request: &Request) -> Result<()> {
		let held = &self.history.held;
		let created = &self.history.created;
		let mut high = self
			.history
			.last_committed()
			.map(|(resource, key)| (*resource, key.clone()));
		let exempt_fresh = match &request.fresh_insert {
			Some(FreshInsert::Root) => true,
			Some(FreshInsert::ChildOf(parent_res, parent_key)) => {
				created.contains(&(*parent_res, parent_key.clone()))
			}
			Some(FreshInsert::Checked) | None => false,
		};
		for entry in &request.entries {
			let key = (entry.resource, entry.key.clone());
			if exempt_fresh || created.contains(&key) {
				continue;
			}
			let allowed = if matches!(entry.key, LockKey::All) {
				match held.get(&key) {
					Some(mode) => mode.covers(entry.mode),
					None => {
						!request.blocking
							|| high.as_ref().is_none_or(|(res, _)| *res < entry.resource)
					}
				}
			} else {
				match held.get(&key) {
					Some(mode) => mode.covers(entry.mode),
					None => !request.blocking || high.as_ref().is_none_or(|last| *last < key),
				}
			};
			if !allowed {
				#[cfg(test)]
				let surveyed = !self.production;
				#[cfg(all(not(test), debug_assertions))]
				let surveyed = true;
				#[cfg(any(test, debug_assertions))]
				if surveyed && survey::note(entry.resource, &self.history) {
					continue;
				}
				let _ = request.reply.set(Err(Error::LockOrderViolation));
				return self.reject(entry.resource);
			}
			if !held.contains_key(&key)
				&& request.blocking
				&& high.as_ref().is_none_or(|last| *last < key)
			{
				high = Some(key);
			}
		}
		// Time the first identity lock through transaction disposal. The wait
		// includes the database round trip. Never emit the row key or SQL.
		self.identity_wait = None;
		if self.history.identity_lock.is_none()
			&& tracing::enabled!(tracing::Level::DEBUG)
			&& let Some(entry) = request
				.entries
				.iter()
				.find(|entry| entry.resource == LockResource::DashboardIdentities)
		{
			self.identity_wait = Some((entry.mode, std::time::Instant::now()));
		}
		Ok(())
	}

	fn record_identity_lock(&mut self) {
		if let Some((mode, started)) = self.identity_wait.take() {
			let acquired = std::time::Instant::now();
			self.history.identity_lock = Some(Arc::new(IdentityLock {
				span: tracing::Span::current(),
				mode,
				wait: acquired.duration_since(started),
				acquired,
			}));
		}
	}

	pub(super) fn record(
		&mut self,
		request: Request,
		rows: &[Row],
		mark: SavepointMark,
	) -> Result<()> {
		if request.record_true_only {
			let ok = rows
				.first()
				.and_then(|row| row.get::<bool>("locked_ok").ok())
				.unwrap_or(false);
			if !ok {
				let _ = request.reply.set(Ok(Receipt {
					owner: self.id,
					mark,
					ids: Vec::new(),
				}));
				return Ok(());
			}
		}
		if !rows.is_empty() && request.fresh_insert.is_none() {
			self.record_identity_lock();
		}
		let mut ids = Vec::new();
		if let Some(col) = request.proof_column {
			ids.reserve(rows.len());
			for row in rows {
				let Ok(id) = row.get::<Uuid>(col) else {
					let _ = request.reply.set(Err(Error::LockOrderViolation));
					let resource = request
						.entries
						.first()
						.map_or(LockResource::Threads, |entry| entry.resource);
					return self.reject(resource);
				};
				let resource = request
					.entries
					.first()
					.map_or(LockResource::Threads, |entry| entry.resource);
				let mode = request
					.entries
					.first()
					.map_or(LockMode::Share, |entry| entry.mode);
				Arc::make_mut(&mut self.history.held)
					.entry((resource, LockKey::Uuid(id)))
					.or_insert(mode);
				ids.push(id);
			}
		} else if let Some(ReturnedKeys::Definitions) = request.returned_keys {
			// A missing pin has no lock. Recording every requested key would
			// allow a later request to wait for it out of rank.
			for row in rows {
				let (Ok(id), Ok(version)) = (row.get::<String>("id"), row.get::<String>("version"))
				else {
					let _ = request.reply.set(Err(Error::LockOrderViolation));
					return self.reject(LockResource::Registry);
				};
				Arc::make_mut(&mut self.history.held)
					.entry((
						LockResource::Registry,
						LockKey::Text(format!("{id}@{version}")),
					))
					.or_insert(LockMode::Share);
			}
		} else if let Some(ReturnedKeys::Uuids(resource, mode, col)) = request.returned_keys {
			for row in rows {
				if let Ok(id) = row.get::<Uuid>(col) {
					let key = (resource, LockKey::Uuid(id));
					if !self.history.created.contains(&key)
						&& let Some(existing) = self.history.held.get(&key)
						&& !existing.covers(mode)
					{
						let _ = request.reply.set(Err(Error::LockOrderViolation));
						return self.reject(resource);
					}
					Arc::make_mut(&mut self.history.held)
						.entry(key)
						.or_insert(mode);
					ids.push(id);
				}
			}
		} else if request.record_if_affected && rows.is_empty() {
			// No row returned/affected by a guarded DML statement.
		} else if request.fresh_insert.is_some() {
			for entry in request.entries {
				Arc::make_mut(&mut self.history.created).insert((entry.resource, entry.key));
			}
		} else {
			for entry in request.entries {
				Arc::make_mut(&mut self.history.held)
					.entry((entry.resource, entry.key))
					.or_insert(entry.mode);
			}
		}
		let _ = request.reply.set(Ok(Receipt {
			owner: self.id,
			mark,
			ids,
		}));
		Ok(())
	}

	pub(super) fn record_affected(
		&mut self,
		request: Request,
		affected: u64,
		mark: SavepointMark,
	) -> Result<()> {
		if affected > 0 && request.fresh_insert.is_none() {
			self.record_identity_lock();
		}
		if !request.record_if_affected || affected > 0 {
			if request.fresh_insert.is_some() {
				for entry in request.entries {
					Arc::make_mut(&mut self.history.created).insert((entry.resource, entry.key));
				}
			} else {
				for entry in request.entries {
					Arc::make_mut(&mut self.history.held)
						.entry((entry.resource, entry.key))
						.or_insert(entry.mode);
				}
			}
		}
		let _ = request.reply.set(Ok(Receipt {
			owner: self.id,
			mark,
			ids: Vec::new(),
		}));
		Ok(())
	}

	pub(super) fn record_none(&mut self, request: Request, mark: SavepointMark) {
		let _ = request.reply.set(Ok(Receipt {
			owner: self.id,
			mark,
			ids: Vec::new(),
		}));
	}
}

#[cfg(test)]
mod tests;
