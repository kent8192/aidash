//! Partition the retained Journal without changing sequence identities.
use aidash_domain::{context::HistoryEntry, memory::dreaming::Episode};
use std::{
	ops::RangeInclusive,
	sync::{Arc, LazyLock},
};
use tokio::{runtime::Handle, sync::watch, task::JoinSet};
use tracing::Instrument;

#[derive(Default, Debug, Clone)]
pub struct Slice {
	pub events: Vec<(u64, String)>,
	pub ranges: Vec<RangeInclusive<u64>>,
	bytes: usize,
}

/// Split even a single oversized result on UTF-8 boundaries. Budget for the
/// escaped fragment as it will appear in the provider's JSON context.
pub fn slices(entries: impl IntoIterator<Item = HistoryEntry>, limit: usize) -> Vec<Slice> {
	let mut result = vec![];
	let mut current = Slice::default();
	for entry in entries {
		let data = serde_json::to_string(&entry.event.without_reasoning())
			.expect("serializable Journal event");
		let mut tail = data.as_str();
		while !tail.is_empty() {
			let mut end = tail.floor_char_boundary(limit.saturating_sub(64).max(4).min(tail.len()));
			while end > 4 && serde_json::to_string(&tail[..end]).unwrap().len() + 48 > limit {
				end = tail.floor_char_boundary((end / 2).max(4));
			}
			let (fragment, rest) = tail.split_at(end);
			let bytes = serde_json::to_string(fragment).unwrap().len() + 48;
			if !current.events.is_empty() && current.bytes + bytes > limit {
				result.push(std::mem::take(&mut current));
			}
			current.bytes += bytes;
			match current.ranges.last_mut() {
				Some(last) if last.end().checked_add(1) == Some(entry.seq) => {
					*last = *last.start()..=entry.seq
				}
				_ => current.ranges.push(entry.seq..=entry.seq),
			}
			current.events.push((entry.seq, fragment.to_owned()));
			tail = rest;
		}
	}
	if !current.events.is_empty() {
		result.push(current);
	}
	result
}

pub const PARALLELISM: usize = 3;

// Only cancelled batches hold this process-local fence. A nested batch registers
// its own drain during child disposal, before the outer join can complete.
// PostgreSQL claims still fence ownership across processes.
static DRAINING: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::channel(0).0);

struct Drain;

impl Drop for Drain {
	fn drop(&mut self) {
		DRAINING.send_modify(|count| *count -= 1);
	}
}

async fn wait_for_cleanup() {
	DRAINING
		.subscribe()
		.wait_for(|count| *count == 0)
		.await
		.expect("the Dreaming cleanup sender is static");
}

struct Batch<T: Send + 'static> {
	tasks: JoinSet<T>,
	runtime: Handle,
}

impl<T: Send + 'static> Drop for Batch<T> {
	fn drop(&mut self) {
		if self.tasks.is_empty() {
			return;
		}
		// Fence recovery synchronously, even if the parent is itself aborted.
		// The runtime owns the drain until the last child has been disposed.
		DRAINING.send_modify(|count| *count += 1);
		let drain = Drain;
		let mut tasks = std::mem::take(&mut self.tasks);
		tasks.abort_all();
		self.runtime.spawn(async move {
			let _drain = drain;
			while tasks.join_next().await.is_some() {}
		});
	}
}

/// Run up to `PARALLELISM` jobs concurrently, each on its own Tokio task so
/// per-task transaction counters never collide (ADR 0224). Drain ordinary
/// results in input order. On panic or cancellation abort and join siblings
/// before propagating a panic or admitting the next batch.
pub async fn run_parallel<T, F, Fut>(items: Vec<T>, execute: F) -> Vec<Fut::Output>
where
	T: Send + 'static,
	F: Fn(T) -> Fut + Send + Sync + 'static,
	Fut: Future + Send + 'static,
	Fut::Output: Send + 'static,
{
	let total = items.len();
	let mut pending = items.into_iter().enumerate();
	let execute = Arc::new(execute);
	let span = tracing::Span::current();
	let mut batch = Batch {
		tasks: JoinSet::new(),
		runtime: Handle::current(),
	};
	let mut results = (0..total).map(|_| None).collect::<Vec<_>>();
	loop {
		while batch.tasks.len() < PARALLELISM {
			let Some((index, item)) = pending.next() else {
				break;
			};
			wait_for_cleanup().await;
			let execute = Arc::clone(&execute);
			batch
				.tasks
				.spawn(async move { (index, execute(item).await) }.instrument(span.clone()));
		}
		match batch.tasks.join_next().await {
			None => break,
			Some(Ok((index, output))) => results[index] = Some(output),
			Some(Err(error)) => {
				drop(batch);
				wait_for_cleanup().await;
				if error.is_panic() {
					std::panic::resume_unwind(error.into_panic());
				}
				panic!("isolated dreaming task cancelled unexpectedly: {error}");
			}
		}
	}
	results
		.into_iter()
		.map(|slot| slot.expect("every spawned dreaming task completed"))
		.collect()
}

