//! Isolated task spawning and `JoinSet`-backed task groups (ADR 0234).
//!
//! Normal spawns require `&mut OutsideTx` so a transaction closure cannot
//! spawn a provider-calling child and wait while holding locks the child needs.
//!
//! ```compile_fail,E0500
//! use aidash_application::{OutsideTx, spawn_isolated};
//! async fn bad(token: &mut OutsideTx) {
//!     token
//!         .exclusive(async || {
//!             let _ = spawn_isolated(token, async {});
//!         })
//!         .await;
//! }
//! ```
//! ```compile_fail,E0500
//! use aidash_application::{OutsideTx, TaskGroup};
//! async fn bad(token: &mut OutsideTx) {
//!     let mut group = TaskGroup::new();
//!     token
//!         .exclusive(async || {
//!             group.spawn(token, async {});
//!         })
//!         .await;
//! }
//! ```
//! ```compile_fail,E0500
//! use aidash_application::{OutsideTx, task_group::spawn_isolated_root};
//! async fn bad(token: &mut OutsideTx) {
//!     token
//!         .exclusive(async || {
//!             let _ = spawn_isolated_root(token, |child| Box::pin(async move {
//!                 child.exclusive(async || {}).await
//!             }));
//!         })
//!         .await;
//! }
//! ```
pub mod drain;
mod lease;
mod restriction;
pub mod visibility;

pub use drain::{
	AdmittedRun, CancelPolicy, CancelSignal, CleanupOwner, DisposalHold, DrainError,
	DrainSupervisor, DrainedGeneration, RunDrains, RunSlot, current_disposal_hold,
	current_drain_supervisor, has_disposal_hold,
};
pub use lease::{
	LeaseEnding, LeaseUse, LentLease, SharedLease, TransactionOwner, current_shared_lease,
};
pub use restriction::{restricted, restriction};
pub use visibility::{
	ExpectedVisibilityEpoch, StaleAdoption, StaleVisibilityEpoch, adopt_fresh, adopt_fresh_ordered,
	check_expected_epoch, current_epoch_is_stale, current_expected_epoch, mark_current_epoch_stale,
	scope_expected_epoch,
};

pub mod refusal_note;
use crate::OutsideTx;
use std::{any::Any, future::Future, pin::Pin};
use tokio::{
	sync::watch,
	task::{AbortHandle, JoinHandle, JoinSet},
};
use tracing::Instrument as _;

/// Result returned from an isolated child task together with its isolated
/// metadata so the parent can merge notes in call order and refuse stale
/// adoption.
#[derive(Debug)]
pub struct IsolatedOutput<T> {
	pub value: T,
	pub refusal_note: Option<refusal_note::Note>,
	pub visibility_stale: bool,
}

impl<T> IsolatedOutput<T> {
	/// Apply this child's refusal note into the caller's task-local scope.
	pub fn apply_refusal_note(&self) {
		if let Some(note) = self.refusal_note.clone() {
			refusal_note::set(note);
		}
	}

	/// Reject this outcome if the child observed Visibility Epoch staleness.
	pub fn into_fresh(self) -> Result<T, StaleAdoption> {
		adopt_fresh(self)
	}
}

/// Apply child refusal notes into the current task-local scope in call order
/// (later entries win, matching sequential execution).
pub fn merge_refusal_notes(notes: impl IntoIterator<Item = Option<refusal_note::Note>>) {
	for note in notes.into_iter().flatten() {
		refusal_note::set(note);
	}
}

/// Failure detail from [`TaskGroup::join_fail_fast`].
#[derive(Debug)]
pub struct IsolatedFailure<E> {
	pub index: usize,
	pub error: E,
	pub refusal_note: Option<refusal_note::Note>,
	pub visibility_stale: bool,
}

impl<E> IsolatedFailure<E> {
	pub fn apply_refusal_note(&self) {
		if let Some(note) = self.refusal_note.clone() {
			refusal_note::set(note);
		}
	}

	pub fn into_error(self) -> E {
		self.error
	}
}

/// Outcome error returned by [`TaskGroup::join_fail_fast`].
#[derive(Debug)]
pub enum TaskGroupError<E> {
	Failed(IsolatedFailure<E>),
	Cancelled { detail: String },
}

/// Returned by [`IsolatedHandle::try_join`] when the task was cancelled
/// externally before returning.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("isolated task cancelled unexpectedly: {detail}")]
pub struct TaskCancelled {
	pub detail: String,
}

/// Per-child isolation context inherited explicitly by a non-cancellable
/// spawned task. Cooperative async cleanup requires the `*_cancellable`
/// overloads that deliver [`CancelSignal`].
#[derive(Debug, Clone, Default)]
pub struct ChildContext {
	pub expected_visibility_epoch: Option<ExpectedVisibilityEpoch>,
	pub cleanup: CleanupOwner,
	/// The parent's authority lease, if the child works under it.
	pub lease: Option<SharedLease>,
}

impl ChildContext {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn with_expected_epoch(mut self, expected: ExpectedVisibilityEpoch) -> Self {
		self.expected_visibility_epoch = Some(expected);
		self
	}

	pub fn abort_under(mut self, supervisor: DrainSupervisor) -> Self {
		self.cleanup = CleanupOwner::AbortUnder(supervisor);
		self
	}

