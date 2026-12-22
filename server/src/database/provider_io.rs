//! The server never calls a model or embedding provider, or resolves a
//! provider's credentials, while the calling task holds a database transaction
//! open (ADR 0224, #1823). A call can wait minutes; locks held across it stall
//! every other session that needs the same rows, and an in-process wait on
//! such a session is a cycle PostgreSQL cannot see.
//!
//! Debug builds, which include tests, count the transactions each task has
//! open and panic when a provider call starts while the count is above zero.
//! A task that opens a second transaction while it holds one gets a warning
//! with a backtrace; #1853 turns that into a failure. Release builds count
//! nothing.
//!
//! A task is a Tokio task, or the thread when the code runs outside one, such
//! as a test body under `block_on`.
use aidash_application::{
	OutsideTx, TaskGroup,
	task_group::{
		ChildContext, CleanupOwner, DrainError, DrainSupervisor, IsolatedHandle, IsolatedOutput,
		TaskGroupError, try_spawn_independent_root,
	},
};
use std::{future::Future, pin::Pin};

/// Establish the execution owner's lifetime scope for `run_root` calls.
pub async fn run_owner<T>(work: impl Future<Output = T>) -> T {
	super::disposal::run_owner(OutsideTx::with_owner(work)).await
}

/// Lend the server task's capability with strict transaction checks.
pub async fn run_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	OutsideTx::with_root(require_closed, work).await
}

/// Run a complete provider exchange, including response consumption.
pub async fn dispatch<T>(outside: &mut OutsideTx, exchange: impl AsyncFnOnce() -> T) -> T {
	outside
		.exclusive(async || {
			require_closed("provider dispatch");
			exchange().await
		})
		.await
}

tokio::task_local! {
	/// A path that still calls a provider inside its transaction. #1823's
	/// second PR moves each one out and removes its marker.
	static KNOWN_EXCEPTION: &'static str;
}

/// Run `work`, a path that still calls a provider while it holds a
/// transaction, without the check. `path` names it in the exception list of
/// ADR 0224; the static check `provider-io-outside-transactions` lists the
/// same paths.
pub(crate) async fn known_exception<F: Future>(path: &'static str, work: F) -> F::Output {
	KNOWN_EXCEPTION.scope(path, work).await
}

/// Run database work that shares a `tokio::select!` or `tokio::join!` with a
/// worker step or provider call on its own Tokio task, so its short-lived
/// transactions never collide with the caller task's per-task transaction count
/// (ADR 0224, #1967). Dropping the returned future aborts the spawned task.
#[cfg(test)]
pub(crate) async fn isolated_task<F>(work: F) -> F::Output
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	isolated_task_scoped(work).await.value
}

/// Run `work` against a freshly created local [`DrainSupervisor`], always
/// awaiting [`DrainSupervisor::abort_and_drain`] on `Ok`, `Err`, and panic
/// unwind before returning or resuming the original panic (ADR 0234).
pub(crate) async fn with_local_drain<T>(work: impl AsyncFnOnce(DrainSupervisor) -> T) -> T {
	use futures_util::FutureExt as _;
	use std::panic::AssertUnwindSafe;

	let supervisor = DrainSupervisor::new(1);
	let outcome = AssertUnwindSafe(work(supervisor.clone()))
		.catch_unwind()
		.await;
	supervisor.abort_and_drain().await;
	match outcome {
		Ok(value) => value,
		Err(panic) => std::panic::resume_unwind(panic),
	}
}

/// Like [`isolated_task`], returning the child's isolated `refusal_note` and
/// Visibility Epoch staleness flag so the caller can merge or reject adoption.
/// Registers with a fresh [`DrainSupervisor`] when the caller does not hold a
/// longer-lived one, draining physical disposals before returning or unwinding.
#[cfg(test)]
pub(crate) async fn isolated_task_scoped<F>(work: F) -> IsolatedOutput<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	with_local_drain(async move |supervisor| {
		isolated_task_under(&supervisor, work)
			.await
			.expect("fresh supervisor is open")
	})
	.await
}

