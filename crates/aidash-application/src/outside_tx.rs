//! Exclusive transaction and external I/O boundaries (ADR 0234).
pub mod drive_index;

use std::{
	cell::Cell,
	future::Future,
	marker::PhantomData,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
	},
	task::{Context, Poll},
	time::Duration,
};

/// Witness that an outer borrow `'o` outlives a callback borrow `'a`.
pub type Within<'a, 'o> = PhantomData<&'a &'o ()>;

/// A task root lends this capability for one operation at a time.
///
/// A transaction consumes the borrow until disposal. Its callback cannot
/// dispatch, open another transaction, or spawn a child on the same token.
///
/// ```compile_fail,E0500
/// use aidash_application::OutsideTx;
/// async fn dispatch(_: &mut OutsideTx) {}
/// async fn bad(token: &mut OutsideTx) {
///     token.exclusive(async || dispatch(token).await).await;
/// }
/// ```
/// ```compile_fail,E0500
/// use aidash_application::OutsideTx;
/// async fn bad(token: &mut OutsideTx) {
///     token.exclusive(async || token.exclusive(async || {}).await).await;
/// }
/// ```
/// ```compile_fail,E0499
/// use aidash_application::OutsideTx;
/// async fn dispatch(_: &mut OutsideTx) {}
/// async fn bad(token: &mut OutsideTx) {
///     let first = dispatch(token);
///     let second = dispatch(token);
///     first.await;
///     second.await;
/// }
/// ```
/// ```compile_fail
/// use aidash_application::OutsideTx;
/// let token = OutsideTx { marker: std::marker::PhantomData };
/// ```
/// ```compile_fail,E0277
/// fn needs_clone<T: Clone>() {}
/// needs_clone::<aidash_application::OutsideTx>();
/// ```
/// ```compile_fail,E0277
/// fn needs_default<T: Default>() {}
/// needs_default::<aidash_application::OutsideTx>();
/// ```
/// ```compile_fail,E0277
/// fn needs_send<T: Send>() {}
/// needs_send::<&aidash_application::OutsideTx>();
/// ```
/// ```compile_fail
/// use aidash_application::OutsideTx;
/// async fn escape() -> &'static mut OutsideTx {
///     OutsideTx::with_root(|_| {}, async |token| token).await
/// }
/// ```
pub struct OutsideTx {
	marker: PhantomData<Cell<()>>,
	owner: tracking::Owner,
	check: fn(&'static str),
	poisoned: Option<&'static str>,
	/// An operation that may have been dropped with its cleanup under way.
	unsettled: Option<&'static str>,
	stage: Arc<Stage>,
}

/// An open scope and the loan of the token that opened it: while it lives, its
/// task can neither open another transaction nor call out (ADR 0234).
///
/// ```
/// fn ended(outside: &mut aidash_application::OutsideTx) {
///     drop(outside.holding("scope"));
///     drop(outside.holding("the next one"));
/// }
/// ```
/// ```compile_fail,E0499
/// fn nested(outside: &mut aidash_application::OutsideTx) {
///     let scope = outside.holding("scope");
///     outside.may_leave("a call beside it");
///     drop(scope);
/// }
/// ```
pub struct Held<'o, T> {
	_outside: &'o mut OutsideTx,
	scope: T,
}

impl<T> Held<'_, T> {
	/// Give the token back while the scope is still open: to end the scope, or
	/// for an owner that holds the token for it again. `task-isolation` in
	/// `scripts/static_checks.py` lists every caller.
	pub fn into_unheld(self) -> T {
		self.scope
	}
}

impl<T> std::ops::Deref for Held<'_, T> {
	type Target = T;
	fn deref(&self) -> &T {
		&self.scope
	}
}

impl<T> std::ops::DerefMut for Held<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.scope
	}
}

/// What the loan of one token is used for right now, shared with the
/// [`Deadline`] that may end it.
#[derive(Default)]
struct Stage {
	step: AtomicU8,
	disposal: AtomicU64,
	stopping: AtomicBool,
}

static NEXT_DISPOSAL: AtomicU64 = AtomicU64::new(1);

impl Stage {
	const IDLE: u8 = 0;
	/// External I/O. Dropping it leaves nothing for this owner to dispose.
	const EXCHANGE: u8 = 1;
	/// An operation that must confirm its disposal, such as a transaction.
	const DISPOSING: u8 = 2;

	fn enter(&self, step: u8) -> Option<u64> {
		let disposal =
			(step == Self::DISPOSING).then(|| NEXT_DISPOSAL.fetch_add(1, Ordering::Relaxed));
		self.disposal
			.store(disposal.unwrap_or(0), Ordering::Release);
		self.step.store(step, Ordering::Release);
		disposal
	}

	fn leave(&self) {
		self.step.store(Self::IDLE, Ordering::Release);
		self.disposal.store(0, Ordering::Release);
	}

	fn disposing(&self) -> bool {
		self.step.load(Ordering::Acquire) == Self::DISPOSING
	}

	fn disposal(&self) -> Option<u64> {
		if !self.disposing() {
			return None;
		}
		let id = self.disposal.load(Ordering::Acquire);
		(id != 0).then_some(id)
	}

	fn exchanging(&self) -> bool {
		self.step.load(Ordering::Acquire) == Self::EXCHANGE
	}

	/// Whether a deadline is ending external I/O, which needs no disposal.
	fn ends_an_exchange(&self) -> bool {
		self.stopping.load(Ordering::Relaxed) && self.exchanging()
	}
}

/// The deadline of [`OutsideTx::deadline`] passed before the work finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadlineElapsed;

impl std::fmt::Display for DeadlineElapsed {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("deadline has elapsed")
	}
}

impl std::error::Error for DeadlineElapsed {}

/// A time limit for work on one [`OutsideTx`]; see [`OutsideTx::deadline`].
pub struct Deadline {
	limit: Duration,
	owner: tracking::Owner,
	stage: Arc<Stage>,
}

impl Deadline {
	/// Run `work`, which borrows the token this deadline was made from.
	pub async fn run<T>(
		self,
		work: impl Future<Output = T>,
	) -> std::result::Result<T, DeadlineElapsed> {
		/// How often a passed deadline looks again whether a transaction ended.
		const RECHECK: Duration = Duration::from_millis(10);
		let held = tracking::transactions(self.owner);
		let _limit = tracking::Limit::enter(
			self.owner,
			tokio::time::Instant::now() + self.limit,
			self.stage.clone(),
		);
		let mut work = Box::pin(work);
		let mut timer = Box::pin(tokio::time::sleep(self.limit));
		let mut elapsed = false;
		let finished = std::future::poll_fn(|cx| {
			if let Poll::Ready(output) = work.as_mut().poll(cx) {
				return Poll::Ready(Some(output));
			}
			while timer.as_mut().poll(cx).is_ready() {
				elapsed = true;
				if !self.stage.disposing() && tracking::transactions(self.owner) <= held {
					return Poll::Ready(None);
				}
				timer.as_mut().reset(tokio::time::Instant::now() + RECHECK);
			}
			if elapsed && !self.stage.disposing() && tracking::transactions(self.owner) <= held {
				return Poll::Ready(None);
			}
			Poll::Pending
		})
		.await;
		if finished.is_none() {
			self.stage.stopping.store(true, Ordering::Relaxed);
			drop(work);
			self.stage.stopping.store(false, Ordering::Relaxed);
		}
		finished.ok_or(DeadlineElapsed)
	}
}

/// Wait here when the deadline of the exchange that this task runs has
/// passed, so that the exchange does not go on to send. The database adapter
/// calls it after it ended a transaction: work that opened one inside an
/// exchange goes on in the same poll, before its [`Deadline`] can look again.
/// A transaction that a sibling task still holds keeps the [`Deadline`] waiting,
/// but does not let this task send.
pub async fn exchange_may_continue() {
	tracking::wait_for_disposal(tracking::current(), tracking::exchange_expired).await;
}

/// A root refused an operation because an earlier one ended without proof that
/// PostgreSQL let go of its transaction: the connection was lost or its
/// deadline passed. Only a fresh root can continue; the work may be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("OutsideTx cannot run {operation} after unconfirmed disposal of {prior}")]
pub struct UnconfirmedDisposal {
	operation: &'static str,
	prior: &'static str,
}