/// Keep provider execution parallel but merge in Journal order. Drain admitted
/// calls on error so that retries can reuse their durable receipts.
pub async fn merge_parallel<E, F>(work: Vec<F>) -> Result<Episode, E>
where
	E: Send + 'static,
	F: Future<Output = Result<Episode, E>> + Send + 'static,
{
	let mut merged = Episode::default();
	let mut error = None;
	for part in run_parallel(work, |fut| fut).await {
		match part {
			Ok(part) => merged.merge(part.facts, part.incomplete),
			Err(e) => error = Some(e),
		}
	}
	error.map_or(Ok(merged), Err)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		context::ContextEvent,
		memory::{Content, Evidence, Kind, Learning, Verification},
		provider::ToolCall,
	};
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};
	use uuid::Uuid;
	#[tokio::test]
	async fn early_offloaded_evidence_survives_parallel_slicing_and_merge() {
		use std::sync::Arc;
		let event = ContextEvent::tool(
			ToolCall {
				id: "early".into(),
				name: "file_read".into(),
				arguments: json!({}),
			},
			json!({"fact":"early fact","data":"日本語".repeat(4000)}),
		);
		let expected = serde_json::to_string(&event.clone().without_reasoning()).unwrap();
		let parts = slices([HistoryEntry::new(5, event)], 512);
		assert!(parts.len() > PARALLELISM);
		assert!(
			parts
				.iter()
				.all(|part| part.bytes <= 512 && part.ranges == [5..=5])
		);
		assert_eq!(
			parts
				.iter()
				.flat_map(|p| p.events.iter().map(|(_, s)| s.as_str()))
				.collect::<String>(),
			expected
		);
		let active = Arc::new(AtomicUsize::new(0));
		let peak = Arc::new(AtomicUsize::new(0));
		let barrier = Arc::new(tokio::sync::Barrier::new(PARALLELISM));
		let run_id = Uuid::new_v4();
		let work = parts
			.into_iter()
			.enumerate()
			.map(|(index, part)| {
				let active = Arc::clone(&active);
				let peak = Arc::clone(&peak);
				let barrier = Arc::clone(&barrier);
				async move {
					peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
					if index < PARALLELISM {
						tokio::time::timeout(std::time::Duration::from_secs(2), barrier.wait())
							.await
							.unwrap();
					} else {
						tokio::task::yield_now().await;
					}
					active.fetch_sub(1, Ordering::SeqCst);
					let mut episode = Episode::default();
					if part.events[0].1.contains("early fact") {
						let fact = Content {
							mental_model: None,
							text: "early fact".into(),
							kind: Kind::World,
							learning: Learning::Fact,
							verification: Verification::Recorded,
							occurred: None,
							entities: vec![],
							evidence: vec![Evidence::JournalRange {
								run_id,
								from_seq: 5,
								through_seq: 5,
							}],
							links: vec![],
						};
						episode.merge(vec![fact.clone(), fact], false);
					}
					Ok::<_, ()>(episode)
				}
			})
			.collect();
		let result = merge_parallel(work).await.unwrap();
		assert_eq!(peak.load(Ordering::SeqCst), PARALLELISM);
		assert_eq!(result.status(), "complete");
		assert_eq!(result.facts.len(), 1);
		assert_eq!(result.facts[0].text, "early fact");
	}

	#[tokio::test]
	async fn merge_parallel_isolates_concurrent_tasks_from_open_transactions() {
		use std::cell::Cell;
		use std::collections::HashMap;
		use std::sync::{Arc, Mutex};
		use tokio::sync::oneshot;

		tokio::task_local! {
			static OPEN_LOCAL: Cell<usize>;
		}
		let open_by_task: Arc<Mutex<HashMap<Option<tokio::task::Id>, usize>>> = Default::default();
		let (entered_tx, entered_rx) = oneshot::channel();
		let (release_tx, release_rx) = oneshot::channel();
		let parent_task = tokio::task::try_id();

		let first = {
			let open_by_task = Arc::clone(&open_by_task);
			async move {
				let id = tokio::task::try_id();
				*open_by_task.lock().unwrap().entry(id).or_default() += 1;
				let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() + 1));
				let _ = entered_tx.send(());
				let _ = tokio::time::timeout(std::time::Duration::from_secs(2), release_rx)
					.await
					.unwrap();
				assert!(
					id.is_some() && id != parent_task,
					"expected isolated Tokio task (got {id:?}, parent={parent_task:?})"
				);
				let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() - 1));
				*open_by_task.lock().unwrap().entry(id).or_default() -= 1;
				Ok::<_, ()>(Episode::default())
			}
		};
		let second = {
			let open_by_task = Arc::clone(&open_by_task);
			async move {
				tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
					.await
					.unwrap()
					.unwrap();
				let id = tokio::task::try_id();
				let open_local = OPEN_LOCAL.try_with(Cell::get).unwrap_or(0);
				let open_task = open_by_task.lock().unwrap().get(&id).copied().unwrap_or(0);
				assert!(
					open_local == 0 && open_task == 0,
					"concurrent task saw open transaction (local={open_local}, by_task={open_task})"
				);
				assert!(
					id.is_some() && id != parent_task,
					"expected isolated Tokio task (got {id:?}, parent={parent_task:?})"
				);
				let _ = release_tx.send(());
				Ok::<_, ()>(Episode::default())
			}
		};

		OPEN_LOCAL
			.scope(Cell::new(0), async move {
				merge_parallel(vec![
					Box::pin(first)
						as std::pin::Pin<
							Box<dyn Future<Output = Result<Episode, ()>> + Send + 'static>,
						>,
					Box::pin(second),
				])
				.await
				.unwrap();
			})
			.await;
	}

	#[tokio::test]
	async fn merge_parallel_drains_all_started_tasks_on_error() {
		use tokio::sync::oneshot;

		let (first_failed_tx, first_failed_rx) = oneshot::channel();
		let finished = Arc::new(AtomicUsize::new(0));
		let finished_for_second = Arc::clone(&finished);

		let first = Box::pin(async move {
			let _ = first_failed_tx.send(());
			Err::<Episode, &'static str>("boom")
		})
			as std::pin::Pin<
				Box<dyn Future<Output = Result<Episode, &'static str>> + Send + 'static>,
			>;
		let second = Box::pin(async move {
			tokio::time::timeout(std::time::Duration::from_secs(2), first_failed_rx)
				.await
				.unwrap()
				.unwrap();
			finished_for_second.fetch_add(1, Ordering::SeqCst);
			Ok::<_, &'static str>(Episode::default())
		});

		let err = match merge_parallel(vec![first, second]).await {
			Err(err) => err,
			Ok(_) => panic!("expected error"),
		};
		assert_eq!(err, "boom");
		assert_eq!(finished.load(Ordering::SeqCst), 1);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn run_parallel_waits_for_disposal_before_panic_or_recovery() {
		use std::{sync::mpsc, time::Duration};
		use tokio::{sync::oneshot, time::timeout};

		const LIMIT: Duration = Duration::from_secs(5);
		struct DelayedRollback {
			start: Option<oneshot::Sender<()>>,
			release: mpsc::Receiver<()>,
		}
		impl Drop for DelayedRollback {
			fn drop(&mut self) {
				let _ = self.start.take().unwrap().send(());
				let _ = self.release.recv_timeout(LIMIT);
			}
		}

		for panic in [false, true] {
			let (started, ready) = oneshot::channel();
			let (fail, failure) = oneshot::channel();
			let (start, rolling_back) = oneshot::channel();
			let (release, wait) = mpsc::channel();
			let rollback = DelayedRollback {
				start: Some(start),
				release: wait,
			};
			let mut parent = tokio::spawn(run_parallel(
				vec![Ok((started, rollback)), Err(failure)],
				move |work| async move {
					match work {
						Ok((started, rollback)) => {
							run_parallel(
								vec![(started, rollback)],
								|(started, rollback)| async move {
									let _held = rollback;
									started.send(()).unwrap();
									std::future::pending::<()>().await;
								},
							)
							.await;
						}
						Err(failure) => {
							failure.await.unwrap();
							panic!("worker panic");
						}
					}
				},
			));
			timeout(LIMIT, ready).await.unwrap().unwrap();
			if panic {
				fail.send(()).unwrap();
			} else {
				parent.abort();
				assert!(
					timeout(LIMIT, &mut parent)
						.await
						.unwrap()
						.unwrap_err()
						.is_cancelled()
				);
			}
			timeout(LIMIT, rolling_back).await.unwrap().unwrap();

			if panic {
				assert!(
					timeout(Duration::from_millis(100), &mut parent)
						.await
						.is_err()
				);
				release.send(()).unwrap();
				let error = timeout(LIMIT, parent).await.unwrap().unwrap_err();
				assert_eq!(
					*error.into_panic().downcast::<&str>().unwrap(),
					"worker panic"
				);
				continue;
			}
			let mut retry = Box::pin(run_parallel(vec![1], |item| async move { item }));
			assert!(
				timeout(Duration::from_millis(100), &mut retry)
					.await
					.is_err()
			);
			release.send(()).unwrap();
			assert_eq!(timeout(LIMIT, retry).await.unwrap(), vec![1]);
		}
	}
}
