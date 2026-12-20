//! ADR 0231. A scope checks local order at monomorphization. Reopening a
//! scope cannot reset the physical executor's high-water mark.
#![allow(dead_code)] // Repository callers migrate in #2016 PRs 2–4.

mod resources;
use super::native::{SavepointMark, Transaction};
use crate::{Error, Result};
use reinhardt::db::backends::{Row, TransactionExecutor};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
pub(crate) use resources::{LockResource, Rank};
use std::{
	cell::RefCell,
	collections::BTreeMap,
	marker::PhantomData,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockMode {
	KeyShare,
	Share,
	NoKeyUpdate,
	Update,
}

impl LockMode {
	pub fn covers(self, required: Self) -> bool {
		self == Self::Update || required == Self::KeyShare || self == required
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
entities!(CardHeads => "card_id", Threads => "id", Tasks => "id",
    TaskExecutions => "id", Subnodes => "id", MemoryBankSettings => "bank_id",
    MemoryBanks => "id", MemoryParticipants => "id", MemoryUnits => "id",
    MemoryEngineJobs => "id", RunInboxHeads => "run_id");

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SortedIds<T>(Vec<T>);
impl<T: Ord> FromIterator<T> for SortedIds<T> {
	fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
		let mut keys: Vec<_> = iter.into_iter().collect();
		keys.sort_unstable();
		keys.dedup();
		Self(keys)
	}
}

pub(crate) struct LockProof<'tx, E, M> {
	owner: u64,
	id: Uuid,
	mark: SavepointMark,
	kind: PhantomData<&'tx (E, M)>,
}

impl<E: Entity, M: Mode> LockProof<'_, E, M> {
	pub fn id(&self) -> Uuid {
		self.id
	}
	pub fn require<N: Mode>(&self, tx: &mut Transaction, id: Uuid) -> Result<()> {
		let tracker = tx.lock_tracker();
		tracker.usable()?;
		if self.owner != tracker.id
			|| self.id != id
			|| !self.mark.valid()
			|| !M::MODE.covers(N::MODE)
		{
			return tracker.reject(E::RESOURCE);
		}
		Ok(())
	}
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

pub(crate) enum NonBlocking {
	Nowait,
	SkipLocked,
}
pub(crate) struct LockedTx<'tx, R> {
	tx: &'tx mut Transaction,
	rank: PhantomData<R>,
}
impl Transaction {
	pub(crate) fn lock_scope(&mut self) -> LockedTx<'_, Start> {
		LockedTx {
			tx: self,
			rank: PhantomData,
		}
	}
}
pub(crate) async fn lock_erased<E: Entity, M: Mode>(
	tx: &mut dyn TransactionExecutor,
	ids: SortedIds<Uuid>,
) -> Result<Vec<LockProof<'_, E, M>>> {
	acquire(tx, ids, None).await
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
pub(super) fn pending() -> Option<Request> {
	REQUEST
		.try_with(|slot| slot.borrow_mut().take())
		.ok()
		.flatten()
}

struct Receipt {
	owner: u64,
	mark: SavepointMark,
	ids: Vec<Uuid>,
}
type Reply = Arc<std::sync::OnceLock<Result<Receipt>>>;
pub(super) struct Request {
	resource: LockResource,
	ids: SortedIds<Uuid>,
	mode: LockMode,
	blocking: bool,
	reply: Reply,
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
		resource: E::RESOURCE,
		ids,
		mode: M::MODE,
		blocking,
		reply: reply.clone(),
	};
	let result = REQUEST
		.scope(
			RefCell::new(Some(request)),
			tx.fetch_all_generated(query.build(PostgresQueryBuilder), None),
		)
		.await;
	let receipt = Arc::into_inner(reply).and_then(|cell| cell.into_inner());
	if matches!(receipt, Some(Err(_))) {
		return Err(Error::LockOrderViolation);
	}
	result?;
	let receipt = receipt.ok_or(Error::LockOrderViolation)??;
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

#[derive(Clone, Default)]
pub(super) struct History(Arc<BTreeMap<(LockResource, Uuid), LockMode>>);

pub(super) static VIOLATIONS: AtomicU64 = AtomicU64::new(0);
pub(super) struct Tracker {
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
		let held = &self.history.0;
		for &id in &request.ids.0 {
			let key = (request.resource, id);
			let allowed = match held.get(&key) {
				Some(mode) => mode.covers(request.mode),
				None => {
					!request.blocking || held.last_key_value().is_none_or(|(last, _)| *last < key)
				}
			};
			if !allowed {
				let _ = request.reply.set(Err(Error::LockOrderViolation));
				return self.reject(request.resource);
			}
		}
		Ok(())
	}

	pub(super) fn record(
		&mut self,
		request: Request,
		rows: &[Row],
		mark: SavepointMark,
	) -> Result<()> {
		let mut ids = Vec::with_capacity(rows.len());
		for row in rows {
			let Ok(id) = row.get::<Uuid>("locked_id") else {
				let _ = request.reply.set(Err(Error::LockOrderViolation));
				return self.reject(request.resource);
			};
			Arc::make_mut(&mut self.history.0)
				.entry((request.resource, id))
				.or_insert(request.mode);
			ids.push(id);
		}
		let _ = request.reply.set(Ok(Receipt {
			owner: self.id,
			mark,
			ids,
		}));
		Ok(())
	}
}

#[cfg(test)]
mod tests;
