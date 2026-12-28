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
use super::task_scope::CapturedTaskScope;
use aidash_application::{
	OutsideTx,
	task_group::{
		CleanupOwner, DrainError, DrainSupervisor, IsolatedHandle, IsolatedOutput,
		try_spawn_independent_root,
	},
};
use std::{future::Future, pin::Pin};

/// Establish the execution owner's lifetime scope for `run_root` calls.
pub fn run_owner<T>(work: impl Future<Output = T>) -> impl Future<Output = T> {
	super::disposal::run_owner(OutsideTx::with_owner(work))
}

/// Lend the server task's capability with strict transaction checks.
pub async fn run_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	OutsideTx::with_root(require_closed, work).await
}

/// Run one call of a test on the token of its own task. `outside-tx-roots`
/// refuses it outside tests.
#[doc(hidden)]
pub async fn test_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	run_owner(run_root(work)).await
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

/// Issue the single-use ADR 0224 exception token for the sole HTTP send of
/// Drive personal indexing (#1908). `scripts/static_checks.py` restricts
/// calls to `server/src/apps/drives/index.rs`.
pub(crate) async fn with_drive_personal_index_send<T>(
	_access: &crate::authorization::access::Access,
	work: impl AsyncFnOnce(aidash_application::outside_tx::drive_index::DrivePersonalIndexSend) -> T,
) -> T {
	aidash_application::outside_tx::drive_index::with_single_send(work).await
}

/// Run database work that shares a `tokio::select!` or `tokio::join!` with a
/// worker step or provider call on its own Tokio task, so its short-lived
/// transactions never collide with the caller task's per-task transaction count
/// (ADR 0224, #1967). Dropping the returned future aborts the spawned task.
#[cfg(test)]
pub(crate) fn isolated_task<F>(work: F) -> impl Future<Output = F::Output> + Send
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(work);
	async move { isolated_task_scoped_boxed(work).await.value }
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
pub(crate) fn isolated_task_scoped<F>(
	work: F,
) -> impl Future<Output = IsolatedOutput<F::Output>> + Send
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(work);
	isolated_task_scoped_boxed(work)
}

#[cfg(test)]
async fn isolated_task_scoped_boxed<T: Send + 'static>(
	work: Pin<Box<dyn Future<Output = T> + Send>>,
) -> IsolatedOutput<T> {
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
pub(crate) fn try_isolated_task<F>(
	work: F,
) -> impl Future<Output = std::result::Result<F::Output, DrainError>> + Send
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(work);
	async move { Ok(try_isolated_task_scoped_boxed(work).await?.value) }
}

pub(crate) fn try_isolated_task_scoped<F>(
	work: F,
) -> impl Future<Output = std::result::Result<IsolatedOutput<F::Output>, DrainError>> + Send
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(work);
	try_isolated_task_scoped_boxed(work)
}

async fn try_isolated_task_scoped_boxed<T: Send + 'static>(
	work: Pin<Box<dyn Future<Output = T> + Send>>,
) -> std::result::Result<IsolatedOutput<T>, DrainError> {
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

type RootWork<T> = Box<
	dyn for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>> + Send,
>;

/// Run closure-scoped work on an isolated Tokio task with its own `OutsideTx`
/// root (pre-PR 5/6 adapter boundary until `ExecutionTool` and `Home::complete`
/// thread `&mut OutsideTx`), inheriting the enclosing [`DrainSupervisor`] when
/// present so parent cancellation keeps the recovery/authority fence held until
/// physical disposal completes (ADR 0234, #1967, #1992).
pub(crate) fn try_isolated_root<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> impl Future<Output = std::result::Result<T, DrainError>> + Send
where
	T: Send + 'static,
{
	let work: RootWork<T> = Box::new(work);
	async move { Ok(try_isolated_root_scoped_boxed(work).await?.value) }
}

pub(crate) fn try_isolated_root_scoped<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> impl Future<Output = std::result::Result<IsolatedOutput<T>, DrainError>> + Send
where
	T: Send + 'static,
{
	let work: RootWork<T> = Box::new(work);
	try_isolated_root_scoped_boxed(work)
}

async fn try_isolated_root_scoped_boxed<T: Send + 'static>(
	work: RootWork<T>,
) -> std::result::Result<IsolatedOutput<T>, DrainError> {
	match aidash_application::task_group::current_drain_supervisor() {
		Some(supervisor) => isolated_root_under(&supervisor, work).await,
		None => Ok(with_local_drain(async move |supervisor| {
			isolated_root_under(&supervisor, work)
				.await
				.expect("fresh supervisor is open")
		})
		.await),
	}
}

