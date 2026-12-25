//! The outbound worker bounds concurrency and drains the accepted batch before stopping.
use crate::background::Passes;
use aidash_application::{
	OutsideTx, Result, TaskGroup,
	capabilities::outbound,
	ports::capabilities::outbound::{OutboundRepository, OutboundTransport},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const MAX_CONCURRENT: usize = 8;

pub async fn run(
	outside: &mut OutsideTx,
	repository: Arc<dyn OutboundRepository>,
	transport: Arc<dyn OutboundTransport>,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	let mut passes = Passes::new("capabilities.network", Duration::from_millis(300));
	while !*stopping.borrow() {
		passes
			.run(async {
				let ids = repository.active_operations(outside).await?;
				let mut group = TaskGroup::new();
				let mut pending = ids.into_iter();
				let mut in_flight = 0usize;
				loop {
					while in_flight < MAX_CONCURRENT {
						let Some(id) = pending.next() else {
							break;
						};
						let repo = Arc::clone(&repository);
						let tx = Arc::clone(&transport);
						group.spawn_root(outside, move |child| {
							Box::pin(async move {
								outbound::reconcile(child, repo.as_ref(), tx, id).await;
							})
						});
						in_flight += 1;
					}
					if in_flight == 0 {
						break;
					}
					let _ = group.join_next().await;
					in_flight -= 1;
				}
				Ok(())
			})
			.await;
		outside.require_disposed("the next pass")?;
		passes.pause(&mut stopping).await;
	}
	Ok(())
}
#[cfg(test)]
mod tests;