	/// Let the child work under the authority lease its parent holds. The lease
	/// then ends only after the child's last transaction has physically ended,
	/// also when the parent is cancelled (ADR 0234).
	pub fn under_lease<'a>(mut self, lease: impl Into<Option<&'a LentLease>>) -> Self {
		self.lease = lease.into().map(LentLease::share);
		self
	}
}

/// Handle to a single isolated child task. Dropping it before [`Self::join`]
/// finishes aborts the child (or signals cooperative cancellation when spawned
/// via [`try_spawn_isolated_cancellable`]).
pub struct IsolatedHandle<T> {
	handle: JoinHandle<IsolatedOutput<T>>,
	abort: AbortHandle,
	cancel: watch::Sender<bool>,
	await_cleanup: bool,
	supervisor: Option<(DrainSupervisor, u64)>,
	finished: bool,
}

impl<T> IsolatedHandle<T> {
	/// Wait for the isolated child to finish. Panics are propagated via
	/// `resume_unwind`; unexpected external cancellation panics.
	pub async fn join(mut self) -> IsolatedOutput<T> {
		self.wait().await
	}

	/// Wait for the isolated child to finish without consuming the handle so
	/// `tokio::select!` loops can re-poll it across unrelated branches.
	pub async fn wait(&mut self) -> IsolatedOutput<T> {
		match crate::outside_tx::join_child(self.handle.id(), &mut self.handle).await {
			Ok(output) => {
				self.finished = true;
				output
			}
			Err(error) if error.is_panic() => {
				self.finished = true;
				std::panic::resume_unwind(error.into_panic());
			}
			Err(error) => {
				self.finished = true;
				panic!("isolated task cancelled unexpectedly: {error}");
			}
		}
	}

	/// Wait for the isolated child to finish, reporting unexpected external
	/// cancellation instead of panicking.
	pub async fn try_join(mut self) -> Result<IsolatedOutput<T>, TaskCancelled> {
		self.try_wait().await
	}

	/// Wait for the isolated child to finish without consuming the handle,
	/// reporting unexpected external cancellation instead of panicking.
	pub async fn try_wait(&mut self) -> Result<IsolatedOutput<T>, TaskCancelled> {
		match crate::outside_tx::join_child(self.handle.id(), &mut self.handle).await {
			Ok(output) => {
				self.finished = true;
				Ok(output)
			}
			Err(error) if error.is_panic() => {
				self.finished = true;
				std::panic::resume_unwind(error.into_panic());
			}
			Err(error) => {
				self.finished = true;
				Err(TaskCancelled {
					detail: error.to_string(),
				})
			}
		}
	}

	/// Abort the isolated child (or signal cooperative cancellation) and wait
	/// until it exits and finishes unwinding.
	pub async fn abort_and_join(mut self) {
		if self.finished {
			return;
		}
		let _ = self.cancel.send_replace(true);
		if !self.await_cleanup {
			self.abort.abort();
		}
		if let Some((supervisor, id)) = &self.supervisor {
			supervisor.cancel_child(*id);
		}
		let _ = crate::outside_tx::join_child(self.handle.id(), &mut self.handle).await;
		self.finished = true;
	}
}

impl<T> Drop for IsolatedHandle<T> {
	fn drop(&mut self) {
		if self.finished {
			return;
		}
		let _ = self.cancel.send_replace(true);
		if !self.await_cleanup {
			self.abort.abort();
		}
		if let Some((supervisor, id)) = &self.supervisor {
			supervisor.cancel_child(*id);
		}
	}
}

struct RegisteredChild {
	lease: Option<drain::ChildLease>,
	cancel_tx: watch::Sender<bool>,
	cancel_signal: CancelSignal,
	await_cleanup: bool,
	supervisor: Option<(DrainSupervisor, u64)>,
}

fn register_child(
	supervisor: Option<&DrainSupervisor>,
	policy: CancelPolicy,
) -> Result<RegisteredChild, DrainError> {
	let await_cleanup = policy == CancelPolicy::AwaitCleanup;
	if let Some(supervisor) = supervisor {
		let (id, lease, cancel_tx, cancel_signal) = supervisor.register(policy)?;
		Ok(RegisteredChild {
			lease: Some(lease),
			cancel_tx,
			cancel_signal,
			await_cleanup,
			supervisor: Some((supervisor.clone(), id)),
		})
	} else {
		debug_assert_eq!(
			policy,
			CancelPolicy::AbortTask,
			"cooperative cleanup requires a surviving DrainSupervisor"
		);
		let (cancel_tx, cancel_signal) = CancelSignal::pair();
		Ok(RegisteredChild {
			lease: None,
			cancel_tx,
			cancel_signal,
			await_cleanup: false,
			supervisor: None,
		})
	}
}

/// Owns the boxed child future and its supervisor lease in declaration order.
/// Even if Tokio aborts the task before its first poll, `future` (including
/// any guards captured by `work`) drops completely before `_lease` and any
/// cross-supervisor `_parent_hold` release their drain barriers.
struct LeaseGuardFuture<F> {
	future: Pin<Box<F>>,
	_lease: Option<drain::ChildLease>,
	_parent_hold: Option<drain::DisposalHold>,
}