/// Run a loop that lasts as long as the process on a token of its own. A token
/// refuses all further work once one database session ended without a confirmed
/// cleanup, so a loop that logged the refusals and went on would never work
/// again. It returns the error instead, and `work` starts over on a new task
/// and token. Any other end of `work` ends the service.
pub async fn run_service<E>(
	name: &'static str,
	work: impl for<'a> Fn(
		&'a mut OutsideTx,
	) -> Pin<Box<dyn Future<Output = std::result::Result<(), E>> + Send + 'a>>
	+ Send
	+ Sync
	+ 'static,
) -> std::result::Result<(), E>
where
	E: From<aidash_application::Error> + std::fmt::Display + Send + 'static,
{
	/// Keeps a loop that cannot confirm its cleanup from starting over in a hurry.
	const RESTART_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
	let work = std::sync::Arc::new(work);
	loop {
		let work = std::sync::Arc::clone(&work);
		let (ended, usable) = try_isolated_root(move |outside| {
			Box::pin(async move {
				let ended = work(&mut *outside).await;
				(ended, outside.is_usable())
			})
		})
		.await
		.map_err(|_| {
			E::from(aidash_application::Error::Unavailable(format!(
				"{name} draining"
			)))
		})?;
		match ended {
			Err(error) if !usable => {
				tracing::warn!(service = name, %error, "a database session ended unconfirmed; the service starts over");
				tokio::time::sleep(RESTART_DELAY).await;
			}
			ended => return ended,
		}
	}
}

/// Run closure-scoped work registered with a surviving [`DrainSupervisor`] so
/// parent cancellation keeps the recovery/authority fence held until the child
/// finishes unwinding and dropping its transactions (ADR 0234, #1967). The
/// caller waits for the child as part of its own unit of work, so the child
/// checks the caller's Visibility Epoch, and a child refused as Stale leaves
/// the caller refused too (ADR 0153).
pub(crate) fn spawn_isolated_root_under<T>(
	supervisor: &DrainSupervisor,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> std::result::Result<IsolatedHandle<T>, DrainError>
where
	T: Send + 'static,
{
	let scope = CapturedTaskScope::capture();
	try_spawn_independent_root(
		require_closed,
		CleanupOwner::AbortUnder(supervisor.clone()),
		super::visibility::inherited(),
		move |child| Box::pin(super::disposal::run_owner(scope.scope(work(child)))),
	)
}

pub(crate) fn isolated_root_under<'s, T>(
	supervisor: &'s DrainSupervisor,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> impl Future<Output = std::result::Result<IsolatedOutput<T>, DrainError>> + Send + 's
where
	T: Send + 'static,
{
	let work: RootWork<T> = Box::new(work);
	async move {
		let handle = spawn_isolated_root_under(supervisor, work)?;
		join_isolated_child(supervisor, handle).await
	}
}

/// Run fenced blob-store I/O (ADR 0255: generation-scoped deletes, staged
/// stream publication) on its own task root, lending the child its
/// `&mut OutsideTx` for `FencedBlobs`. For edges that cannot reach a token:
/// maintenance loops and cleanup tasks already run under an isolated root
/// they cannot reach, so a nested `run_root` would panic. Code that holds a
/// token calls `FencedBlobs` directly instead.
///
/// The calling task waits for the child, so a transaction it held would span
/// the I/O exactly as if it ran inline: the call refuses one first. Dropping
/// the returned future aborts the child, and whoever drains the caller waits
/// for it.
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

/// [`blob_io`] without the caller-side check, for work that shares its task
/// with siblings. The Task Layer outbox runs up to eight commands concurrently
/// on one task (`buffer_unordered`). A sibling command's short transaction is
/// counted on that task while this command holds none, so the caller-side count
/// cannot tell them apart. The command's own steps keep every transaction
/// closed before calling (outbox §1716a/b); the child root still checks its own
/// task.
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
/// Dropping the handle aborts it. It is no part of the caller's unit of work,
/// so it is not held to the caller's Visibility Epoch.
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
	start_blob_io(None, work)
}

