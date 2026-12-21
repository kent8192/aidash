//! A durable dirty revision remains eligible until publication commits.
//! Re-orient after a CAS miss. A revoked snapshot is never retried as an edit.
use super::dreaming::run_parallel;
use std::sync::Arc;
pub enum Attempt {
	Published,
	Changed,
	Withdrawn,
}

pub async fn parallel<J, F, Fut, E>(jobs: Vec<J>, execute: F) -> Result<usize, E>
where
	J: Clone + Send + 'static,
	F: Fn(J) -> Fut + Send + Sync + 'static,
	Fut: Future<Output = Result<Attempt, E>> + Send + 'static,
	E: Send + 'static,
{
	let execute = Arc::new(execute);
	let results = run_parallel(jobs, move |job| {
		let execute = Arc::clone(&execute);
		async move {
			for _ in 0..3 {
				match execute(job.clone()).await? {
					Attempt::Published => return Ok::<usize, E>(1),
					Attempt::Withdrawn => break,
					Attempt::Changed => continue,
				}
			}
			Ok::<usize, E>(0)
		}
	})
	.await;
	results.into_iter().sum()
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering::SeqCst},
	};
	#[tokio::test]
	async fn independent_topics_overlap_and_only_stale_revisions_retry() {
		let starts = Arc::new([const { AtomicUsize::new(0) }; 3]);
		let starts_for_jobs = Arc::clone(&starts);
		let barrier = Arc::new(tokio::sync::Barrier::new(3));
		let count = parallel(
			vec![("alice", "a", 0), ("alice", "b", 1), ("node", "a", 2)],
			move |(_, _, id): (&'static str, &'static str, usize)| {
				let attempt = starts_for_jobs[id].fetch_add(1, SeqCst);
				let barrier = Arc::clone(&barrier);
				async move {
					if attempt == 0 {
						tokio::time::timeout(std::time::Duration::from_secs(2), barrier.wait())
							.await
							.unwrap();
					}
					Ok::<_, ()>(match (id, attempt) {
						(0, 0) => Attempt::Changed,
						(1, _) => Attempt::Withdrawn,
						_ => Attempt::Published,
					})
				}
			},
		)
		.await
		.unwrap();
		assert_eq!(count, 2);
		assert_eq!(
			[
				starts[0].load(SeqCst),
				starts[1].load(SeqCst),
				starts[2].load(SeqCst)
			],
			[2, 1, 1]
		);
	}

	#[tokio::test]
	async fn parallel_isolates_concurrent_jobs_from_open_transactions() {
		use std::cell::Cell;
		use std::collections::HashMap;
		use tokio::sync::{Mutex as AsyncMutex, oneshot};

		tokio::task_local! {
			static OPEN_LOCAL: Cell<usize>;
		}
		let open_by_task: Arc<Mutex<HashMap<Option<tokio::task::Id>, usize>>> = Default::default();
		let (entered_tx, entered_rx) = oneshot::channel();
		let (release_tx, release_rx) = oneshot::channel();
		let entered_tx = Arc::new(AsyncMutex::new(Some(entered_tx)));
		let entered_rx = Arc::new(AsyncMutex::new(Some(entered_rx)));
		let release_tx = Arc::new(AsyncMutex::new(Some(release_tx)));
		let release_rx = Arc::new(AsyncMutex::new(Some(release_rx)));
		let parent_task = tokio::task::try_id();

		let count = OPEN_LOCAL
			.scope(Cell::new(0), async move {
				parallel(vec![0_usize, 1_usize], move |job| {
					let open_by_task = Arc::clone(&open_by_task);
					let entered_tx = Arc::clone(&entered_tx);
					let entered_rx = Arc::clone(&entered_rx);
					let release_tx = Arc::clone(&release_tx);
					let release_rx = Arc::clone(&release_rx);
					async move {
						let id = tokio::task::try_id();
						if job == 0 {
							*open_by_task.lock().unwrap().entry(id).or_default() += 1;
							let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() + 1));
							let _ = entered_tx.lock().await.take().unwrap().send(());
							let release = release_rx.lock().await.take().unwrap();
							tokio::time::timeout(std::time::Duration::from_secs(2), release)
								.await
								.unwrap()
								.unwrap();
							let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() - 1));
							*open_by_task.lock().unwrap().entry(id).or_default() -= 1;
						} else {
							let entered = entered_rx.lock().await.take().unwrap();
							tokio::time::timeout(std::time::Duration::from_secs(2), entered)
								.await
								.unwrap()
								.unwrap();
							let open_local = OPEN_LOCAL.try_with(Cell::get).unwrap_or(0);
							let open_task =
								open_by_task.lock().unwrap().get(&id).copied().unwrap_or(0);
							assert!(
								open_local == 0 && open_task == 0,
								"concurrent job saw open transaction (local={open_local}, by_task={open_task})"
							);
							let _ = release_tx.lock().await.take().unwrap().send(());
						}
						assert!(
							id.is_some() && id != parent_task,
							"expected isolated Tokio task (got {id:?}, parent={parent_task:?})"
						);
						Ok::<_, ()>(Attempt::Published)
					}
				})
				.await
				.unwrap()
			})
			.await;
		assert_eq!(count, 2);
	}
}