fn child_holds(
	lease: Option<&drain::ChildLease>,
	child_sup: Option<&DrainSupervisor>,
) -> (Option<drain::DisposalHold>, Option<drain::DisposalHold>) {
	let Some(lease) = lease else {
		// The child has no lease of its own, so it shares its parent's: whoever
		// drains the parent also waits for this child and its rollbacks.
		let parent = drain::current_disposal_hold();
		return (parent.clone(), parent);
	};
	let Some(child_sup) = child_sup else {
		return (Some(lease.hold()), None);
	};
	match (
		drain::current_drain_supervisor(),
		drain::current_disposal_hold(),
	) {
		(Some(parent_sup), Some(parent_hold)) if !parent_sup.same_instance(child_sup) => (
			Some(lease.hold_with_parent(parent_hold.clone())),
			Some(parent_hold),
		),
		(_, Some(parent_hold)) => match parent_hold.inherited_parent() {
			Some(grandparent) => (
				Some(lease.hold_with_parent(grandparent.clone())),
				Some(grandparent),
			),
			None => (Some(lease.hold()), None),
		},
		_ => (Some(lease.hold()), None),
	}
}

impl<F: Future> Future for LeaseGuardFuture<F> {
	type Output = F::Output;

	fn poll(
		mut self: Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Self::Output> {
		self.future.as_mut().poll(cx)
	}
}

/// The work of one child, started inside its task.
type ChildFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Type-erased child start so `spawn_registered`, `run_child_body`, and
/// `with_active_context` never capture unboxed futures by value or
/// monomorphize per call site.
enum ChildStart<T> {
	Future(ChildFuture<T>),
	Factory(Box<dyn FnOnce(CancelSignal) -> ChildFuture<T> + Send>),
}

impl<T> ChildStart<T> {
	fn into_future(self, cancel: CancelSignal) -> ChildFuture<T> {
		match self {
			Self::Future(future) => future,
			Self::Factory(factory) => factory(cancel),
		}
	}
}

/// Open the child's root and lend it to `work`.
///
/// Only a child that takes the token gets its root here. A child spawned from a
/// plain future is given no token, so it stays free to open the one root of its
/// task itself; opening one that nothing can use would refuse that root as a
/// duplicate.
fn lend_root<T: Send + 'static>(
	check: fn(&'static str),
	work: impl for<'a> FnOnce(
		&'a mut OutsideTx,
		CancelSignal,
	) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> ChildStart<T> {
	ChildStart::Factory(Box::new(move |cancel| {
		Box::pin(OutsideTx::with_root(check, async move |outside| {
			work(outside, cancel).await
		}))
	}))
}

/// What a child doing part of its parent's work is held to. Read on the
/// parent's task when the child is spawned.
#[derive(Default)]
struct Inherited {
	expected: Option<ExpectedVisibilityEpoch>,
	restriction: Option<restriction::Restriction>,
	lease: Option<SharedLease>,
	deadlines: Option<crate::outside_tx::CallerDeadlines>,
}

impl Inherited {
	fn by_child(expected: Option<ExpectedVisibilityEpoch>) -> Self {
		Self {
			expected,
			restriction: restriction::inherited(),
			lease: current_shared_lease(),
			deadlines: Some(crate::outside_tx::CallerDeadlines::current()),
		}
	}

	fn under_lease(mut self, lease: Option<SharedLease>) -> Self {
		if lease.is_some() {
			self.lease = lease;
		}
		self
	}
}

async fn run_child_body<T>(
	inherited: Inherited,
	work: ChildStart<T>,
	cancel: CancelSignal,
) -> IsolatedOutput<T> {
	let _deadlines = inherited.deadlines.map(|deadlines| deadlines.enter());
	let run = restriction::under(
		inherited.restriction,
		OutsideTx::with_owner(async move { refusal_note::scoped(work.into_future(cancel)).await }),
	);
	let run = lease::under(inherited.lease, run);
	let ((value, refusal_note), visibility_stale) =
		visibility::under(inherited.expected, run).await;
	IsolatedOutput {
		value,
		refusal_note,
		visibility_stale,
	}
}

fn spawn_inner<T>(
	inherited: Inherited,
	supervisor: Option<&DrainSupervisor>,
	policy: CancelPolicy,
	work: ChildStart<T>,
) -> Result<IsolatedHandle<T>, DrainError>
where
	T: Send + 'static,
{
	let registered = register_child(supervisor, policy)?;
	let holds = child_holds(registered.lease.as_ref(), supervisor);
	Ok(spawn_registered(inherited, registered, holds, work))
}

fn spawn_registered<T>(
	inherited: Inherited,
	registered: RegisteredChild,
	(hold, parent_hold): (Option<DisposalHold>, Option<DisposalHold>),
	work: ChildStart<T>,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	let span = tracing::Span::current();
	let cancel_signal = registered.cancel_signal;
	let supervisor = registered.supervisor.clone();
	let active_supervisor = supervisor
		.as_ref()
		.map(|(sup, _)| sup.clone())
		.or_else(drain::current_drain_supervisor);
	let future = LeaseGuardFuture {
		future: Box::pin(
			drain::with_active_context(
				active_supervisor,
				hold,
				run_child_body(inherited, work, cancel_signal),
			)
			.instrument(span),
		),
		_lease: registered.lease,
		_parent_hold: parent_hold,
	};
	let handle = tokio::spawn(future);
	let abort = handle.abort_handle();
	if let Some((sup, id)) = &supervisor {
		sup.attach_abort(*id, abort.clone());
	}
	IsolatedHandle {
		handle,
		abort,
		cancel: registered.cancel_tx,
		await_cleanup: registered.await_cleanup,
		supervisor,
		finished: false,
	}
}

/// Spawn an isolated child task while inheriting `tracing::Span::current()` and
/// isolating `refusal_note`. A supervisor that drains the caller waits for the
/// child too. The child gets no token; work that needs one uses
/// [`spawn_isolated_root`] or opens the task's own root.
pub fn spawn_isolated<F>(outside: &mut OutsideTx, work: F) -> IsolatedHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	outside.assert_current_task("spawn_isolated");
	spawn_inner(
		Inherited::by_child(None),
		None,
		CancelPolicy::AbortTask,
		ChildStart::Future(Box::pin(work)),
	)
	.expect("default cleanup owner has no supervisor")
}

