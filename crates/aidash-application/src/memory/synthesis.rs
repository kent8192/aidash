//! A durable dirty revision remains eligible until publication commits.
//! Re-orient after a CAS miss. A revoked snapshot is never retried as an edit.
use super::dreaming::PARALLELISM;
use futures_util::{StreamExt, stream};
pub enum Attempt {
	Published,
	Changed,
	Withdrawn,
}

pub async fn parallel<J, F, Fut, E>(jobs: Vec<J>, execute: F) -> Result<usize, E>
where
	J: Clone,
	F: Fn(J) -> Fut,
	Fut: Future<Output = Result<Attempt, E>>,
{
	let results = stream::iter(jobs)
		.map(|job| {
			let execute = &execute;
			async move {
				for _ in 0..3 {
					match execute(job.clone()).await? {
						Attempt::Published => return Ok(1),
						Attempt::Withdrawn => break,
						Attempt::Changed => continue,
					}
				}
				Ok(0)
			}
		})
		.buffer_unordered(PARALLELISM)
		.collect::<Vec<Result<usize, E>>>()
		.await;
	results.into_iter().sum()
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
	#[tokio::test]
	async fn independent_topics_overlap_and_only_stale_revisions_retry() {
		let starts = [const { AtomicUsize::new(0) }; 3];
		let barrier = tokio::sync::Barrier::new(3);
		let count = parallel(
			vec![("alice", "a", 0), ("alice", "b", 1), ("node", "a", 2)],
			|(_, _, id): (&str, &str, usize)| {
				let attempt = starts[id].fetch_add(1, SeqCst);
				let b = &barrier;
				async move {
					if attempt == 0 {
						tokio::time::timeout(std::time::Duration::from_secs(2), b.wait())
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
		assert_eq!(starts.map(|v| v.into_inner()), [2, 1, 1]);
	}
}