impl From<UnconfirmedDisposal> for crate::Error {
	fn from(refusal: UnconfirmedDisposal) -> Self {
		Self::TemporaryDatabase(Box::new(refusal))
	}
}

/// Keeps an execution owner's disposal fences alive across sequential
/// [`OutsideTx::with_root`] calls and releases owner-scoped fences when the
/// owner tears down.
pub struct OwnerScope {
	owner: tracking::Owner,
	_not_sync: PhantomData<Cell<()>>,
}

impl Drop for OwnerScope {
	fn drop(&mut self) {
		tracking::leave_owner(self.owner);
	}
}

/// One database transaction the current owner holds, whichever way its caller
/// opened it. A credential source or a Secret Store opens its own transaction
/// inside an exchange, where the loan does not know of it; a [`Deadline`] waits
/// for this one too, also when a child task of its work opened it. The database
/// adapter holds it from `BEGIN` until the transaction ended or its cleanup was
/// handed over.
pub struct OpenTransaction {
	owners: Vec<tracking::Owner>,
}

impl OpenTransaction {
	pub fn enter() -> Self {
		Self {
			owners: tracking::open_transaction(tracking::current()),
		}
	}
}

impl Drop for OpenTransaction {
	fn drop(&mut self) {
		tracking::close_transaction(&self.owners);
	}
}

/// The deadlines that cover a child about to be spawned. Read on the caller's
/// task, and entered on the child's.
pub(crate) struct CallerDeadlines(Vec<tracking::Caller>);

impl CallerDeadlines {
	pub(crate) fn current() -> Self {
		Self(tracking::limits_over(tracking::current()))
	}

	pub(crate) fn enter(self) -> impl Drop + Send {
		tracking::Child::enter(self.0)
	}
}

/// Attests to one in-flight physical disposal for an [`OutsideTx`] owner.
///
/// While activated and alive, the owner cannot issue a new root or dispatch.
/// Dropping it after physical disposal completes removes the fence (and the
/// registry entry once no fences or owner-scoped poisons remain).
pub struct DisposalFence {
	owner: tracking::Owner,
	operation: &'static str,
	active: bool,
	sibling: bool,
}

impl DisposalFence {
	/// An inactive fence of the same loan for the next transaction it opens, so
	/// that each one is fenced until its own disposal is confirmed.
	pub fn sibling(&self) -> Self {
		Self {
			owner: self.owner,
			operation: self.operation,
			active: false,
			sibling: true,
		}
	}

	/// Whether an earlier transaction of the loan already took a fence.
	pub fn is_sibling(&self) -> bool {
		self.sibling
	}

	/// Activate this fence for its owner. Idempotent when already active.
	pub fn activate(&mut self) {
		if !self.active {
			self.active = true;
			tracking::add_disposal(self.owner, self.operation);
		}
	}

	/// Confirm physical disposal completed and release this fence.
	pub fn confirm(self) {
		drop(self);
	}

	/// Convert an active disposal fence into an owner-scoped fence when the
	/// underlying physical channel closed without confirmation. Clears on
	/// [`OwnerScope`] teardown so the registry stays bounded.
	pub fn transfer_to_owner(mut self) {
		if self.active {
			self.active = false;
			tracking::transfer_disposal_to_owner(self.owner, self.operation);
		}
	}
}

impl Drop for DisposalFence {
	fn drop(&mut self) {
		if self.active {
			self.active = false;
			tracking::remove_disposal(self.owner);
		}
	}
}

struct OwnerPoll<F> {
	owner: tracking::Owner,
	_scope: OwnerScope,
	future: Pin<Box<F>>,
}

impl<F: Future> Future for OwnerPoll<F> {
	type Output = F::Output;

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		self.future.as_mut().poll(cx)
	}
}

struct PoisonOnDrop<'a, F: FnOnce() -> bool> {
	owner: tracking::Owner,
	poisoned: &'a mut Option<&'static str>,
	operation: &'static str,
	fence_owner: Option<F>,
	stage: &'a Stage,
	armed: bool,
}

impl<'a, F: FnOnce() -> bool> PoisonOnDrop<'a, F> {
	fn new(
		owner: tracking::Owner,
		poisoned: &'a mut Option<&'static str>,
		operation: &'static str,
		fence_owner: F,
		stage: &'a Stage,
	) -> Self {
		Self {
			owner,
			poisoned,
			operation,
			fence_owner: Some(fence_owner),
			stage,
			armed: true,
		}
	}

	fn disarm(&mut self) {
		self.armed = false;
		self.fence_owner = None;
	}
}

impl<F: FnOnce() -> bool> Drop for PoisonOnDrop<'_, F> {
	fn drop(&mut self) {
		if self.armed && !self.stage.ends_an_exchange() {
			*self.poisoned = Some(self.operation);
			if self.fence_owner.take().is_some_and(|check| check()) {
				tracking::poison_owner(self.owner, self.operation);
			}
		}
		self.stage.leave();
	}
}

struct ExclusivePoll<F> {
	owner: tracking::Owner,
	disposal: Option<u64>,
	future: Pin<Box<F>>,
}

impl<F: Future> Future for ExclusivePoll<F> {
	type Output = F::Output;

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		let _active = self
			.disposal
			.map(|id| tracking::ActiveDisposal::enter(self.owner, id));
		self.future.as_mut().poll(cx)
	}
}

impl OutsideTx {
	/// Establish an owner lifetime guard that keeps unconfirmed-disposal fences
	/// across sequential roots and cleans up owner-scoped fences on teardown.
	pub fn owner_scope() -> OwnerScope {
		let owner = tracking::enter_owner();
		OwnerScope {
			owner,
			_not_sync: PhantomData,
		}
	}

	/// Run `work` inside an owner lifetime scope bound to the current task or
	/// thread. Moving the suspended future onto another task panics on resume.
	pub fn with_owner<T>(work: impl Future<Output = T>) -> impl Future<Output = T> {
		let future = Box::pin(work);
		async move {
			let scope = Self::owner_scope();
			let owner = scope.owner;
			OwnerPoll {
				owner,
				_scope: scope,
				future,
			}
			.await
		}
	}

	/// Create an inactive disposal fence bound to this root's owner.
	pub fn disposal_fence(&self, operation: &'static str) -> DisposalFence {
		DisposalFence {
			owner: self.owner,
			operation,
			active: false,
			sibling: false,
		}
	}