/// Spawn an isolated child task carrying the parent's expected Visibility Epoch
/// (ADR 0153).
pub fn spawn_isolated_with_epoch<F>(
	outside: &mut OutsideTx,
	expected: ExpectedVisibilityEpoch,
	work: F,
) -> IsolatedHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	outside.assert_current_task("spawn_isolated_with_epoch");
	spawn_inner(
		Inherited::by_child(Some(expected)),
		None,
		CancelPolicy::AbortTask,
		ChildStart::Future(Box::pin(work)),
	)
	.expect("default cleanup owner has no supervisor")
}

/// Spawn an isolated child task whose closure receives the child's own
/// `&mut OutsideTx`.
pub fn spawn_isolated_root<T>(
	outside: &mut OutsideTx,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	outside.assert_current_task("spawn_isolated_root");
	spawn_inner(
		Inherited::by_child(None),
		None,
		CancelPolicy::AbortTask,
		lend_root(outside.root_check(), move |child, _cancel| work(child)),
	)
	.expect("default cleanup owner has no supervisor")
}

/// Spawn a child root that runs to its end even if the caller is cancelled or
/// its supervisor drains, because it holds the only copy of something, such as
/// a rotated single-use token. Whoever drains the caller waits for it.
///
/// Its own supervisor never drains, so the children it needs to finish are
/// still admitted after the caller's supervisor was sealed. A deadline of the
/// caller ends the caller's wait, not this work.
pub fn spawn_shielded_root<T>(
	outside: &mut OutsideTx,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	outside.assert_current_task("spawn_shielded_root");
	let registered = register_child(Some(&DrainSupervisor::new(1)), CancelPolicy::AwaitCleanup)
		.expect("a fresh supervisor is open");
	let parent = drain::current_disposal_hold();
	let hold = registered.lease.as_ref().map(|lease| match &parent {
		Some(parent) => lease.hold_with_parent(parent.clone()),
		None => lease.hold(),
	});
	spawn_registered(
		Inherited {
			deadlines: None,
			..Inherited::by_child(None)
		},
		registered,
		(hold, parent),
		lend_root(outside.root_check(), move |child, _cancel| work(child)),
	)
}

/// Spawn an isolated child task with explicit Visibility Epoch and surviving
/// abort-cleanup owner registration.
pub fn try_spawn_isolated_with_context<F>(
	outside: &mut OutsideTx,
	context: ChildContext,
	work: F,
) -> Result<IsolatedHandle<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	outside.assert_current_task("try_spawn_isolated_with_context");
	spawn_inner(
		Inherited::by_child(context.expected_visibility_epoch).under_lease(context.lease),
		context.cleanup.supervisor(),
		CancelPolicy::AbortTask,
		ChildStart::Future(Box::pin(work)),
	)
}

/// Spawn an isolated child task registered for cooperative async cleanup under
/// `supervisor`. When cancelled, [`CancelSignal`] fires while the drain barrier
/// remains held until the child completes cleanup and drops its lease.
pub fn try_spawn_isolated_cancellable<F>(
	outside: &mut OutsideTx,
	supervisor: DrainSupervisor,
	expected: Option<ExpectedVisibilityEpoch>,
	work: impl FnOnce(CancelSignal) -> F + Send + 'static,
) -> Result<IsolatedHandle<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	outside.assert_current_task("try_spawn_isolated_cancellable");
	spawn_inner(
		Inherited::by_child(expected),
		Some(&supervisor),
		CancelPolicy::AwaitCleanup,
		ChildStart::Factory(Box::new(move |cancel| Box::pin(work(cancel)))),
	)
}