/// Like [`isolated_task`], inheriting the enclosing [`DrainSupervisor`] when
/// present so parent cancellation keeps the recovery/authority fence held until
/// physical disposal completes, and returning [`DrainError`] if that supervisor
/// is already draining (ADR 0234, #1967).
pub(crate) async fn try_isolated_task<F>(work: F) -> std::result::Result<F::Output, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	Ok(try_isolated_task_scoped(work).await?.value)
}

pub(crate) async fn try_isolated_task_scoped<F>(
	work: F,
) -> std::result::Result<IsolatedOutput<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	match aidash_application::task_group::current_drain_supervisor() {
		Some(supervisor) => isolated_task_under(&supervisor, work).await,
		None => Ok(with_local_drain(async move |supervisor| {
			isolated_task_under(&supervisor, work)
				.await
				.expect("fresh supervisor is open")
		})
		.await),
	}
}

/// Run an isolated database task registered with a surviving [`DrainSupervisor`]
/// so parent cancellation keeps the recovery/authority fence held until the
/// child finishes unwinding and dropping its transactions (ADR 0234, #1967).
pub(crate) async fn isolated_task_under<F>(
	supervisor: &DrainSupervisor,
	work: F,
) -> std::result::Result<IsolatedOutput<F::Output>, DrainError>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let handle = try_spawn_independent_root(
		require_closed,
		CleanupOwner::AbortUnder(supervisor.clone()),
		None,
		move |_child| Box::pin(super::disposal::run_owner(work)),
	)?;
	Ok(handle.join().await)
}

/// Run fenced blob-store I/O (ADR 0239: generation-scoped deletes, staged
/// stream publication) on its own task root, lending the child its
/// `&mut OutsideTx` for `FencedBlobs`. For edges that cannot reach a token:
/// maintenance loops and cleanup tasks already run under an isolated root
/// they cannot reach, so a nested `run_root` would panic. Code that holds a
/// token calls `FencedBlobs` directly instead.
///
/// The calling task waits for the child, so a transaction it held would span
/// the I/O exactly as if it ran inline: the call refuses one first. Dropping
/// the returned future aborts the child.
pub(crate) async fn blob_io<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> T
where
	T: Send + 'static,
{
	require_closed("blob io");
	spawn_blob_io(work).await
}

/// [`blob_io`] without the caller-side check. Object and tus writers and Node
/// purge still call it with their transaction open until #2015 moves them out;
/// they waited for the same I/O inline before. The Task Layer outbox runs up
/// to eight commands concurrently on one task (`buffer_unordered`). A sibling
/// command's short transaction is counted on that task while this command
/// holds none, so the caller-side count cannot tell them apart. The command's
/// own steps keep every transaction closed before calling (outbox §1716a/b);
/// the child root still checks its own task.
pub(crate) async fn blob_io_beside_siblings<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> T
where
	T: Send + 'static,
{
	spawn_blob_io(work).await
}

/// Run `work` on a task root of its own beside the blob I/O the caller is about
/// to do with `outside`, such as the renewal of the leases that I/O relies on.
/// Dropping the handle aborts it.
pub(crate) fn beside_blob_io<T>(
	outside: &mut OutsideTx,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	outside.assert_current_task("beside_blob_io");
	start_blob_io(work)
}

async fn spawn_blob_io<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> T
where
	T: Send + 'static,
{
	start_blob_io(work).join().await.value
}