	/// Run one call of a test on a token of its own, without a database check.
	/// `outside-tx-roots` refuses it outside tests.
	#[doc(hidden)]
	pub async fn test_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut Self) -> T) -> T {
		OutsideTx::with_owner(OutsideTx::with_root(|_| {}, work)).await
	}

	/// Only task execution roots may issue a loan. Supply the backend's
	/// strict open-transaction check, including at root issuance.
	pub async fn with_root<T>(
		check: fn(&'static str),
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> T,
	) -> T {
		let root = tracking::Root::enter();
		let mut token = Self {
			marker: PhantomData,
			owner: root.0,
			check,
			poisoned: None,
			unsettled: None,
			stage: Default::default(),
		};
		token.assert_current_task("OutsideTx root");
		// The wrappers of a root would each store this future again inline.
		Box::pin(work(&mut token)).await
	}

	/// Refuse `operation` with a value when an earlier operation on this root
	/// left its disposal unconfirmed. The caller only saw an ordinary error
	/// then, so fallible entry points report this instead of panicking;
	/// [`Self::assert_current_task`] still panics for misuse of the token.
	pub fn require_disposed(
		&self,
		operation: &'static str,
	) -> std::result::Result<(), UnconfirmedDisposal> {
		match self.poisoned {
			Some(prior) => Err(UnconfirmedDisposal { operation, prior }),
			None => Ok(()),
		}
	}

	/// Check at dispatch or transaction entry, including after deferred setup.
	#[track_caller]
	pub fn assert_current_task(&self, operation: &'static str) {
		if let Some(prior) = self.poisoned {
			panic!("OutsideTx cannot run {operation} after unconfirmed disposal of {prior}");
		}
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		(self.check)(operation);
	}

	/// Hold the loan through the entire operation, including cleanup.
	/// Dropping or unwinding before completion poisons this owner.
	/// Only the end of a [`Self::deadline`] may drop it and keep the owner. Once
	/// that deadline passed, no further exchange starts: this waits until the
	/// deadline drops it. See [`Self::deadline_passed`].
	pub async fn exclusive<T>(&mut self, work: impl AsyncFnOnce() -> T) -> T {
		let owner = self.owner;
		self.hold(
			Stage::EXCHANGE,
			"exclusive operation",
			|| true,
			async || {
				tracking::wait_for_disposal(owner, tracking::deadline_passed).await;
				(work().await, true)
			},
		)
		.await
	}

	/// Whether a [`Self::deadline`] over the current work, or over the work this
	/// task does a part of, has passed. Work that
	/// recorded what it is about to send takes that record back when it has,
	/// because the exchange will not start.
	pub fn deadline_passed(&self) -> bool {
		tracking::deadline_passed(self.owner)
	}

	/// Whether this owner may start another operation. It may not once an
	/// operation ended without confirming its cleanup: then the outcome is
	/// unknown and only a new owner may look at it.
	pub fn is_usable(&self) -> bool {
		self.poisoned.is_none()
	}

	/// Stop this owner from starting another operation, because `operation` ended
	/// without confirming its cleanup. For a guard that borrows the token beyond
	/// the call that opened it; [`Self::exclusive_checked`] does this by itself.
	pub fn poison(&mut self, operation: &'static str) {
		self.poisoned = Some(operation);
	}

	/// Keep the token out of use while `scope` has its transaction open. For a
	/// scope that a port opened without a lifetime for the token.
	pub fn holding<T>(&mut self, scope: T) -> Held<'_, T> {
		self.may_leave("a held scope");
		Held {
			_outside: self,
			scope,
		}
	}

	/// Say that `operation` lends the token to a guard, which may be dropped
	/// before it ended its transaction, as an early return does. The next
	/// operation then waits for the cleanup; see [`Self::settle`].
	pub fn may_leave(&mut self, operation: &'static str) {
		self.unsettled = Some(operation);
	}

	/// Wait until every transaction this owner dropped is confirmed closed. An
	/// owner whose cleanup is not confirmed in time may not go on.
	pub async fn settle(&mut self) -> std::result::Result<(), UnconfirmedDisposal> {
		/// A rollback takes one round trip. One that takes longer than this has
		/// lost its connection.
		const LIMIT: Duration = Duration::from_secs(5);
		const RECHECK: Duration = Duration::from_millis(5);
		if let Some(operation) = self.unsettled {
			let end = tokio::time::Instant::now() + LIMIT;
			while tracking::disposing(self.owner) {
				if tokio::time::Instant::now() >= end {
					self.poisoned = Some(operation);
					break;
				}
				tokio::time::sleep(RECHECK).await;
			}
			// A cleanup whose connection was lost is handed to the owner
			// instead of being confirmed.
			if tracking::owner_fenced(self.owner) {
				self.poisoned = Some(operation);
			}
			self.unsettled = None;
		}
		self.require_disposed("the next operation")
	}

	/// Lets a loop go on with its next item after `error`, or ends it with that
	/// error if this owner may not start another operation.
	pub fn continue_after<E>(&self, error: E) -> std::result::Result<(), E> {
		if self.is_usable() { Ok(()) } else { Err(error) }
	}

	/// Limit work on this token to `limit`, and keep the token usable after.
	///
	/// ```ignore
	/// let answer = outside.deadline(limit).run(provider.infer(outside, request)).await;
	/// ```
	///
	/// `tokio::time::timeout` drops the work wherever it stands, which poisons
	/// this owner, so its caller could not record the outcome. A deadline ends
	/// external I/O at once and starts none after it passed. It lets a
	/// transaction, or any other operation with a disposal to confirm, finish
	/// first; see [`OpenTransaction`].
	pub fn deadline(&self, limit: Duration) -> Deadline {
		Deadline {
			limit,
			owner: self.owner,
			stage: self.stage.clone(),
		}
	}

	/// Hold the loan for a named operation and keep this owner poisoned if the
	/// future is dropped, unwinds, or fails to confirm disposal (`false`).
	pub async fn exclusive_disposing<T>(
		&mut self,
		operation: &'static str,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		self.exclusive_disposing_checked(operation, || true, work)
			.await
	}

	/// Hold the loan for a named operation, consulting `should_fence_owner` on
	/// unconfirmed disposal so backends that transferred an active
	/// [`DisposalFence`] rely on that fence instead of outliving cleanup.
	pub async fn exclusive_disposing_checked<T>(
		&mut self,
		operation: &'static str,
		should_fence_owner: impl FnOnce() -> bool,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		self.hold(Stage::DISPOSING, operation, should_fence_owner, work)
			.await
	}

	/// End a transaction that a guard kept open on this token, or run a whole
	/// one beside those a Cross-Cell plan keeps open. `work` says whether its connection was confirmed closed. Once `work` started, a
	/// commit may have reached PostgreSQL, so dropping it here poisons this
	/// owner, unlike a guard dropped before that; see [`Self::may_leave`].
	pub async fn close<T>(
		&mut self,
		operation: &'static str,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		// The transaction's own fence already holds the owner.
		self.run_held(Stage::DISPOSING, operation, || false, work)
			.await
	}

	async fn hold<T>(
		&mut self,
		step: u8,
		operation: &'static str,
		should_fence_owner: impl FnOnce() -> bool,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		// A refusal poisons the token, which the assertion below reports.
		let _ = self.settle().await;
		self.assert_current_task(operation);
		self.run_held(step, operation, should_fence_owner, work)
			.await
	}

	async fn run_held<T>(
		&mut self,
		step: u8,
		operation: &'static str,
		should_fence_owner: impl FnOnce() -> bool,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		let owner = self.owner;
		let disposal = self.stage.enter(step);
		let mut guard = PoisonOnDrop::new(
			owner,
			&mut self.poisoned,
			operation,
			should_fence_owner,
			&self.stage,
		);
		let (output, disposed) = ExclusivePoll {
			owner,
			disposal,
			future: Box::pin(work()),
		}
		.await;
		if disposed {
			guard.disarm();
		}
		output
	}

	/// Forward the backend's open-transaction check to an isolated child root.
	pub(crate) fn root_check(&self) -> fn(&'static str) {
		self.check
	}
}

pub(crate) use tracking::{join_child, join_children};

mod tracking {
	use std::{
		cell::RefCell,
		collections::{HashMap, HashSet},
		future::Future,
		sync::{
			Arc, LazyLock, Mutex, Weak,
			atomic::{AtomicU64, Ordering},
		},
	};
	#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
	pub(super) enum Owner {
		Task(tokio::task::Id),
		Thread(std::thread::ThreadId),
	}
	pub(super) fn current() -> Owner {
		tokio::task::try_id()
			.map(Owner::Task)
			.unwrap_or_else(|| Owner::Thread(std::thread::current().id()))
	}

	thread_local! {
		static ACTIVE_DISPOSALS: RefCell<Vec<(Owner, u64)>> = const { RefCell::new(Vec::new()) };
	}

	/// Records that `owner`'s specific disposal future `id` is currently being polled
	/// on this OS thread, so sibling futures on the same task do not inherit it.
	pub(super) struct ActiveDisposal;

	impl ActiveDisposal {
		pub(super) fn enter(owner: Owner, id: u64) -> Self {
			ACTIVE_DISPOSALS.with(|stack| stack.borrow_mut().push((owner, id)));
			Self
		}
	}

	impl Drop for ActiveDisposal {
		fn drop(&mut self) {
			ACTIVE_DISPOSALS.with(|stack| {
				stack.borrow_mut().pop();
			});
		}
	}

	fn active_disposal_for(owner: Owner) -> Option<u64> {
		ACTIVE_DISPOSALS.with(|stack| {
			stack
				.borrow()
				.iter()
				.rev()
				.find_map(|&(active_owner, id)| (active_owner == owner).then_some(id))
		})
	}

	/// Who is awaiting a child task in `State::joining`.
	#[derive(Debug, Clone, Copy, Eq, PartialEq)]
	enum Waiter {
		/// An ordinary (non-disposal) join on `Owner`. Propagates an enclosing
		/// ancestor's disposal through nested joins, but never satisfies a
		/// disposal owned by `Owner` itself.
		Task(Owner),
		/// A join polled directly inside `Owner`'s specific disposal future `u64`.
		Disposal(Owner, u64),
	}