/// Adapter-only entry point for independent database-poll and nested group
/// coordinator tasks that do not yet carry a caller-owned `&mut OutsideTx`
/// (#1928, #1967, pre-PR 4/5 transition). `scripts/static_checks.py` restricts
/// calls to approved boundary adapters.
pub fn try_spawn_independent_root<T>(
	check: fn(&'static str),
	cleanup: CleanupOwner,
	expected: Option<ExpectedVisibilityEpoch>,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> Result<IsolatedHandle<T>, DrainError>
where
	T: Send + 'static,
{
	spawn_inner(
		Inherited::by_child(expected),
		cleanup.supervisor(),
		CancelPolicy::AbortTask,
		lend_root(check, move |child, _cancel| work(child)),
	)
}

/// [`try_spawn_independent_root`] for work that takes no token: the child opens
/// no root for it, so the work may open its own.
pub fn try_spawn_independent<F>(
	cleanup: CleanupOwner,
	expected: Option<ExpectedVisibilityEpoch>,
	work: F,
) -> Result<IsolatedHandle<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	spawn_inner(
		Inherited::by_child(expected),
		cleanup.supervisor(),
		CancelPolicy::AbortTask,
		ChildStart::Future(Box::pin(work)),
	)
}

/// Spawn background work that outlives its caller. It is registered with
/// `supervisor` before this returns, so a drain that starts later waits for
/// it, and a sealed supervisor refuses it. It inherits neither the caller's
/// Visibility Epoch and [`restriction`] nor its disposal hold: it is not part of
/// the caller's work, and the caller's own drain does not wait for it. `scripts/static_checks.py` restricts calls to the server's adapter.
pub fn try_spawn_detached_root<T>(
	check: fn(&'static str),
	supervisor: &DrainSupervisor,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> Result<IsolatedHandle<T>, DrainError>
where
	T: Send + 'static,
{
	let registered = register_child(Some(supervisor), CancelPolicy::AbortTask)?;
	let hold = registered.lease.as_ref().map(drain::ChildLease::hold);
	Ok(spawn_registered(
		Inherited::default(),
		registered,
		(hold, None),
		lend_root(check, move |child, _cancel| work(child)),
	))
}

/// [`try_spawn_detached_root`] for work that takes no token and may open the
/// root of its task itself.
pub fn try_spawn_detached<F>(
	supervisor: &DrainSupervisor,
	work: F,
) -> Result<IsolatedHandle<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let registered = register_child(Some(supervisor), CancelPolicy::AbortTask)?;
	let hold = registered.lease.as_ref().map(drain::ChildLease::hold);
	Ok(spawn_registered(
		Inherited::default(),
		registered,
		(hold, None),
		ChildStart::Future(Box::pin(work)),
	))
}

struct ChildRecord {
	abort: AbortHandle,
	cancel: watch::Sender<bool>,
	await_cleanup: bool,
	supervisor: Option<(DrainSupervisor, u64)>,
	done: bool,
}

/// `JoinSet`-backed group of isolated child tasks supporting both collect-all
/// (call-order recovery) and fail-fast (abort siblings and join all before
/// returning) modes.
pub struct TaskGroup<T: 'static> {
	tasks: JoinSet<(usize, IsolatedOutput<T>)>,
	children: Vec<ChildRecord>,
	finished: bool,
}

impl<T: 'static> Default for TaskGroup<T> {
	fn default() -> Self {
		Self::new()
	}
}