fn start_blob_io<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	// The sweep's lock bound is task-local and would not reach the child: a
	// sweep pass's reservation or marker transaction would otherwise wait on
	// a lock without limit instead of skipping the item (`sweep::bounded`).
	let bounded = super::sweep::active();
	// Cancelling the caller must leave an owner that waits for this child. A
	// supervised caller passes its own hold on to the child; a worker step has
	// a supervisor but no hold, and that supervisor stays open until the step
	// ended (`task_group::under_drain_supervisor`).
	let supervisor = match aidash_application::task_group::current_drain_supervisor() {
		Some(supervisor) if !aidash_application::task_group::has_disposal_hold() => supervisor,
		_ => DrainSupervisor::new(1),
	};
	try_spawn_independent_root(
		require_closed,
		CleanupOwner::AbortUnder(supervisor),
		None,
		move |child| {
			Box::pin(super::disposal::run_owner(async move {
				if bounded {
					super::sweep::bounded(work(child)).await
				} else {
					work(child).await
				}
			}))
		},
	)
	.expect("the supervisor stays open while its caller runs")
}

/// Run independent background loops through [`TaskGroup`] fail-fast mode on a
/// dedicated coordinator root (ADR 0220, ADR 0224, ADR 0234, #1928) registered
/// with a surviving [`DrainSupervisor`] so parent cancellation fences recovery
/// until the coordinator and every admitted child loop finish physical
/// disposal. Giving the coordinator its own task root prevents
/// `duplicate OutsideTx root` when maintenance groups nest (such as
/// `operations::run` invoking `reclamation::run`).
pub(crate) async fn join_isolated_under<T, E>(
	supervisor: &DrainSupervisor,
	loops: impl IntoIterator<
		Item = Pin<Box<dyn Future<Output = std::result::Result<T, E>> + Send + 'static>>,
	>,
) -> std::result::Result<Vec<IsolatedOutput<T>>, TaskGroupError<E>>
where
	T: Send + 'static,
	E: Send + 'static,
{
	require_closed("join_isolated");
	let loops: Vec<_> = loops.into_iter().collect();
	let loop_supervisor = supervisor.clone();
	let coordinator = match try_spawn_independent_root(
		require_closed,
		CleanupOwner::AbortUnder(supervisor.clone()),
		None,
		move |outside| {
			Box::pin(async move {
				let mut group = TaskGroup::new();
				for work in loops {
					if let Err(error) = group.try_spawn_with_context(
						outside,
						ChildContext::new().abort_under(loop_supervisor.clone()),
						super::disposal::run_owner(work),
					) {
						return Err(TaskGroupError::Cancelled {
							detail: error.to_string(),
						});
					}
				}
				group.join_fail_fast().await
			})
		},
	) {
		Ok(handle) => handle,
		Err(error) => {
			return Err(TaskGroupError::Cancelled {
				detail: error.to_string(),
			});
		}
	};
	coordinator.join().await.value
}

/// Refuse a provider call while this task holds a transaction (ADR 0224).
/// `call` names the call in the panic message.
#[track_caller]
pub(crate) fn require_no_transaction(call: &'static str) {
	#[cfg(any(debug_assertions, test))]
	{
		if KNOWN_EXCEPTION.try_with(|_| ()).is_ok() {
			return;
		}
		require_closed(call);
	}
	#[cfg(not(any(debug_assertions, test)))]
	let _ = call;
}

/// A legacy provider exception cannot authorize a capability root.
#[track_caller]
fn require_closed(call: &'static str) {
	#[cfg(any(debug_assertions, test))]
	{
		let open = counted::open();
		assert!(
			open == 0,
			"{call} started while this task holds {open} open database transaction(s); \
			 commit or drop them before the provider call (ADR 0224)"
		);
	}
	#[cfg(not(any(debug_assertions, test)))]
	let _ = call;
}

/// One transaction this task holds open. Dropping it, including when a
/// cancelled future drops the transaction, closes the count.
pub(crate) struct Held {
	#[cfg(any(debug_assertions, test))]
	key: Option<counted::Key>,
}

impl Held {
	pub(crate) fn enter() -> Self {
		Self {
			#[cfg(any(debug_assertions, test))]
			key: counted::enter(),
		}
	}
}