	#[derive(Debug)]
	struct PoisonEntry {
		operation: &'static str,
		disposals: usize,
		owner_fenced: bool,
	}

	// Task locals alone miss sibling futures polled by the same task. Keep
	// unconfirmed-disposal fences past Root::drop until either every active
	// DisposalFence completes or the enclosing OwnerScope tears down.
	#[derive(Default)]
	struct State {
		active: HashSet<Owner>,
		owner_scopes: HashMap<Owner, usize>,
		poisoned: HashMap<Owner, PoisonEntry>,
		transactions: HashMap<Owner, Transactions>,
		limits: HashMap<Owner, Vec<Arc<Limited>>>,
		/// The callers whose deadline covers a child task.
		callers: HashMap<Owner, Vec<Caller>>,
		joining: HashMap<Owner, (u64, Waiter)>,
	}

	/// The open transactions of one owner.
	#[derive(Default)]
	struct Transactions {
		/// Those the owner opened itself. They decide whether it may send.
		own: usize,
		/// Those and the ones of its children. A deadline waits for all of them.
		all: usize,
	}

	impl State {
		/// `owner` and the callers whose deadline still covers it.
		fn covering(&self, owner: Owner) -> Vec<Owner> {
			let callers = self.callers.get(&owner).into_iter().flatten();
			let callers = callers.filter(|caller| caller.limits().next().is_some());
			std::iter::once(owner)
				.chain(callers.map(|caller| caller.owner))
				.collect()
		}

		/// Whether `caller`'s active disposal `disposal` is waiting on `child`,
		/// directly or through nested joins of intermediate children.
		fn waits_for_disposal(&self, caller: Owner, disposal: u64, mut child: Owner) -> bool {
			for _ in 0..self.joining.len() {
				let Some(&(_, waiter)) = self.joining.get(&child) else {
					break;
				};
				match waiter {
					Waiter::Disposal(owner, id) => {
						if owner == caller {
							return id == disposal;
						}
						child = owner;
					}
					Waiter::Task(owner) => {
						if owner == caller {
							return false;
						}
						child = owner;
					}
				}
			}
			false
		}

		/// Whether a deadline over `owner` has passed and `stops` its next exchange.
		/// `stops` is told whether the deadline is a caller's.
		fn passed(&self, owner: Owner, stops: impl Fn(&Limited, bool) -> bool) -> bool {
			let now = tokio::time::Instant::now();
			let mut own = self.limits.get(&owner).into_iter().flatten();
			let mut callers = self.callers.get(&owner).into_iter().flatten();
			own.any(|limit| limit.until <= now && stops(limit, false))
				|| callers.any(|caller| {
					caller.limits().any(|limit| {
						limit.until <= now
							&& stops(&limit, true)
							&& !limit.stage.disposal().is_some_and(|disposal| {
								self.waits_for_disposal(caller.owner, disposal, owner)
							})
					})
				})
		}
	}

	static JOINED: tokio::sync::Notify = tokio::sync::Notify::const_new();
	static NEXT_JOIN: AtomicU64 = AtomicU64::new(1);

	struct JoinGuard {
		id: u64,
		children: Vec<Owner>,
		registered: Option<Waiter>,
	}

	impl JoinGuard {
		fn new(ids: impl IntoIterator<Item = tokio::task::Id>) -> Self {
			Self {
				id: NEXT_JOIN.fetch_add(1, Ordering::Relaxed),
				children: ids.into_iter().map(Owner::Task).collect(),
				registered: None,
			}
		}

		fn sync(&mut self) {
			if self.children.is_empty() {
				return;
			}
			let parent = current();
			let desired = active_disposal_for(parent)
				.map_or(Waiter::Task(parent), |id| Waiter::Disposal(parent, id));
			if self.registered == Some(desired) {
				return;
			}
			let mut state = lock();
			for &child in &self.children {
				match state.joining.get_mut(&child) {
					Some((id, waiter)) if *id == self.id => *waiter = desired,
					None => {
						state.joining.insert(child, (self.id, desired));
					}
					Some(_) => {}
				}
			}
			self.registered = Some(desired);
			drop(state);
			JOINED.notify_waiters();
		}
	}

	impl Drop for JoinGuard {
		fn drop(&mut self) {
			if self.registered.is_none() {
				return;
			}
			let mut state = lock();
			for &child in &self.children {
				if state
					.joining
					.get(&child)
					.is_some_and(|(id, _)| *id == self.id)
				{
					state.joining.remove(&child);
				}
			}
		}
	}

	pub(crate) async fn join_child<F: Future>(id: tokio::task::Id, future: F) -> F::Output {
		join_children([id], future).await
	}

	// Track the specific polled disposal context on each poll and remove the
	// dependency as soon as this join future completes or is dropped by select!.
	pub(crate) async fn join_children<F: Future>(
		ids: impl IntoIterator<Item = tokio::task::Id>,
		future: F,
	) -> F::Output {
		let mut guard = JoinGuard::new(ids);
		let mut future = std::pin::pin!(future);
		std::future::poll_fn(|cx| {
			guard.sync();
			future.as_mut().poll(cx)
		})
		.await
	}

	// A disposal can join a child, or a covering deadline can end, after the
	// child reached this gate. Enable the waiter before checking so concurrent
	// notifications cannot be missed.
	pub(super) async fn wait_for_disposal(owner: Owner, expired: fn(Owner) -> bool) {
		loop {
			let mut joined = std::pin::pin!(JOINED.notified());
			joined.as_mut().enable();
			if !expired(owner) {
				return;
			}
			joined.await;
		}
	}

	/// A task that works under deadlines, as one of its children knows it. The
	/// child is held to those that covered it from the start, while they last.
	#[derive(Clone)]
	pub(super) struct Caller {
		owner: Owner,
		limits: Vec<Weak<Limited>>,
	}
	impl Caller {
		fn limits(&self) -> impl Iterator<Item = Arc<Limited>> {
			self.limits.iter().filter_map(Weak::upgrade)
		}
	}

	/// Keeps the callers of a child task known while it runs.
	pub(super) struct Child(Option<Owner>);
	impl Child {
		pub(super) fn enter(callers: Vec<Caller>) -> Self {
			if callers.is_empty() {
				return Self(None);
			}
			let owner = current();
			lock().callers.insert(owner, callers);
			Self(Some(owner))
		}
	}
	impl Drop for Child {
		fn drop(&mut self) {
			if let Some(owner) = self.0 {
				lock().callers.remove(&owner);
			}
		}
	}

	/// The deadlines that hold for `owner` now: its own and those of its callers.
	pub(super) fn limits_over(owner: Owner) -> Vec<Caller> {
		let state = lock();
		let own = state.limits.get(&owner).map(|limits| Caller {
			owner,
			limits: limits.iter().map(Arc::downgrade).collect(),
		});
		let callers = state.callers.get(&owner).into_iter().flatten();
		own.into_iter()
			.chain(
				callers
					.filter(|caller| caller.limits().next().is_some())
					.cloned(),
			)
			.collect()
	}

	/// A deadline over the work of one owner.
	struct Limited {
		until: tokio::time::Instant,
		/// The transactions that the owner itself held before the work began.
		held: usize,
		stage: Arc<super::Stage>,
	}

	/// Keeps a deadline known while its work runs. Nested ones end in order.
	pub(super) struct Limit(Owner);
	impl Limit {
		pub(super) fn enter(
			owner: Owner,
			until: tokio::time::Instant,
			stage: Arc<super::Stage>,
		) -> Self {
			let mut state = lock();
			let held = state.transactions.get(&owner).map_or(0, |open| open.own);
			let limited = Arc::new(Limited { until, held, stage });
			state.limits.entry(owner).or_default().push(limited);
			Self(owner)
		}
	}
	impl Drop for Limit {
		fn drop(&mut self) {
			let mut state = lock();
			if let Some(limits) = state.limits.get_mut(&self.0) {
				limits.pop();
				if limits.is_empty() {
					state.limits.remove(&self.0);
				}
			}
			drop(state);
			JOINED.notify_waiters();
		}
	}

	pub(super) fn deadline_passed(owner: Owner) -> bool {
		lock().passed(owner, |_, _| true)
	}