impl<T: 'static> TaskGroup<T> {
	pub fn new() -> Self {
		Self {
			tasks: JoinSet::new(),
			children: Vec::new(),
			finished: false,
		}
	}

	pub fn len(&self) -> usize {
		self.children.len()
	}

	pub fn is_empty(&self) -> bool {
		self.children.is_empty()
	}

	fn push_inner(
		&mut self,
		inherited: Inherited,
		supervisor: Option<&DrainSupervisor>,
		policy: CancelPolicy,
		work: ChildStart<T>,
	) -> Result<usize, DrainError>
	where
		T: Send + 'static,
	{
		let index = self.children.len();
		let span = tracing::Span::current();
		let registered = register_child(supervisor, policy)?;
		let cancel_signal = registered.cancel_signal;
		let supervisor = registered.supervisor.clone();
		let own_supervisor = supervisor.as_ref().map(|(sup, _)| sup);
		let (hold, parent_hold) = child_holds(registered.lease.as_ref(), own_supervisor);
		let active_supervisor = own_supervisor
			.cloned()
			.or_else(drain::current_drain_supervisor);
		let future = LeaseGuardFuture {
			future: Box::pin(
				drain::with_active_context(active_supervisor, hold, async move {
					let output = run_child_body(inherited, work, cancel_signal).await;
					(index, output)
				})
				.instrument(span),
			),
			_lease: registered.lease,
			_parent_hold: parent_hold,
		};
		let abort = self.tasks.spawn(future);
		if let Some((sup, id)) = &supervisor {
			sup.attach_abort(*id, abort.clone());
		}
		self.children.push(ChildRecord {
			abort,
			cancel: registered.cancel_tx,
			await_cleanup: registered.await_cleanup,
			supervisor,
			done: false,
		});
		Ok(index)
	}

	/// Spawn an isolated child task into this group.
	pub fn spawn<F>(&mut self, outside: &mut OutsideTx, work: F) -> usize
	where
		F: Future<Output = T> + Send + 'static,
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::spawn");
		self.push_inner(
			Inherited::by_child(None),
			None,
			CancelPolicy::AbortTask,
			ChildStart::Future(Box::pin(work)),
		)
		.expect("default cleanup owner has no supervisor")
	}

	/// Spawn an isolated child task carrying the parent's expected Visibility
	/// Epoch (ADR 0153).
	pub fn spawn_with_epoch<F>(
		&mut self,
		outside: &mut OutsideTx,
		expected: ExpectedVisibilityEpoch,
		work: F,
	) -> usize
	where
		F: Future<Output = T> + Send + 'static,
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::spawn_with_epoch");
		self.push_inner(
			Inherited::by_child(Some(expected)),
			None,
			CancelPolicy::AbortTask,
			ChildStart::Future(Box::pin(work)),
		)
		.expect("default cleanup owner has no supervisor")
	}

	/// Spawn an isolated child task whose closure receives the child's own
	/// `&mut OutsideTx`.
	pub fn spawn_root(
		&mut self,
		outside: &mut OutsideTx,
		work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
		+ Send
		+ 'static,
	) -> usize
	where
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::spawn_root");
		self.push_inner(
			Inherited::by_child(None),
			None,
			CancelPolicy::AbortTask,
			lend_root(outside.root_check(), move |child, _cancel| work(child)),
		)
		.expect("default cleanup owner has no supervisor")
	}

	/// Spawn an isolated child task whose closure receives the child's own
	/// `&mut OutsideTx`, registered under `context`'s visibility epoch and
	/// surviving abort-cleanup owner.
	pub fn try_spawn_root_with_context(
		&mut self,
		outside: &mut OutsideTx,
		context: ChildContext,
		work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
		+ Send
		+ 'static,
	) -> Result<usize, DrainError>
	where
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::try_spawn_root_with_context");
		self.push_inner(
			Inherited::by_child(context.expected_visibility_epoch).under_lease(context.lease),
			context.cleanup.supervisor(),
			CancelPolicy::AbortTask,
			lend_root(outside.root_check(), move |child, _cancel| work(child)),
		)
	}

	/// Spawn an isolated child task with explicit Visibility Epoch and surviving
	/// abort-cleanup owner registration.
	pub fn try_spawn_with_context<F>(
		&mut self,
		outside: &mut OutsideTx,
		context: ChildContext,
		work: F,
	) -> Result<usize, DrainError>
	where
		F: Future<Output = T> + Send + 'static,
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::try_spawn_with_context");
		self.push_inner(
			Inherited::by_child(context.expected_visibility_epoch).under_lease(context.lease),
			context.cleanup.supervisor(),
			CancelPolicy::AbortTask,
			ChildStart::Future(Box::pin(work)),
		)
	}

	/// Spawn an isolated child task with cooperative async cleanup registered
	/// under `supervisor`.
	pub fn try_spawn_cancellable<F>(
		&mut self,
		outside: &mut OutsideTx,
		supervisor: DrainSupervisor,
		expected: Option<ExpectedVisibilityEpoch>,
		work: impl FnOnce(CancelSignal) -> F + Send + 'static,
	) -> Result<usize, DrainError>
	where
		F: Future<Output = T> + Send + 'static,
		T: Send + 'static,
	{
		outside.assert_current_task("TaskGroup::try_spawn_cancellable");
		self.push_inner(
			Inherited::by_child(expected),
			Some(&supervisor),
			CancelPolicy::AwaitCleanup,
			ChildStart::Factory(Box::new(move |cancel| Box::pin(work(cancel)))),
		)
	}

	fn cancel_remaining(&mut self) {
		for child in &self.children {
			if child.done {
				continue;
			}
			let _ = child.cancel.send_replace(true);
			if !child.await_cleanup {
				child.abort.abort();
			}
			if let Some((supervisor, id)) = &child.supervisor {
				supervisor.cancel_child(*id);
			}
		}
	}

	async fn next_task(
		&mut self,
	) -> Option<Result<(usize, IsolatedOutput<T>), tokio::task::JoinError>>
	where
		T: Send + 'static,
	{
		let ids: Vec<_> = self
			.children
			.iter()
			.filter(|child| !child.done)
			.map(|child| child.abort.id())
			.collect();
		crate::outside_tx::join_children(ids, self.tasks.join_next()).await
	}

	async fn drain_remaining(&mut self) -> Option<Box<dyn Any + Send + 'static>>
	where
		T: Send + 'static,
	{
		let mut first_panic = None;
		while let Some(joined) = self.next_task().await {
			match joined {
				Ok((index, _)) => {
					if let Some(record) = self.children.get_mut(index) {
						record.done = true;
					}
				}
				Err(error) if error.is_panic() => {
					if first_panic.is_none() {
						first_panic = Some(error.into_panic());
					}
				}
				Err(_) => {}
			}
		}
		first_panic
	}

	async fn join_first_inner(mut self, allow_supervisor_cancel: bool) -> Option<IsolatedOutput<T>>
	where
		T: Send + 'static,
	{
		assert!(
			!self.children.is_empty(),
			"TaskGroup::join_first requires at least one child"
		);
		let Some(joined) = self.next_task().await else {
			unreachable!("non-empty TaskGroup always yields a joined task");
		};
		let (winner, first_panic, first_cancelled) = match joined {
			Ok((index, output)) => {
				if let Some(record) = self.children.get_mut(index) {
					record.done = true;
				}
				self.cancel_remaining();
				let panic = self.drain_remaining().await;
				(Some(output), panic, None)
			}
			Err(error) if error.is_panic() => {
				let panic = error.into_panic();
				self.cancel_remaining();
				let _ = self.drain_remaining().await;
				(None, Some(panic), None)
			}
			Err(error) => {
				let by_supervisor = allow_supervisor_cancel
					&& error.is_cancelled()
					&& self.children.iter().any(|child| {
						!child.done
							&& child.abort.id() == error.id()
							&& child
								.supervisor
								.as_ref()
								.is_some_and(|(supervisor, _)| supervisor.is_draining())
					});
				self.cancel_remaining();
				let panic = self.drain_remaining().await;
				(None, panic, (!by_supervisor).then(|| error.to_string()))
			}
		};
		self.finished = true;
		if let Some(panic) = first_panic {
			std::panic::resume_unwind(panic);
		}
		if let Some(detail) = first_cancelled {
			panic!("isolated task cancelled unexpectedly: {detail}");
		}
		winner
	}

	/// Wait for the first child to finish, cancel/abort every remaining sibling,
	/// and join them all before returning the winner (ADR 0234). Panics from
	/// either the winner or any sibling during drain propagate with
	/// `resume_unwind`.
	pub async fn join_first(self) -> IsolatedOutput<T>
	where
		T: Send + 'static,
	{
		self.join_first_inner(false)
			.await
			.expect("winning child produced an output")
	}

	/// Like [`Self::join_first`], returning `None` when the winning child was
	/// cancelled because its registered [`DrainSupervisor`] is draining (for
	/// example during same-process generation takeover). Genuine panics from
	/// either the winner or any sibling during drain still propagate via
	/// `resume_unwind`.
	pub async fn join_first_unless_draining(self) -> Option<IsolatedOutput<T>>
	where
		T: Send + 'static,
	{
		self.join_first_inner(true).await
	}

	/// Cancel/abort every unfinished child and join them all before returning.
	/// Panics observed during drain propagate with `resume_unwind`.
	pub async fn abort_and_join(mut self)
	where
		T: Send + 'static,
	{
		self.cancel_remaining();
		let first_panic = self.drain_remaining().await;
		self.finished = true;
		if let Some(panic) = first_panic {
			std::panic::resume_unwind(panic);
		}
	}

	/// Collect the next finished child in completion order, returning `None`
	/// once every child has been collected. Panics propagate with
	/// `resume_unwind`.
	pub async fn join_next(&mut self) -> Option<IsolatedOutput<T>>
	where
		T: Send + 'static,
	{
		self.join_next_indexed().await.map(|(_, output)| output)
	}

	/// Like [`Self::join_next`], with the child's position in submission order
	/// so the caller can merge refusal notes in call order (ADR 0234).
	pub async fn join_next_indexed(&mut self) -> Option<(usize, IsolatedOutput<T>)>
	where
		T: Send + 'static,
	{
		let joined = self.next_task().await?;
		match joined {
			Ok((index, output)) => {
				if let Some(record) = self.children.get_mut(index) {
					record.done = true;
				}
				if self.children.iter().all(|child| child.done) {
					self.finished = true;
				}
				Some((index, output))
			}
			Err(error) if error.is_panic() => {
				let panic = error.into_panic();
				self.cancel_remaining();
				let _ = self.drain_remaining().await;
				self.finished = true;
				std::panic::resume_unwind(panic);
			}
			Err(error) => {
				self.cancel_remaining();
				let _ = self.drain_remaining().await;
				self.finished = true;
				panic!("isolated task cancelled unexpectedly: {error}");
			}
		}
	}

	/// Collect every child outcome and return them in submission (call) order.
	/// On a child panic, remaining siblings are cancelled/aborted and joined
	/// before propagating the panic with `resume_unwind`.
	pub async fn join_all_ordered(mut self) -> Vec<IsolatedOutput<T>>
	where
		T: Send + 'static,
	{
		let total = self.children.len();
		let mut slots: Vec<Option<IsolatedOutput<T>>> = (0..total).map(|_| None).collect();
		let mut first_panic: Option<Box<dyn Any + Send + 'static>> = None;
		let mut first_cancelled: Option<String> = None;

		while let Some(joined) = self.next_task().await {
			match joined {
				Ok((index, output)) => {
					if let Some(record) = self.children.get_mut(index) {
						record.done = true;
					}
					slots[index] = Some(output);
				}
				Err(error) if error.is_panic() => {
					first_panic = Some(error.into_panic());
					self.cancel_remaining();
					let _ = self.drain_remaining().await;
					break;
				}
				Err(error) => {
					first_cancelled = Some(error.to_string());
					self.cancel_remaining();
					if let Some(panic) = self.drain_remaining().await {
						first_panic = Some(panic);
					}
					break;
				}
			}
		}
		self.finished = true;
		if let Some(panic) = first_panic {
			std::panic::resume_unwind(panic);
		}
		if let Some(detail) = first_cancelled {
			panic!("isolated task cancelled unexpectedly: {detail}");
		}
		slots
			.into_iter()
			.map(|slot| slot.expect("every spawned child completed"))
			.collect()
	}
}