#[cfg(any(debug_assertions, test))]
impl Drop for Held {
	fn drop(&mut self) {
		if let Some(key) = self.key.take() {
			counted::leave(key);
		}
	}
}

/// The number of transactions this task holds open, for tests.
#[cfg(test)]
pub(crate) fn open() -> usize {
	counted::open()
}

#[cfg(any(debug_assertions, test))]
mod counted {
	use std::collections::{HashMap, HashSet};
	use std::sync::{LazyLock, Mutex};

	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	pub(super) enum Key {
		Task(tokio::task::Id),
		Thread(std::thread::ThreadId),
	}

	static OPEN: LazyLock<Mutex<HashMap<Key, usize>>> = LazyLock::new(Default::default);
	/// Backtraces already warned about. A disabled backtrace prints the same
	/// text every time, so without `RUST_LIB_BACKTRACE=1` one warning stands
	/// for all of them.
	static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
	const MAX_WARNED: usize = 256;

	fn current() -> Key {
		tokio::task::try_id()
			.map(Key::Task)
			.unwrap_or_else(|| Key::Thread(std::thread::current().id()))
	}

	pub(super) fn open() -> usize {
		let key = current();
		OPEN.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.get(&key)
			.copied()
			.unwrap_or(0)
	}

	pub(super) fn enter() -> Option<Key> {
		let key = current();
		let held = {
			let mut open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
			let count = open.entry(key).or_default();
			*count += 1;
			*count
		};
		if held > 1 {
			second(held);
		}
		Some(key)
	}

	pub(super) fn leave(key: Key) {
		let mut open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		if let Some(count) = open.get_mut(&key) {
			*count -= 1;
			if *count == 0 {
				open.remove(&key);
			}
		}
	}

	/// ADR 0220 allows a second transaction only through an explicit
	/// protocol. Until #1853 lists and fails the others, name them.
	fn second(held: usize) {
		let backtrace = std::backtrace::Backtrace::capture().to_string();
		let mut warned = WARNED
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner());
		if warned.len() >= MAX_WARNED || !warned.insert(backtrace.clone()) {
			return;
		}
		drop(warned);
		tracing::warn!(
			held,
			%backtrace,
			"a task opened another database transaction while it holds one (#1853)"
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_provider_call_outside_any_transaction_passes() {
		require_no_transaction("test provider call");
	}

	#[tokio::test]
	#[should_panic(expected = "open database transaction")]
	async fn a_provider_call_inside_a_transaction_panics() {
		let _held = Held::enter();
		require_no_transaction("test provider call");
	}

	#[tokio::test]
	async fn a_dropped_transaction_no_longer_counts() {
		let held = Held::enter();
		assert_eq!(open(), 1);
		drop(held);
		assert_eq!(open(), 0);
		require_no_transaction("test provider call");
	}

	#[tokio::test]
	async fn a_known_exception_passes_while_its_transaction_is_open() {
		let _held = Held::enter();
		known_exception("test path", async {
			require_no_transaction("test provider call");
		})
		.await;
	}

	#[tokio::test]
	async fn another_task_does_not_see_this_tasks_transaction() {
		let _held = Held::enter();
		tokio::spawn(async { require_no_transaction("test provider call") })
			.await
			.unwrap();
	}

	#[tokio::test]
	async fn isolated_task_in_select_does_not_collide_with_provider_call() {
		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

		let background = isolated_task(async move {
			let _held = Held::enter();
			let _ = entered_tx.send(());
			let _ = release_rx.await;
		});

		let work = async {
			entered_rx.await.unwrap();
			assert_eq!(open(), 0);
			require_no_transaction("test provider call");
		};

		tokio::select! {
			() = work => {}
			() = background => panic!("background transaction should still be pending"),
		}
		assert_eq!(open(), 0);
	}

	#[tokio::test]
	async fn isolated_task_aborts_when_dropped() {
		let (started_tx, started_rx) = tokio::sync::oneshot::channel();
		let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();

		struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
		impl Drop for NotifyOnDrop {
			fn drop(&mut self) {
				if let Some(tx) = self.0.take() {
					let _ = tx.send(());
				}
			}
		}

		let mut task = Box::pin(isolated_task(async move {
			let _held = Held::enter();
			let _guard = NotifyOnDrop(Some(dropped_tx));
			let _ = started_tx.send(());
			std::future::pending::<()>().await;
		}));

		tokio::select! {
			() = &mut task => panic!("isolated task should stay pending"),
			result = started_rx => result.unwrap(),
		}
		drop(task);
		tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx)
			.await
			.expect("dropped isolated_task should abort spawned task")
			.unwrap();
	}