	/// Whether an exchange of `owner` runs past its deadline and `owner` itself
	/// holds no transaction to end first. One that a sibling holds does not count:
	/// the deadline waits for it, and `owner` still may not send. A caller's
	/// deadline holds whatever the caller does meanwhile, because it may only wait
	/// for `owner`, except while it confirms a disposal ([`deadline_passed`]).
	pub(super) fn exchange_expired(owner: Owner) -> bool {
		let state = lock();
		let own = state.transactions.get(&owner).map_or(0, |open| open.own);
		state.passed(owner, |limit, caller| {
			if caller {
				own == 0
			} else {
				own <= limit.held && limit.stage.exchanging()
			}
		})
	}

	static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

	fn lock() -> std::sync::MutexGuard<'static, State> {
		STATE
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	pub(super) fn transactions(owner: Owner) -> usize {
		lock().transactions.get(&owner).map_or(0, |open| open.all)
	}

	/// Count one transaction for `owner` and the callers it works for, and
	/// return all of them, `owner` first, for [`close_transaction`].
	pub(super) fn open_transaction(owner: Owner) -> Vec<Owner> {
		let mut state = lock();
		let owners = state.covering(owner);
		for (index, owner) in owners.iter().enumerate() {
			let open = state.transactions.entry(*owner).or_default();
			open.all += 1;
			open.own += usize::from(index == 0);
		}
		owners
	}

	pub(super) fn close_transaction(owners: &[Owner]) {
		let mut state = lock();
		for (index, owner) in owners.iter().enumerate() {
			if let Some(open) = state.transactions.get_mut(owner) {
				open.all -= 1;
				open.own -= usize::from(index == 0);
				if open.all == 0 {
					state.transactions.remove(owner);
				}
			}
		}
	}

	pub(super) fn enter_owner() -> Owner {
		let owner = current();
		*lock().owner_scopes.entry(owner).or_default() += 1;
		owner
	}

	pub(super) fn leave_owner(owner: Owner) {
		let mut state = lock();
		let Some(count) = state.owner_scopes.get_mut(&owner) else {
			return;
		};
		*count -= 1;
		if *count == 0 {
			state.owner_scopes.remove(&owner);
			if let Some(entry) = state.poisoned.get_mut(&owner) {
				entry.owner_fenced = false;
				if entry.disposals == 0 {
					state.poisoned.remove(&owner);
				}
			}
		}
	}

	pub(super) fn poison_owner(owner: Owner, operation: &'static str) {
		let mut state = lock();
		if state.owner_scopes.get(&owner).copied().unwrap_or(0) == 0 {
			return;
		}
		state
			.poisoned
			.entry(owner)
			.and_modify(|entry| entry.owner_fenced = true)
			.or_insert(PoisonEntry {
				operation,
				disposals: 0,
				owner_fenced: true,
			});
	}

	pub(super) fn add_disposal(owner: Owner, operation: &'static str) {
		let mut state = lock();
		state
			.poisoned
			.entry(owner)
			.and_modify(|entry| entry.disposals += 1)
			.or_insert(PoisonEntry {
				operation,
				disposals: 1,
				owner_fenced: false,
			});
	}

	/// Whether a dropped transaction of `owner` still awaits its confirmation.
	pub(super) fn disposing(owner: Owner) -> bool {
		lock()
			.poisoned
			.get(&owner)
			.is_some_and(|entry| entry.disposals > 0)
	}

	/// Whether a cleanup of `owner` ended without a confirmation.
	pub(super) fn owner_fenced(owner: Owner) -> bool {
		lock()
			.poisoned
			.get(&owner)
			.is_some_and(|entry| entry.owner_fenced)
	}

	pub(super) fn remove_disposal(owner: Owner) {
		let mut state = lock();
		if let Some(entry) = state.poisoned.get_mut(&owner) {
			entry.disposals = entry.disposals.saturating_sub(1);
			if entry.disposals == 0 && !entry.owner_fenced {
				state.poisoned.remove(&owner);
			}
		}
	}

	pub(super) fn transfer_disposal_to_owner(owner: Owner, operation: &'static str) {
		let mut state = lock();
		let has_owner = state.owner_scopes.get(&owner).copied().unwrap_or(0) > 0;
		if let Some(entry) = state.poisoned.get_mut(&owner) {
			entry.disposals = entry.disposals.saturating_sub(1);
			if has_owner {
				entry.owner_fenced = true;
			}
			if entry.disposals == 0 && !entry.owner_fenced {
				state.poisoned.remove(&owner);
			}
		} else if has_owner {
			state.poisoned.insert(
				owner,
				PoisonEntry {
					operation,
					disposals: 0,
					owner_fenced: true,
				},
			);
		}
	}

	#[cfg(test)]
	pub(super) fn is_poisoned(owner: Owner) -> bool {
		lock().poisoned.contains_key(&owner)
	}

	#[cfg(test)]
	pub(super) fn has_owner_scope(owner: Owner) -> bool {
		lock().owner_scopes.contains_key(&owner)
	}

	#[cfg(test)]
	pub(super) fn is_active(owner: Owner) -> bool {
		lock().active.contains(&owner)
	}

	pub(super) struct Root(pub(super) Owner);
	impl Root {
		pub(super) fn enter() -> Self {
			let owner = current();
			let mut state = lock();
			assert!(
				state.owner_scopes.get(&owner).copied().unwrap_or(0) > 0,
				"OutsideTx::with_root requires an active OutsideTx::with_owner or owner_scope"
			);
			if let Some(prior) = state.poisoned.get(&owner).map(|entry| entry.operation) {
				panic!("OutsideTx cannot issue root after unconfirmed disposal of {prior}");
			}
			let inserted = state.active.insert(owner);
			assert!(inserted, "duplicate OutsideTx root");
			Self(owner)
		}
	}
	impl Drop for Root {
		fn drop(&mut self) {
			lock().active.remove(&self.0);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every `async fn` between a root and its spawn stores its argument more
	/// than once, so a root that held its work inline grew at each of them.
	#[test]
	fn a_root_stays_small_whatever_its_work_holds() {
		let root = OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |_outside| {
				let held = std::hint::black_box([0_u8; 64 * 1024]);
				tokio::task::yield_now().await;
				std::hint::black_box(&held);
			},
		));
		assert!(size_of_val(&root) < 4 * 1024, "{}", size_of_val(&root));
	}