impl<V: 'static, E: 'static> TaskGroup<Result<V, E>> {
	/// Fail-fast join for groups of `Result<V, E>`. On the first error, panic,
	/// or external cancellation, cancels/aborts every remaining sibling and
	/// waits until every join finishes before returning or unwinding.
	pub async fn join_fail_fast(mut self) -> Result<Vec<IsolatedOutput<V>>, TaskGroupError<E>>
	where
		V: Send + 'static,
		E: Send + 'static,
	{
		let total = self.children.len();
		let mut slots: Vec<Option<IsolatedOutput<V>>> = (0..total).map(|_| None).collect();
		let mut first_failure: Option<TaskGroupError<E>> = None;
		let mut first_panic: Option<Box<dyn Any + Send + 'static>> = None;

		while let Some(joined) = self.next_task().await {
			match joined {
				Ok((index, output)) => {
					if let Some(record) = self.children.get_mut(index) {
						record.done = true;
					}
					match output.value {
						Ok(value) => {
							slots[index] = Some(IsolatedOutput {
								value,
								refusal_note: output.refusal_note,
								visibility_stale: output.visibility_stale,
							});
						}
						Err(error) => {
							first_failure = Some(TaskGroupError::Failed(IsolatedFailure {
								index,
								error,
								refusal_note: output.refusal_note,
								visibility_stale: output.visibility_stale,
							}));
							self.cancel_remaining();
							first_panic = self.drain_remaining().await;
							break;
						}
					}
				}
				Err(error) if error.is_panic() => {
					first_panic = Some(error.into_panic());
					self.cancel_remaining();
					let _ = self.drain_remaining().await;
					break;
				}
				Err(error) => {
					first_failure = Some(TaskGroupError::Cancelled {
						detail: error.to_string(),
					});
					self.cancel_remaining();
					first_panic = self.drain_remaining().await;
					break;
				}
			}
		}
		self.finished = true;
		if let Some(panic) = first_panic {
			std::panic::resume_unwind(panic);
		}
		if let Some(failure) = first_failure {
			return Err(failure);
		}
		Ok(slots
			.into_iter()
			.map(|slot| slot.expect("every spawned child completed"))
			.collect())
	}
}