async fn spawn_blob_io<T>(
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> T
where
	T: Send + 'static,
{
	let output = start_blob_io(super::visibility::inherited(), work)
		.join()
		.await;
	if output.visibility_stale {
		super::visibility::adopt_stale_child();
	}
	output.apply_refusal_note();
	output.value
}

/// The child has a supervisor of its own that never drains, so its caller is
/// never refused, and it passes its caller's drain barrier on.
fn start_blob_io<T>(
	expected: Option<aidash_application::task_group::ExpectedVisibilityEpoch>,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> IsolatedHandle<T>
where
	T: Send + 'static,
{
	let scope = CapturedTaskScope::capture();
	try_spawn_independent_root(
		require_closed,
		CleanupOwner::AbortUnder(DrainSupervisor::new(1)),
		expected,
		move |child| Box::pin(super::disposal::run_owner(scope.scope(work(child)))),
	)
	.expect("a fresh supervisor is open")
}

async fn join_isolated_child<T>(
	supervisor: &DrainSupervisor,
	handle: IsolatedHandle<T>,
) -> std::result::Result<IsolatedOutput<T>, DrainError> {
	match handle.try_join().await {
		Ok(output) => {
			if output.visibility_stale {
				super::visibility::adopt_stale_child();
			}
			Ok(output)
		}
		// Only the supervisor cancels a child whose handle is still held.
		Err(_) if supervisor.is_draining() => Err(DrainError::Draining {
			generation: supervisor.generation(),
		}),
		Err(cancelled) => panic!("{cancelled}"),
	}
}

/// The context of a grouped child: aborted under `supervisor`, and held to the
/// Visibility Epoch of the task that spawns it (ADR 0153, ADR 0234).
fn child_context(supervisor: &DrainSupervisor) -> aidash_application::task_group::ChildContext {
	aidash_application::task_group::ChildContext {
		expected_visibility_epoch: super::visibility::inherited(),
		cleanup: CleanupOwner::AbortUnder(supervisor.clone()),
		lease: None,
	}
}

/// Run an isolated database task registered with a surviving [`DrainSupervisor`]
/// so parent cancellation keeps the recovery/authority fence held until the
/// child finishes unwinding and dropping its transactions (ADR 0234, #1967).
/// `work` gets no token, so it may open the child's one root itself.
pub(crate) fn isolated_task_under<'a, F>(
	supervisor: &'a DrainSupervisor,
	work: F,
) -> impl Future<Output = std::result::Result<IsolatedOutput<F::Output>, DrainError>> + Send + 'a
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(work);
	async move {
		let handle = aidash_application::task_group::try_spawn_independent(
			CleanupOwner::AbortUnder(supervisor.clone()),
			super::visibility::inherited(),
			super::disposal::run_owner(CapturedTaskScope::capture().scope(work)),
		)?;
		join_isolated_child(supervisor, handle).await
	}
}

async fn with_drain_supervisor<T>(
	work: impl AsyncFnOnce(DrainSupervisor) -> std::result::Result<T, DrainError>,
) -> std::result::Result<T, DrainError> {
	match aidash_application::task_group::current_drain_supervisor() {
		Some(supervisor) => work(supervisor).await,
		None => Ok(with_local_drain(work)
			.await
			.expect("fresh supervisor is open")),
	}
}

/// Run `tasks` concurrently inside one isolated root and [`TaskGroup`], calling
/// `on_item` in completion order. Returning [`std::ops::ControlFlow::Break`]
/// cancels and joins every remaining child before returning (ADR 0234). A child
/// refused as Stale ends the search the same way, and the search fails.
pub(crate) async fn search_isolated_tasks<S, T, R, F>(
	tasks: Vec<F>,
	mut state: S,
	mut on_item: impl FnMut(&mut S, T) -> std::ops::ControlFlow<R> + Send + 'static,
) -> std::result::Result<IsolatedOutput<std::result::Result<R, S>>, DrainError>
where
	S: Send + 'static,
	F: Future<Output = T> + Send + 'static,
	T: Send + 'static,
	R: Send + 'static,
{
	if tasks.is_empty() {
		return Ok(IsolatedOutput {
			value: Err(state),
			refusal_note: None,
			visibility_stale: false,
		});
	}
	with_drain_supervisor(async move |supervisor| {
		let child_supervisor = supervisor.clone();
		let output = isolated_root_under(&supervisor, move |child| {
			Box::pin(async move {
				let mut group = aidash_application::TaskGroup::new();
				for task in tasks {
					let context = child_context(&child_supervisor);
					let task = CapturedTaskScope::capture().scope(task);
					if let Err(error) = group.try_spawn_with_context(child, context, task) {
						group.abort_and_join().await;
						return Err(error);
					}
				}
				let mut notes = vec![None; group.len()];
				let mut found = None;
				while let Some((index, item)) = group.join_next_indexed().await {
					notes[index] = item.refusal_note;
					// The candidates were chosen at an epoch that has passed.
					if item.visibility_stale {
						super::visibility::adopt_stale_child();
						break;
					}
					if let std::ops::ControlFlow::Break(value) = on_item(&mut state, item.value) {
						found = Some(value);
						break;
					}
				}
				group.abort_and_join().await;
				aidash_application::task_group::merge_refusal_notes(notes);
				Ok(match found {
					Some(found) => Ok(found),
					None => Err(state),
				})
			})
		})
		.await?;
		output.apply_refusal_note();
		Ok(IsolatedOutput {
			value: output.value?,
			refusal_note: None,
			visibility_stale: output.visibility_stale,
		})
	})
	.await
}