	/// A guard dropped by an early return leaves its cleanup under way. The
	/// token stays usable, and its next operation starts after that cleanup.
	#[tokio::test(start_paused = true)]
	async fn the_next_operation_waits_for_a_dropped_guard() {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				let mut fence = outside.disposal_fence("guard");
				outside.may_leave("guard");
				fence.activate();
				let cleanup = async {
					tokio::time::sleep(Duration::from_millis(50)).await;
					fence.confirm();
				};
				let started = tokio::time::Instant::now();
				let next = async {
					outside.exclusive(async || {}).await;
					started.elapsed()
				};
				let (waited, ()) = futures_util::future::join(next, cleanup).await; // allow-same-task-mux: the cleanup is not a database exchange
				assert!(waited >= Duration::from_millis(50), "{waited:?}");
				assert!(outside.is_usable());
			},
		))
		.await;
	}

	/// A cleanup that lost its connection is handed to the owner, not confirmed.
	#[tokio::test]
	async fn a_transferred_cleanup_ends_the_owner() {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				let mut fence = outside.disposal_fence("guard");
				outside.may_leave("guard");
				fence.activate();
				fence.transfer_to_owner();
				assert!(outside.settle().await.is_err());
				assert!(!outside.is_usable());
			},
		))
		.await;
	}

	/// A commit that was cancelled may have reached the database.
	#[tokio::test(start_paused = true)]
	async fn a_cancelled_close_ends_the_owner() {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				outside.may_leave("guard");
				let close = outside.close("guard", async || {
					std::future::pending::<()>().await;
					((), true)
				});
				let cancelled = tokio::time::timeout(Duration::from_millis(1), close).await;
				assert!(cancelled.is_err());
				assert!(!outside.is_usable());
				assert!(outside.settle().await.is_err());
			},
		))
		.await;
	}

	/// Without a confirmation the owner may not go on.
	#[tokio::test(start_paused = true)]
	async fn an_unconfirmed_cleanup_ends_the_owner() {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				let mut fence = outside.disposal_fence("guard");
				outside.may_leave("guard");
				fence.activate();
				assert!(outside.settle().await.is_err());
				assert!(!outside.is_usable());
				fence.confirm();
			},
		))
		.await;
	}
	use futures_util::FutureExt;
	use std::{panic::AssertUnwindSafe, sync::atomic::AtomicUsize};

	#[tokio::test]
	async fn a_cancelled_or_panicking_root_releases_issuance() {
		OutsideTx::with_owner(async {
			let pending =
				OutsideTx::with_root(|_| {}, async |_| std::future::pending::<()>().await);
			let mut first = Box::pin(pending);
			assert!(futures_util::poll!(&mut first).is_pending());
			let sibling = OutsideTx::with_root(|_| {}, async |_| {});
			assert!(AssertUnwindSafe(sibling).catch_unwind().await.is_err());
			drop(first);

			let nested = OutsideTx::with_root(
				|_| {},
				async |_| {
					OutsideTx::with_root(|_| {}, async |_| {}).await;
				},
			);
			assert!(AssertUnwindSafe(nested).catch_unwind().await.is_err());
			OutsideTx::with_root(|_| {}, async |_| {}).await;
		})
		.await;
	}

	#[tokio::test]
	async fn a_suspended_loan_cannot_resume_dispatch_on_another_task() {
		let (send, receive) = tokio::sync::oneshot::channel();
		let mut root = Box::pin(OutsideTx::with_owner(async move {
			OutsideTx::with_root(
				|_| {},
				async move |token| {
					receive.await.unwrap();
					token.exclusive(async || {}).await;
				},
			)
			.await;
		}));
		assert!(futures_util::poll!(&mut root).is_pending());
		send.send(()).unwrap();
		let error = tokio::spawn(root).await.unwrap_err().into_panic();
		let message = error.downcast::<String>().unwrap();
		assert!(message.contains("OutsideTx crossed tasks"));
		OutsideTx::with_owner(OutsideTx::with_root(|_| {}, async |_| {})).await;
	}

	#[tokio::test]
	async fn a_suspended_exclusive_operation_rechecks_task_ownership_without_rechecking_open_tx() {
		static CHECK_CALLS: AtomicUsize = AtomicUsize::new(0);
		fn count_check(_: &'static str) {
			CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
		}

		// Resuming on the same task rechecks ownership without rerunning `check`.
		tokio::spawn(OutsideTx::with_owner(async {
			CHECK_CALLS.store(0, Ordering::SeqCst);
			let (send, receive) = tokio::sync::oneshot::channel();
			let mut root = Box::pin(OutsideTx::with_root(count_check, async move |token| {
				token
					.exclusive(async move || {
						receive.await.unwrap();
					})
					.await;
			}));
			assert!(futures_util::poll!(&mut root).is_pending());
			// Once at root entry, once at exclusive entry.
			assert_eq!(CHECK_CALLS.load(Ordering::SeqCst), 2);
			send.send(()).unwrap();
			root.await;
			assert_eq!(CHECK_CALLS.load(Ordering::SeqCst), 2);
		}))
		.await
		.unwrap();

		// Moving a suspended exclusive operation onto another task panics on resume
		// before running the rest of the closure.
		let resumed_on_other = Arc::new(AtomicBool::new(false));
		let resumed_flag = resumed_on_other.clone();
		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (send, receive) = tokio::sync::oneshot::channel();
		let mut root = Box::pin(OutsideTx::with_owner(async move {
			OutsideTx::with_root(
				|_| {},
				async move |token| {
					token
						.exclusive(async move || {
							entered_tx.send(()).unwrap();
							receive.await.unwrap();
							resumed_flag.store(true, Ordering::SeqCst);
						})
						.await;
				},
			)
			.await;
		}));
		tokio::select! {
			() = &mut root => panic!("root completed before suspension"),
			result = entered_rx => result.unwrap(),
		}
		send.send(()).unwrap();
		let error = tokio::spawn(root).await.unwrap_err().into_panic();
		let message = error.downcast::<String>().unwrap();
		assert!(message.contains("OutsideTx crossed tasks"), "{message}");
		assert!(!resumed_on_other.load(Ordering::SeqCst));
	}

	#[tokio::test]
	async fn cancelled_unconfirmed_or_panicking_exclusive_poisons_the_task_across_roots() {
		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					let mut op = Box::pin(token.exclusive_disposing("test scope", async || {
						std::future::pending::<()>().await;
						((), true)
					}));
					assert!(futures_util::poll!(&mut op).is_pending());
					drop(op);

					let ran = Arc::new(AtomicBool::new(false));
					let ran_flag = ran.clone();
					let error = AssertUnwindSafe(token.exclusive(async move || {
						ran_flag.store(true, Ordering::SeqCst);
					}))
					.catch_unwind()
					.await
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of test scope"));
					assert!(!ran.load(Ordering::SeqCst));
				},
			)
			.await;

			let ran = Arc::new(AtomicBool::new(false));
			let ran_flag = ran.clone();
			let error = AssertUnwindSafe(OutsideTx::with_root(
				|_| {},
				async move |_| {
					ran_flag.store(true, Ordering::SeqCst);
				},
			))
			.catch_unwind()
			.await
			.unwrap_err();
			let message = error.downcast::<String>().unwrap();
			assert!(message.contains("unconfirmed disposal of test scope"));
			assert!(!ran.load(Ordering::SeqCst));
		}))
		.await
		.unwrap();

		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					token
						.exclusive_disposing("unconfirmed scope", async || ((), false))
						.await;
					let error = std::panic::catch_unwind(AssertUnwindSafe(|| {
						token.assert_current_task("after unconfirmed");
					}))
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of unconfirmed scope"));
				},
			)
			.await;
		}))
		.await
		.unwrap();

		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					let panicked = AssertUnwindSafe(token.exclusive(async || {
						panic!("boom");
					}))
					.catch_unwind()
					.await;
					assert!(panicked.is_err());
					let error = std::panic::catch_unwind(AssertUnwindSafe(|| {
						token.assert_current_task("after panic");
					}))
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of exclusive operation"));
				},
			)
			.await;
		}))
		.await
		.unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn a_deadline_ends_an_exchange_but_waits_for_a_disposal() {
		const LIMIT: Duration = Duration::from_secs(1);
		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					let ended = token
						.deadline(LIMIT)
						.run(token.exclusive(std::future::pending::<()>))
						.await;
					assert_eq!(ended, Err(DeadlineElapsed));

					// The transaction outlives the deadline; the exchange after it does not.
					let disposed = AtomicBool::new(false);
					let ended = token
						.deadline(LIMIT)
						.run(async {
							token
								.exclusive_disposing("test scope", async || {
									tokio::time::sleep(LIMIT * 2).await;
									disposed.store(true, Ordering::SeqCst);
									((), true)
								})
								.await;
							token.exclusive(std::future::pending::<()>).await;
						})
						.await;
					assert_eq!(ended, Err(DeadlineElapsed));
					assert!(disposed.load(Ordering::SeqCst));

					let kept = token.deadline(LIMIT).run(token.exclusive(async || 7)).await;
					assert_eq!(kept, Ok(7));

					// The transaction ends after the deadline, and the work goes on in
					// the same poll. Nothing may be sent any more, but it learns that
					// in time to take its record back.
					let sent = AtomicBool::new(false);
					let taken_back = AtomicBool::new(false);
					let late = token
						.deadline(LIMIT)
						.run(async {
							token
								.exclusive_disposing("dispatch record", async || {
									tokio::time::sleep(LIMIT * 2).await;
									((), true)
								})
								.await;
							if token.deadline_passed() {
								token
									.exclusive_disposing("take back", async || {
										taken_back.store(true, Ordering::SeqCst);
										((), true)
									})
									.await;
							}
							token
								.exclusive(async || sent.store(true, Ordering::SeqCst))
								.await;
						})
						.await;
					assert_eq!(late, Err(DeadlineElapsed));
					assert!(taken_back.load(Ordering::SeqCst));
					assert!(!sent.load(Ordering::SeqCst));
					assert!(!token.deadline_passed());

					// The same holds for a transaction inside the exchange itself.
					let late = token
						.deadline(LIMIT)
						.run(token.exclusive(async || {
							let open = OpenTransaction::enter();
							tokio::time::sleep(LIMIT * 2).await;
							drop(open);
							exchange_may_continue().await;
							sent.store(true, Ordering::SeqCst);
						}))
						.await;
					assert_eq!(late, Err(DeadlineElapsed));
					assert!(!sent.load(Ordering::SeqCst));
					token
						.exclusive(async || exchange_may_continue().await)
						.await;

					// A transaction that the exchange opened itself is waited for as
					// well. What follows it in the exchange is not.
					let ended = AtomicBool::new(false);
					let dropped = token
						.deadline(LIMIT)
						.run(token.exclusive(async || {
							let open = OpenTransaction::enter();
							tokio::time::sleep(LIMIT * 2).await;
							ended.store(true, Ordering::SeqCst);
							drop(open);
							std::future::pending::<()>().await;
						}))
						.await;
					assert_eq!(dropped, Err(DeadlineElapsed));
					assert!(ended.load(Ordering::SeqCst));
					assert!(token.is_usable());

					// A child task that does part of the exchange opens its own
					// transaction. The deadline waits for it, and nothing follows it.
					let ended = Arc::new(AtomicBool::new(false));
					let sent = Arc::new(AtomicBool::new(false));
					let dropped = token
						.deadline(LIMIT)
						.run(token.exclusive(async || {
							let (ended, sent) = (ended.clone(), sent.clone());
							crate::task_group::try_spawn_independent(
								crate::task_group::CleanupOwner::None,
								None,
								async move {
									let open = OpenTransaction::enter();
									tokio::time::sleep(LIMIT * 2).await;
									ended.store(true, Ordering::SeqCst);
									drop(open);
									exchange_may_continue().await;
									sent.store(true, Ordering::SeqCst);
								},
							)
							.unwrap()
							.join()
							.await;
						}))
						.await;
					assert_eq!(dropped, Err(DeadlineElapsed));
					assert!(ended.load(Ordering::SeqCst));
					assert!(!sent.load(Ordering::SeqCst));
					assert!(token.is_usable());

					// Two children: the first ends its transaction after the deadline
					// while the second still holds its own. The deadline waits for
					// both, and neither sends, at whichever gate it arrives.
					let ended = Arc::new(AtomicUsize::new(0));
					let sent = Arc::new(AtomicBool::new(false));
					let arrived = Arc::new(tokio::sync::Notify::new());
					let dropped = token
						.deadline(LIMIT)
						.run(token.exclusive(async || {
							let spawn = |work: futures_util::future::BoxFuture<'static, ()>| {
								crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									work,
								)
								.unwrap()
							};
							let first = {
								let (ended, sent) = (ended.clone(), sent.clone());
								let arrived = arrived.clone();
								spawn(Box::pin(async move {
									let open = OpenTransaction::enter();
									tokio::time::sleep(LIMIT * 2).await;
									drop(open);
									ended.fetch_add(1, Ordering::SeqCst);
									OutsideTx::with_root(
										|_| {},
										async |child| {
											arrived.notify_one();
											if !child.deadline_passed() {
												sent.store(true, Ordering::SeqCst);
											}
											futures_util::future::select(
												Box::pin(exchange_may_continue()),
												Box::pin(child.exclusive(async || {})),
											)
											.await;
											sent.store(true, Ordering::SeqCst);
										},
									)
									.await;
								}))
							};
							let second = {
								let (ended, sent) = (ended.clone(), sent.clone());
								let arrived = arrived.clone();
								spawn(Box::pin(async move {
									let open = OpenTransaction::enter();
									arrived.notified().await;
									tokio::time::sleep(LIMIT).await;
									ended.fetch_add(1, Ordering::SeqCst);
									drop(open);
									exchange_may_continue().await;
									sent.store(true, Ordering::SeqCst);
								}))
							};
							let _ = tokio::join!(first.join(), second.join());
						}))
						.await;
					assert_eq!(dropped, Err(DeadlineElapsed));
					assert_eq!(ended.load(Ordering::SeqCst), 2);
					assert!(!sent.load(Ordering::SeqCst));
					assert!(token.is_usable());

					// The child reaches the gate before the disposal starts
					// waiting for it. Unrelated disposal alone cannot release it.
					for join in [false, true] {
						let sent = Arc::new(AtomicBool::new(false));
						let result = token
							.deadline(LIMIT)
							.run(async {
								let flag = sent.clone();
								let sent_before_join = sent.clone();
								let handle = crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										tokio::time::sleep(LIMIT * 2).await;
										exchange_may_continue().await;
										flag.store(true, Ordering::SeqCst);
									},
								)
								.unwrap();
								token
									.exclusive_disposing("cleanup", async move || {
										tokio::time::sleep(LIMIT * 3).await;
										assert!(!sent_before_join.load(Ordering::SeqCst));
										if join {
											handle.join().await;
										}
										((), true)
									})
									.await;
							})
							.await;
						assert_eq!(result, Ok(()));
						assert_eq!(sent.load(Ordering::SeqCst), join);
					}

					// The caller itself exchanges nothing: it waits for a child root
					// that does. The child sends in time, but not after the deadline.
					for (reads, sends) in [(LIMIT / 10, true), (LIMIT * 2, false)] {
						let sent = Arc::new(AtomicBool::new(false));
						let ended = token
							.deadline(LIMIT)
							.run(async {
								let sent = sent.clone();
								crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										OutsideTx::with_root(
											|_| {},
											async |child| {
												child
													.exclusive(async || {
														let open = OpenTransaction::enter();
														tokio::time::sleep(reads).await;
														drop(open);
														exchange_may_continue().await;
														sent.store(true, Ordering::SeqCst);
													})
													.await;
											},
										)
										.await;
									},
								)
								.unwrap()
								.join()
								.await;
								std::future::pending::<()>().await;
							})
							.await;
						assert_eq!(ended, Err(DeadlineElapsed));
						assert_eq!(sent.load(Ordering::SeqCst), sends);
						assert!(token.is_usable());
					}
					assert!(!token.deadline_passed());
				},
			)
			.await;
			// The owner is free as well, so another root can follow.
			OutsideTx::with_root(|_| {}, async |_| {}).await;
		}))
		.await
		.unwrap();
	}

	#[tokio::test]
	async fn repeated_cancelled_tasks_clean_up_owner_and_poison_registries() {
		let mut owners = Vec::new();
		for _ in 0..32 {
			let owner = tokio::spawn(OutsideTx::with_owner(async {
				let owner = tracking::current();
				OutsideTx::with_root(
					|_| {},
					async |token| {
						let mut op =
							Box::pin(token.exclusive_disposing("loop scope", async || {
								std::future::pending::<()>().await;
								((), true)
							}));
						assert!(futures_util::poll!(&mut op).is_pending());
						drop(op);
					},
				)
				.await;
				// Still fenced while the owning scope lives.
				assert!(tracking::is_poisoned(owner));
				let next = AssertUnwindSafe(OutsideTx::with_root(|_| {}, async |_| {}))
					.catch_unwind()
					.await;
				assert!(next.is_err());
				owner
			}))
			.await
			.unwrap();
			owners.push(owner);
		}
		for owner in owners {
			assert!(!tracking::is_poisoned(owner));
			assert!(!tracking::has_owner_scope(owner));
			assert!(!tracking::is_active(owner));
		}
	}

	#[test]
	fn thread_owner_scope_cleans_up_after_cancellation() {
		let handle = std::thread::spawn(|| {
			let runtime = tokio::runtime::Builder::new_current_thread()
				.build()
				.unwrap();
			let owner = tracking::current();
			{
				let _scope = OutsideTx::owner_scope();
				runtime.block_on(async {
					OutsideTx::with_root(
						|_| {},
						async |token| {
							let mut op =
								Box::pin(token.exclusive_disposing("thread scope", async || {
									std::future::pending::<()>().await;
									((), true)
								}));
							assert!(futures_util::poll!(&mut op).is_pending());
							drop(op);
						},
					)
					.await;
					assert!(tracking::is_poisoned(owner));
					let next = AssertUnwindSafe(OutsideTx::with_root(|_| {}, async |_| {}))
						.catch_unwind()
						.await;
					assert!(next.is_err());
				});
			}
			assert!(!tracking::is_poisoned(owner));
			assert!(!tracking::has_owner_scope(owner));
			// A later unrelated owner on the same thread succeeds.
			let _scope = OutsideTx::owner_scope();
			runtime.block_on(OutsideTx::with_root(|_| {}, async |_| {}));
		});
		handle.join().unwrap();
	}

	#[tokio::test]
	async fn multiple_disposal_fences_keep_owner_fenced_until_all_complete() {
		tokio::spawn(OutsideTx::with_owner(async {
			let owner = tracking::current();
			let (mut first, mut second) = OutsideTx::with_root(
				|_| {},
				async |token| {
					(
						token.disposal_fence("first"),
						token.disposal_fence("second"),
					)
				},
			)
			.await;
			first.activate();
			second.activate();
			assert!(tracking::is_poisoned(owner));

			first.confirm();
			assert!(tracking::is_poisoned(owner));
			let blocked = AssertUnwindSafe(OutsideTx::with_root(|_| {}, async |_| {}))
				.catch_unwind()
				.await;
			assert!(blocked.is_err());

			second.confirm();
			assert!(!tracking::is_poisoned(owner));
			OutsideTx::with_root(|_| {}, async |_| {}).await;
		}))
		.await
		.unwrap();
	}

	#[test]
	#[should_panic(expected = "requires an active OutsideTx::with_owner")]
	fn root_without_owner_scope_is_rejected() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		runtime.block_on(OutsideTx::with_root(|_| {}, async |_| {}));
	}

	#[derive(Clone, Copy)]
	enum ChildGate {
		ExchangeMayContinue,
		ExclusiveRoot,
	}

	async fn pass_child_gate(gate: ChildGate, sent: Arc<AtomicBool>) {
		match gate {
			ChildGate::ExchangeMayContinue => {
				exchange_may_continue().await;
				sent.store(true, Ordering::SeqCst);
			}
			ChildGate::ExclusiveRoot => {
				OutsideTx::with_root(
					|_| {},
					async |child| {
						child
							.exclusive(async || {
								sent.store(true, Ordering::SeqCst);
							})
							.await;
					},
				)
				.await;
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn disposal_dependency_tracks_polled_disposal_across_siblings_nesting_and_select() {
		const LIMIT: Duration = Duration::from_secs(1);

		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					for gate in [ChildGate::ExchangeMayContinue, ChildGate::ExclusiveRoot] {
						// 1. Sibling join counterexample: joining a child in a sibling
						//    future on the same task while an unrelated disposal runs
						//    must keep the child fenced past the deadline (#2288).
						let sent = Arc::new(AtomicBool::new(false));
						let result = token
							.deadline(LIMIT)
							.run(async {
								let flag = sent.clone();
								let handle = crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										tokio::time::sleep(LIMIT * 2).await;
										pass_child_gate(gate, flag).await;
									},
								)
								.unwrap();
								let _ = tokio::join!(
									handle.join(),
									token.exclusive_disposing("unrelated cleanup", async || {
										tokio::time::sleep(LIMIT * 3).await;
										((), true)
									})
								);
							})
							.await;
						assert_eq!(result, Err(DeadlineElapsed));
						assert!(!sent.load(Ordering::SeqCst));
						assert!(token.is_usable());

						// 2. Positive delayed genuine disposal join: child waits at the
						//    gate until the disposal future itself starts joining it.
						let sent = Arc::new(AtomicBool::new(false));
						let result = token
							.deadline(LIMIT)
							.run(async {
								let flag = sent.clone();
								let check = sent.clone();
								let handle = crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										tokio::time::sleep(LIMIT * 2).await;
										pass_child_gate(gate, flag).await;
									},
								)
								.unwrap();
								token
									.exclusive_disposing("cleanup", async move || {
										tokio::time::sleep(LIMIT * 3).await;
										assert!(!check.load(Ordering::SeqCst));
										handle.join().await;
										((), true)
									})
									.await;
							})
							.await;
						assert_eq!(result, Ok(()));
						assert!(sent.load(Ordering::SeqCst));

						// 3. Nested joins: propagate only when the enclosing disposal
						//    future itself joins the intermediate child; sibling joins
						//    still fence grandchildren.
						for genuine_disposal in [false, true] {
							let sent = Arc::new(AtomicBool::new(false));
							let result = token
								.deadline(LIMIT)
								.run(async {
									let flag = sent.clone();
									let check = sent.clone();
									let outer = crate::task_group::try_spawn_independent(
										crate::task_group::CleanupOwner::None,
										None,
										async move {
											let inner = crate::task_group::try_spawn_independent(
												crate::task_group::CleanupOwner::None,
												None,
												async move {
													tokio::time::sleep(LIMIT * 2).await;
													pass_child_gate(gate, flag).await;
												},
											)
											.unwrap();
											inner.join().await;
										},
									)
									.unwrap();
									if genuine_disposal {
										token
											.exclusive_disposing(
												"nested cleanup",
												async move || {
													tokio::time::sleep(LIMIT * 3).await;
													assert!(!check.load(Ordering::SeqCst));
													outer.join().await;
													((), true)
												},
											)
											.await;
									} else {
										let _ = tokio::join!(
											outer.join(),
											token.exclusive_disposing(
												"unrelated nested cleanup",
												async || {
													tokio::time::sleep(LIMIT * 3).await;
													((), true)
												}
											)
										);
									}
								})
								.await;
							if genuine_disposal {
								assert_eq!(result, Ok(()));
								assert!(sent.load(Ordering::SeqCst));
							} else {
								assert_eq!(result, Err(DeadlineElapsed));
								assert!(!sent.load(Ordering::SeqCst));
							}
							assert!(token.is_usable());
						}

						// 4. Cancelled select! branch drops the dependency; re-entering
						//    wait() inside the disposal resumes it and wakes the child.
						let sent = Arc::new(AtomicBool::new(false));
						let proceed = Arc::new(tokio::sync::Notify::new());
						let result = token
							.deadline(LIMIT)
							.run(async {
								let flag = sent.clone();
								let check = sent.clone();
								let child_proceed = proceed.clone();
								let mut handle = crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										child_proceed.notified().await;
										pass_child_gate(gate, flag).await;
									},
								)
								.unwrap();
								token
									.exclusive_disposing("select cleanup", async move || {
										tokio::select! {
											biased;
											_ = handle.wait() => unreachable!("child is waiting on notify"),
											_ = tokio::time::sleep(LIMIT * 2) => {}
										}
										// The wait() future was dropped above; once the child
										// reaches the gate it must stay fenced until resumed.
										proceed.notify_one();
										tokio::time::sleep(LIMIT).await;
										assert!(!check.load(Ordering::SeqCst));
										handle.wait().await;
										((), true)
									})
									.await;
							})
							.await;
						assert_eq!(result, Ok(()));
						assert!(sent.load(Ordering::SeqCst));
					}
				},
			)
			.await;
		}))
		.await
		.unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn returning_a_gated_child_handle_past_deadline_wakes_on_limit_drop() {
		const LIMIT: Duration = Duration::from_secs(1);

		tokio::spawn(OutsideTx::with_owner(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					for gate in [ChildGate::ExchangeMayContinue, ChildGate::ExclusiveRoot] {
						let sent = Arc::new(AtomicBool::new(false));
						let handle = token
							.deadline(LIMIT)
							.run(async {
								let flag = sent.clone();
								let check = sent.clone();
								let handle = crate::task_group::try_spawn_independent(
									crate::task_group::CleanupOwner::None,
									None,
									async move {
										tokio::time::sleep(LIMIT * 2).await;
										pass_child_gate(gate, flag).await;
									},
								)
								.unwrap();
								token
									.exclusive_disposing("cleanup", async || {
										tokio::time::sleep(LIMIT * 3).await;
										assert!(!check.load(Ordering::SeqCst));
										((), true)
									})
									.await;
								handle
							})
							.await
							.expect("disposal finished before deadline dropped work");
						// Limit::drop removed the covering deadline and woke the gated child.
						tokio::time::timeout(LIMIT, handle.join())
							.await
							.expect("child must wake after covering deadline is removed");
						assert!(sent.load(Ordering::SeqCst));
					}
				},
			)
			.await;
		}))
		.await
		.unwrap();
	}
}