	#[tokio::test]
	async fn isolated_task_propagates_refusal_note_when_scoped() {
		use aidash_application::authorization::refusal_note::{self, Note};
		use aidash_domain::tool::RefusalCheck;

		let note = refusal_note::within(async {
			let ((), returned) = isolated_task(refusal_note::scoped(async {
				refusal_note::set(Note::new(RefusalCheck::Policy, Some("inference.run")));
			}))
			.await;
			if let Some(note) = returned {
				refusal_note::set(note);
			}
			refusal_note::take()
		})
		.await;

		assert_eq!(
			note,
			Some(Note::new(RefusalCheck::Policy, Some("inference.run")))
		);
	}

	#[tokio::test]
	async fn isolated_task_scoped_merges_refusal_note_and_blocks_known_exception() {
		use aidash_application::authorization::refusal_note::{self, Note};
		use aidash_domain::tool::RefusalCheck;

		let note = refusal_note::within(async {
			let output = known_exception(
				"parent exception",
				isolated_task_scoped(async {
					assert!(KNOWN_EXCEPTION.try_with(|_| ()).is_err());
					refusal_note::set(Note::new(RefusalCheck::Catalog, Some("child.check")));
					42
				}),
			)
			.await;
			assert_eq!(output.value, 42);
			assert!(!output.visibility_stale);
			output.apply_refusal_note();
			refusal_note::take()
		})
		.await;

		assert_eq!(
			note,
			Some(Note::new(RefusalCheck::Catalog, Some("child.check")))
		);
	}

	#[tokio::test]
	#[should_panic(expected = "open database transaction")]
	async fn isolated_task_child_checks_strict_closed_root() {
		let _held = Held::enter();
		known_exception("parent exception", async {
			// Child runs under its own OutsideTx root with require_closed; opening
			// a transaction and invoking require_closed inside still panics.
			isolated_task(async {
				let _child_held = Held::enter();
				require_closed("child dispatch");
			})
			.await;
		})
		.await;
	}

	#[tokio::test]
	async fn isolated_task_inherits_current_tracing_span() {
		use tracing::Instrument as _;

		let subscriber = tracing_subscriber::registry();
		let dispatch = tracing::Dispatch::new(subscriber);
		let _default = tracing::dispatcher::set_default(&dispatch);
		let span = tracing::info_span!("parent_provider_io_span");
		let expected_id = span.id();
		assert!(expected_id.is_some());

		let child_span_id = run_owner(run_root(async move |outside| {
			aidash_application::spawn_isolated(outside, async { tracing::Span::current().id() })
				.join()
				.await
				.value
		}))
		.instrument(span)
		.await;

		assert_eq!(child_span_id, expected_id);
	}

	#[tokio::test]
	async fn blob_io_carries_the_sweep_lock_bound_into_its_task_root() {
		let probe = || blob_io(|_| Box::pin(async { super::super::sweep::active() }));
		assert!(!probe().await);
		assert!(super::super::sweep::bounded(probe()).await);
		assert!(
			super::super::sweep::bounded(blob_io_beside_siblings(|_| {
				Box::pin(async { super::super::sweep::active() })
			}))
			.await
		);
	}
}