/// Run `tasks` with at most `limit` concurrent active executions inside one
/// isolated root and [`TaskGroup`], returning results in submission order.
/// Dropping the caller cancels and joins remaining children while keeping the
/// enclosing [`DrainSupervisor`] cleanup fence held (ADR 0234).
pub(crate) async fn join_isolated_tasks_ordered<T, F>(
	tasks: Vec<F>,
	limit: usize,
) -> std::result::Result<Vec<T>, DrainError>
where
	F: Future<Output = T> + Send + 'static,
	T: Send + 'static,
{
	if tasks.is_empty() {
		return Ok(Vec::new());
	}
	let limit = limit.max(1);
	with_drain_supervisor(async move |supervisor| {
		let child_supervisor = supervisor.clone();
		let output = isolated_root_under(&supervisor, move |child| {
			Box::pin(async move {
				let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(limit));
				let mut group = aidash_application::TaskGroup::new();
				for task in tasks {
					let semaphore = std::sync::Arc::clone(&semaphore);
					let context = child_context(&child_supervisor);
					let task = CapturedTaskScope::capture().scope(task);
					if let Err(error) = group.try_spawn_with_context(child, context, async move {
						let _permit = semaphore
							.acquire_owned()
							.await
							.expect("concurrency semaphore remains open");
						task.await
					}) {
						group.abort_and_join().await;
						return Err(error);
					}
				}
				Ok(group
					.join_all_ordered()
					.await
					.into_iter()
					.map(|item| {
						item.apply_refusal_note();
						if item.visibility_stale {
							super::visibility::adopt_stale_child();
						}
						item.value
					})
					.collect())
			})
		})
		.await?;
		output.apply_refusal_note();
		output.value
	})
	.await
}

/// Spawn a detached background task with its own `&mut OutsideTx` root
/// registered with a named [`DrainSupervisor`] slot from
/// `RunDrains::service_slot` so shutdown awaits physical database disposal
/// before returning (ADR 0234). Registration happens before this returns, so a
/// shutdown that starts later always finds the task. While the slot drains,
/// `work` is dropped instead of starting after the drain, and the caller gets
/// the refusal.
pub(crate) fn spawn_detached_root_under<F>(
	slot: std::sync::Arc<tokio::sync::Mutex<DrainSupervisor>>,
	work: F,
) -> std::result::Result<tokio::task::JoinHandle<()>, DrainError>
where
	F: for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>
		+ Send
		+ 'static,
{
	spawn_registered_detached(slot, |supervisor| {
		aidash_application::task_group::try_spawn_detached_root(
			require_closed,
			supervisor,
			move |child| Box::pin(super::disposal::run_owner(work(child))),
		)
	})
}

fn spawn_registered_detached(
	slot: std::sync::Arc<tokio::sync::Mutex<DrainSupervisor>>,
	spawn: impl FnOnce(&DrainSupervisor) -> std::result::Result<IsolatedHandle<()>, DrainError>,
) -> std::result::Result<tokio::task::JoinHandle<()>, DrainError> {
	/// Two registrations never meet at the slot's lock, so a slot found locked
	/// below is held by a drain, which keeps the lock until it has finished.
	static REGISTERING: std::sync::Mutex<()> = std::sync::Mutex::new(());
	let spawned = {
		let _registering = REGISTERING
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		match slot.try_lock() {
			Ok(supervisor) => spawn(&supervisor),
			Err(_) => Err(DrainError::ServiceDraining),
		}
	};
	let handle = spawned.inspect_err(|error| {
		tracing::warn!(%error, "a background task was refused");
	})?;
	Ok(tokio::spawn(async move {
		let _ = handle.try_join().await;
	}))
}

/// Spawn a detached background task registered with a named [`DrainSupervisor`]
/// slot from `RunDrains::service_slot` so shutdown awaits physical database
/// disposal before returning (ADR 0234). `work` gets no token, so it may open
/// the child's one root itself.
pub(crate) fn spawn_detached_under<F>(
	slot: std::sync::Arc<tokio::sync::Mutex<DrainSupervisor>>,
	work: F,
) -> std::result::Result<tokio::task::JoinHandle<()>, DrainError>
where
	F: Future<Output = ()> + Send + 'static,
{
	let work: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(work);
	spawn_registered_detached(slot, |supervisor| {
		aidash_application::task_group::try_spawn_detached(
			supervisor,
			super::disposal::run_owner(work),
		)
	})
}