impl<T: 'static> Drop for TaskGroup<T> {
	fn drop(&mut self) {
		if self.finished {
			return;
		}
		let has_await_cleanup = self
			.children
			.iter()
			.any(|child| !child.done && child.await_cleanup);
		self.cancel_remaining();
		if has_await_cleanup {
			// Keep cooperative cleanup children alive until they drop their
			// supervisor lease; AbortTask children were already aborted above.
			self.tasks.detach_all();
		}
	}
}

/// Run a root service or worker slot under a dedicated surviving
/// [`DrainSupervisor`] slot so replacement and shutdown await physical
/// database disposal of every child and nested bridge (ADR 0234, #1967).
/// Returns `None` when cancelled by a replacement generation or shutdown drain.
pub async fn run_under_drain_slot<T>(
	outside: &mut OutsideTx,
	slot: &std::sync::Arc<tokio::sync::Mutex<DrainSupervisor>>,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> Option<T>
where
	T: Send + 'static,
{
	let supervisor = RunDrains::drain_and_advance(slot).await;
	let mut group = TaskGroup::new();
	if group
		.try_spawn_root_with_context(
			outside,
			ChildContext::new().abort_under(supervisor.clone()),
			work,
		)
		.is_err()
	{
		return None;
	}
	let outcome = group.join_first_unless_draining().await;
	RunDrains::drain_if_current(slot, &supervisor).await;
	outcome.map(|output| {
		output.apply_refusal_note();
		output.value
	})
}

/// [`run_under_drain_slot`] for a loop that runs until the process stops. When
/// a database session ends without confirming its cleanup, the loop's owner
/// refuses all further work and the loop returns the error. The slot then
/// waits for that cleanup and `work` starts over on a new owner.
pub async fn run_loop_under_drain_slot<T, E>(
	outside: &mut OutsideTx,
	slot: &std::sync::Arc<tokio::sync::Mutex<DrainSupervisor>>,
	work: impl for<'a> Fn(
		&'a mut OutsideTx,
	) -> Pin<Box<dyn Future<Output = std::result::Result<T, E>> + Send + 'a>>
	+ Send
	+ Sync
	+ 'static,
) -> Option<std::result::Result<T, E>>
where
	T: Send + 'static,
	E: std::fmt::Display + Send + 'static,
{
	let work = std::sync::Arc::new(work);
	loop {
		let work = std::sync::Arc::clone(&work);
		let (result, usable) = run_under_drain_slot(outside, slot, move |child| {
			Box::pin(async move {
				let result = work(&mut *child).await;
				(result, child.is_usable())
			})
		})
		.await?;
		match result {
			Err(error) if !usable => {
				tracing::warn!(%error, "a database session ended unconfirmed; its loop starts over");
				tokio::time::sleep(LOOP_RESTART_DELAY).await;
			}
			result => return Some(result),
		}
	}
}

/// Keeps a loop that cannot confirm its cleanup from starting over in a hurry.
const LOOP_RESTART_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(test)]
mod tests;