/// Run `items` with at most `limit` concurrent active items inside one
/// isolated root and [`TaskGroup`], giving each item its own isolated Tokio
/// task and `&mut OutsideTx` root so concurrent items never share a root or
/// per-task transaction count (ADR 0234). Results are returned in completion
/// order. Dropping this future cancels remaining children while keeping the
/// enclosing [`DrainSupervisor`] cleanup fence held.
pub(crate) async fn map_isolated_roots<I, T, W>(
	items: impl IntoIterator<Item = I>,
	limit: usize,
	mut work: impl FnMut(I) -> W,
) -> Vec<std::result::Result<T, DrainError>>
where
	W: for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
		+ Send
		+ 'static,
	T: Send + 'static,
{
	let jobs: Vec<W> = items.into_iter().map(&mut work).collect();
	if jobs.is_empty() {
		return Vec::new();
	}
	let count = jobs.len();
	let limit = limit.max(1);
	let outcome = with_drain_supervisor(async move |supervisor| {
		let child_supervisor = supervisor.clone();
		let output = isolated_root_under(&supervisor, move |child| {
			Box::pin(async move {
				let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(limit));
				let mut group = aidash_application::TaskGroup::new();
				for job in jobs {
					let semaphore = std::sync::Arc::clone(&semaphore);
					let context = child_context(&child_supervisor);
					let scope = CapturedTaskScope::capture();
					if let Err(error) =
						group.try_spawn_root_with_context(child, context, move |item_outside| {
							Box::pin(async move {
								let _permit = semaphore
									.acquire_owned()
									.await
									.expect("concurrency semaphore remains open");
								scope.scope(job(item_outside)).await
							})
						}) {
						group.abort_and_join().await;
						return Err(error);
					}
				}
				let mut results = Vec::with_capacity(group.len());
				let mut notes = vec![None; group.len()];
				while let Some((index, item)) = group.join_next_indexed().await {
					notes[index] = item.refusal_note;
					if item.visibility_stale {
						super::visibility::adopt_stale_child();
					}
					results.push(Ok(item.value));
				}
				aidash_application::task_group::merge_refusal_notes(notes);
				Ok(results)
			})
		})
		.await?;
		output.apply_refusal_note();
		output.value
	})
	.await;
	match outcome {
		Ok(results) => results,
		Err(error) => (0..count).map(|_| Err(error)).collect(),
	}
}

/// Refuse a provider call while this task holds a transaction (ADR 0224).
/// `call` names the call in the panic message.
#[track_caller]
pub(crate) fn require_no_transaction(call: &'static str) {
	require_closed(call);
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
	/// A deadline over the caller's work waits for this transaction (ADR 0234).
	_open: aidash_application::outside_tx::OpenTransaction,
	#[cfg(any(debug_assertions, test))]
	key: Option<counted::Key>,
}

impl Held {
	pub(crate) fn enter() -> Self {
		Self {
			_open: aidash_application::outside_tx::OpenTransaction::enter(),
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

/// The task that a transaction used by several tasks in turn belongs to. A
/// child that opens it again opens it for that task (ADR 0234).
#[derive(Clone)]
pub(crate) struct LeaseOwner {
	task: aidash_application::task_group::TransactionOwner,
	#[cfg(any(debug_assertions, test))]
	key: counted::Key,
}

impl LeaseOwner {
	/// The current task as the owner.
	pub(crate) fn current() -> Self {
		Self {
			task: aidash_application::task_group::TransactionOwner::current(),
			#[cfg(any(debug_assertions, test))]
			key: counted::current(),
		}
	}

	/// Run `work`, whose transactions belong to and count for this owner, or for
	/// the current task once the owner has ended.
	pub(crate) async fn open<T>(&self, work: impl Future<Output = T>) -> T {
		#[cfg(any(debug_assertions, test))]
		if self.task.has_ended() {
			return work.await;
		}
		#[cfg(any(debug_assertions, test))]
		let work = counted::for_owner(self.key, work);
		self.task.open(work).await
	}
}

/// Proof that children work under the authority lease this task opened (ADR
/// 0010). Until it is dropped, [`require_closed`] leaves one open transaction of
/// this task out: the lease. Any other one still refuses the spawn.
pub(crate) struct LeaseLent {
	#[cfg(any(debug_assertions, test))]
	key: counted::Key,
}

/// Call it only while this task holds the lease.
pub(crate) fn lend_lease() -> LeaseLent {
	LeaseLent {
		#[cfg(any(debug_assertions, test))]
		key: counted::lend(),
	}
}

#[cfg(any(debug_assertions, test))]
impl Drop for LeaseLent {
	fn drop(&mut self) {
		counted::take_back(self.key);
	}
}

/// The number of transactions this task holds open, for tests.
#[cfg(test)]
pub(crate) fn open() -> usize {
	counted::open()
}

/// How many times this task opened a transaction beside one it held, outside
/// the audit protocol of ADR 0220, for tests.
#[cfg(test)]
pub(crate) fn nested() -> usize {
	counted::nested()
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

	tokio::task_local! {
		/// The task that the transactions of this work count for, when it is not
		/// the current one.
		static OWNER: Key;
	}

	pub(super) async fn for_owner<T>(key: Key, work: impl Future<Output = T>) -> T {
		OWNER.scope(key, work).await
	}

	static OPEN: LazyLock<Mutex<HashMap<Key, usize>>> = LazyLock::new(Default::default);
	/// Tasks whose one open lease children work under now.
	static LENT: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(Default::default);
	#[cfg(test)]
	static NESTED: LazyLock<Mutex<HashMap<Key, usize>>> = LazyLock::new(Default::default);
	/// Backtraces already warned about. A disabled backtrace prints the same
	/// text every time, so without `RUST_LIB_BACKTRACE=1` one warning stands
	/// for all of them.
	static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
	const MAX_WARNED: usize = 256;

	pub(super) fn current() -> Key {
		if let Ok(owner) = OWNER.try_with(|key| *key) {
			return owner;
		}
		tokio::task::try_id()
			.map(Key::Task)
			.unwrap_or_else(|| Key::Thread(std::thread::current().id()))
	}

	pub(super) fn open() -> usize {
		let key = current();
		let lent = LENT
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.contains(&key);
		OPEN.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.get(&key)
			.copied()
			.unwrap_or(0)
			.saturating_sub(usize::from(lent))
	}

	pub(super) fn lend() -> Key {
		let key = current();
		let first = LENT
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.insert(key);
		assert!(first, "this task lent its authority lease already");
		key
	}

	pub(super) fn take_back(key: Key) {
		LENT.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.remove(&key);
	}

	pub(super) fn enter() -> Option<Key> {
		let key = current();
		let held = {
			let mut open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
			let count = open.entry(key).or_default();
			*count += 1;
			*count
		};
		// An audit row must outlive a rollback of its caller, so ADR 0220 gives
		// it a transaction of its own.
		if held > 1 && !crate::database::native::ownership::auditing() {
			#[cfg(test)]
			{
				let mut nested = NESTED
					.lock()
					.unwrap_or_else(|poisoned| poisoned.into_inner());
				*nested.entry(key).or_default() += 1;
			}
			// Work beside a held transaction is declared and bounded (ADR 0220).
			// Naming it here would also spend its two seconds on a backtrace.
			if !crate::database::native::ownership::is_beside() {
				second(held);
			}
		}
		Some(key)
	}

	#[cfg(test)]
	pub(super) fn nested() -> usize {
		NESTED
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.get(&current())
			.copied()
			.unwrap_or(0)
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
	#[should_panic(expected = "open database transaction")]
	async fn a_provider_call_inside_a_transaction_panics() {
		let _held = Held::enter();
		require_no_transaction("test provider call");
	}

	#[tokio::test]
	async fn a_lent_lease_excuses_no_other_transaction() {
		let _lease = Held::enter();
		let lent = lend_lease();
		require_no_transaction("a child under the lease");
		let other = Held::enter();
		assert_eq!(open(), 1, "a second transaction still refuses the spawn");
		drop(other);
		drop(lent);
		assert_eq!(
			open(),
			1,
			"the lease counts again once it is no longer lent"
		);
	}

	#[tokio::test]
	async fn a_lease_taken_again_by_a_child_counts_for_its_owner() {
		let owner = LeaseOwner::current();
		let lent = lend_lease();
		let taken = tokio::spawn(async move {
			let taken = owner.open(async { Held::enter() }).await;
			assert_eq!(open(), 0, "the child holds no transaction of its own");
			taken
		})
		.await
		.unwrap();
		assert_eq!(open(), 0, "the lease is still lent");
		drop(lent);
		assert_eq!(open(), 1);
		drop(taken);
		assert_eq!(open(), 0);
	}

	#[tokio::test]
	async fn a_dropped_transaction_no_longer_counts() {
		require_no_transaction("test provider call");
		let held = Held::enter();
		assert_eq!(open(), 1);
		drop(held);
		assert_eq!(open(), 0);
		require_no_transaction("test provider call");
	}

	#[tokio::test]
	#[should_panic(expected = "open database transaction")]
	async fn single_send_token_does_not_bypass_require_no_transaction() {
		let _held = Held::enter();
		aidash_application::outside_tx::drive_index::with_single_send(async |token| {
			require_no_transaction("test provider call");
			token.consume();
		})
		.await;
	}

	#[tokio::test]
	#[should_panic(expected = "DrivePersonalIndexSend token was already used")]
	async fn single_send_token_is_single_use_at_runtime() {
		let token =
			aidash_application::outside_tx::drive_index::with_single_send(async |token| token)
				.await;
		token.consume();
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
	async fn isolated_task_scoped_merges_refusal_note() {
		use aidash_application::authorization::refusal_note::{self, Note};
		use aidash_domain::tool::RefusalCheck;

		let note = refusal_note::within(async {
			let output = isolated_task_scoped(async {
				refusal_note::set(Note::new(RefusalCheck::Catalog, Some("child.check")));
				42
			})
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
		// Child runs under its own OutsideTx root with require_closed; opening
		// a transaction and invoking require_closed inside still panics.
		isolated_task(async {
			let _child_held = Held::enter();
			require_closed("child dispatch");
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
	async fn try_isolated_root_inherits_enclosing_supervisor_and_refuses_draining() {
		let supervisor = DrainSupervisor::new(1);
		let (started_tx, started_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
		let (cleaned_tx, cleaned_rx) = tokio::sync::oneshot::channel();

		struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
		impl Drop for NotifyOnDrop {
			fn drop(&mut self) {
				if let Some(tx) = self.0.take() {
					let _ = tx.send(());
				}
			}
		}

		let parent_supervisor = supervisor.clone();
		let parent = run_owner(run_root(async move |outside| {
			let mut group = aidash_application::TaskGroup::new();
			group
				.try_spawn_with_context(
					outside,
					aidash_application::task_group::ChildContext::new()
						.abort_under(parent_supervisor),
					async move {
						try_isolated_root(move |_child| {
							Box::pin(async move {
								let _guard = NotifyOnDrop(Some(cleaned_tx));
								let _ = started_tx.send(());
								let _ = release_rx.await;
							})
						})
						.await
					},
				)
				.unwrap();
			group.join_first().await
		}));
		let mut parent = Box::pin(parent);
		tokio::select! {
			_ = &mut parent => panic!("parent should wait on nested isolated root"),
			result = started_rx => result.unwrap(),
		}
		assert_eq!(supervisor.active_count(), 2);

		drop(parent);
		let mut drain = Box::pin(supervisor.abort_and_drain());
		drop(release_tx);
		let _drained = tokio::time::timeout(std::time::Duration::from_secs(2), &mut drain)
			.await
			.expect("enclosing supervisor must drain nested isolated root");
		drop(drain);
		tokio::time::timeout(std::time::Duration::from_secs(2), cleaned_rx)
			.await
			.expect("nested isolated root cleanup must complete before drain")
			.unwrap();
		assert_eq!(supervisor.active_count(), 0);

		let refused = run_owner(run_root(async move |outside| {
			try_isolated_root_under_for_test(outside, supervisor).await
		}))
		.await;
		assert!(matches!(refused, Err(DrainError::Draining { .. })));
	}

	/// A loop whose token was refused goes on with a new one, and any other end
	/// of the loop reaches the caller.
	#[tokio::test(start_paused = true)]
	async fn a_service_starts_over_only_after_an_unconfirmed_cleanup() {
		use std::sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		};
		let starts = Arc::new(AtomicUsize::new(0));
		let seen = starts.clone();
		let ended = run_service("test service", move |outside| {
			let seen = seen.clone();
			Box::pin(async move {
				if seen.fetch_add(1, Ordering::SeqCst) == 0 {
					outside
						.exclusive_disposing("lost session", async || ((), false))
						.await;
				}
				outside.require_disposed("the next pass")?;
				Err::<(), _>(aidash_application::Error::Invalid("ends it".into()))
			})
		})
		.await;
		assert!(
			matches!(ended, Err(aidash_application::Error::Invalid(message)) if message == "ends it")
		);
		assert_eq!(starts.load(Ordering::SeqCst), 2);
	}

	/// A bridge child does part of its caller's work, so it is held to the
	/// caller's epoch, and its staleness reaches the caller even when the
	/// child swallowed the refusal (ADR 0153, ADR 0234).
	#[tokio::test]
	async fn bridge_children_share_the_callers_visibility_epoch() {
		use aidash_application::task_group::{
			ExpectedVisibilityEpoch, check_expected_epoch, current_epoch_is_stale,
			current_expected_epoch, scope_expected_epoch,
		};
		async fn current_epoch() -> Option<ExpectedVisibilityEpoch> {
			current_expected_epoch()
		}
		let ((), stale) = scope_expected_epoch(ExpectedVisibilityEpoch(7), async {
			let inherited = try_isolated_root(|_| Box::pin(async { current_expected_epoch() }))
				.await
				.unwrap();
			assert_eq!(inherited, Some(ExpectedVisibilityEpoch(7)));
			let grouped = join_isolated_tasks_ordered(vec![current_epoch(), current_epoch()], 1)
				.await
				.unwrap();
			assert_eq!(grouped, vec![Some(ExpectedVisibilityEpoch(7)); 2]);
			assert!(!current_epoch_is_stale());

			let searched = search_isolated_tasks(
				vec![async {
					let _ = check_expected_epoch(8);
				}],
				(),
				|_, ()| std::ops::ControlFlow::<()>::Continue(()),
			)
			.await
			.unwrap();
			assert!(searched.visibility_stale);
			assert!(current_epoch_is_stale());
		})
		.await;
		assert!(stale);

		let independent = try_isolated_root(|_| Box::pin(async { current_expected_epoch() }))
			.await
			.unwrap();
		assert_eq!(independent, None);
	}

	/// Every helper that waits for children passes their staleness on, whatever
	/// the child made of the refusal.
	#[tokio::test]
	async fn joined_children_that_swallow_a_stale_refusal_leave_the_caller_stale() {
		use aidash_application::task_group::{
			ExpectedVisibilityEpoch, check_expected_epoch, scope_expected_epoch,
		};
		async fn swallow() {
			let _ = check_expected_epoch(8);
		}
		let (values, stale) = scope_expected_epoch(
			ExpectedVisibilityEpoch(7),
			join_isolated_tasks_ordered(vec![swallow(), swallow()], 2),
		)
		.await;
		assert_eq!(values.unwrap(), vec![(), ()]);
		assert!(stale);

		let (results, stale) = scope_expected_epoch(
			ExpectedVisibilityEpoch(7),
			map_isolated_roots([()], 1, |()| |_| Box::pin(swallow())),
		)
		.await;
		assert!(results.iter().all(std::result::Result::is_ok));
		assert!(stale);
	}

	/// A shutdown that starts right after a detached spawn must find the task.
	#[tokio::test]
	async fn detached_work_is_registered_before_the_spawn_returns() {
		let drains = aidash_application::task_group::RunDrains::new();
		let slot = drains.service_slot("test");
		let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel::<()>();
		let task = spawn_detached_under(slot.clone(), async move {
			let _dropped = dropped_tx;
			std::future::pending::<()>().await;
		})
		.unwrap();
		assert_eq!(slot.try_lock().unwrap().active_count(), 1);
		drains.drain_all().await;
		assert!(matches!(
			dropped_rx.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Closed)
		));
		task.await.unwrap();

		// A drain that waits for a disposal refuses new work, and says so.
		let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
		spawn_detached_under(slot.clone(), async move {
			let _ = hold_tx.send(aidash_application::task_group::current_disposal_hold());
		})
		.unwrap()
		.await
		.unwrap();
		let disposing = hold_rx
			.await
			.unwrap()
			.expect("a registered task has a hold");
		let mut drain = Box::pin(drains.drain_all());
		assert!(futures_util::poll!(&mut drain).is_pending());
		assert!(matches!(
			spawn_detached_under(slot.clone(), async {
				panic!("work started while its service was draining")
			}),
			Err(DrainError::ServiceDraining)
		));
		drop(disposing);
		drain.await;
		spawn_detached_under(slot, async {}).unwrap().await.unwrap();
	}

	/// Registrations that meet at one slot are all admitted: a busy slot is not
	/// a drain.
	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn concurrent_registrations_are_all_admitted() {
		let slot = aidash_application::task_group::RunDrains::new().service_slot("test");
		let runtime = tokio::runtime::Handle::current();
		let start = std::sync::Barrier::new(8);
		let refused: usize = std::thread::scope(|threads| {
			let workers: Vec<_> = (0..8)
				.map(|_| {
					threads.spawn(|| {
						let _runtime = runtime.enter();
						start.wait();
						(0..200)
							.filter(|_| spawn_detached_under(slot.clone(), async {}).is_err())
							.count()
					})
				})
				.collect();
			workers
				.into_iter()
				.map(|worker| worker.join().unwrap())
				.sum()
		});
		assert_eq!(refused, 0);
	}

	#[tokio::test]
	async fn a_bridge_cancelled_by_its_supervisor_reports_the_drain() {
		let supervisor = DrainSupervisor::new(1);
		let bridge = isolated_task_under(&supervisor, std::future::pending::<()>());
		let (outcome, _) = tokio::join!(bridge, supervisor.abort_and_drain());
		assert!(matches!(outcome, Err(DrainError::Draining { .. })));
	}

	async fn try_isolated_root_under_for_test(
		_outside: &mut OutsideTx,
		supervisor: DrainSupervisor,
	) -> std::result::Result<(), DrainError> {
		isolated_root_under(&supervisor, |_child| Box::pin(async {})).await?;
		Ok(())
	}

	#[tokio::test]
	async fn try_isolated_task_erases_large_future_before_await() {
		let payload = [9u8; 64 * 1024];
		let fut = try_isolated_task(async move { payload[payload.len() - 1] });
		let size = std::mem::size_of_val(&fut);
		assert!(
			size <= 4096,
			"expected try_isolated_task future <= 4096 bytes, got {size}"
		);
		assert_eq!(fut.await.unwrap(), 9);

		let owner_payload = [5u8; 64 * 1024];
		let owner_fut = run_owner(async move { owner_payload[owner_payload.len() - 1] });
		let owner_size = std::mem::size_of_val(&owner_fut);
		assert!(
			owner_size <= 4096,
			"expected run_owner future <= 4096 bytes, got {owner_size}"
		);
		assert_eq!(owner_fut.await, 5);
	}
}
