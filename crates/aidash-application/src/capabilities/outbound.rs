//! Outbound execution commits intent before I/O and never retries an uncertain external effect.
use crate::{
	Error, OutsideTx, Result,
	ports::capabilities::outbound::{OutboundRepository, OutboundTransport},
	task_group::spawn_isolated_root,
};
use aidash_domain::capabilities::{
	outbound::{attempted, completed},
	records::Record,
};
use chrono::{Duration, Utc};
use std::{sync::Arc, time::Duration as StdDuration};
use uuid::Uuid;
async fn check_withdrawn(
	repository: &dyn OutboundRepository,
	record: &Record,
	waiting: &mut bool,
) -> bool {
	let checked = async {
		let mut scope = repository.begin(record).await?;
		let checked = async {
			let current = scope.load(record.id).await?;
			scope.authorize(&current).await?;
			Ok(None)
		}
		.await;
		scope.finish(checked).await
	}
	.await;
	match checked {
		Ok(_) => {
			*waiting = false;
			false
		}
		// A database that cannot answer has not withdrawn anything: the fetch goes on,
		// and the publication below checks authority again once the database is back.
		Err(error @ Error::TemporaryDatabase(_)) => {
			if !*waiting {
				tracing::warn!(id=%record.id,%error,"outbound authority check waits for the database");
			}
			*waiting = true;
			false
		}
		Err(_) => true,
	}
}
pub async fn drive(
	outside: &mut OutsideTx,
	repository: &dyn OutboundRepository,
	transport: Arc<dyn OutboundTransport>,
	id: Uuid,
) -> Result<()> {
	let snapshot = repository.snapshot(id).await?;
	if snapshot.state == "attempted" {
		return repository.fail(id, "OUTBOUND_EFFECT_UNCERTAIN").await;
	}
	let mut scope = repository.begin(&snapshot).await?;
	let accepted = async {
		let mut record = scope.load(id).await?;
		if record.state != "approved" {
			return Ok(None);
		}
		attempted(&mut record, Utc::now(), Utc::now() + Duration::seconds(90));
		scope.authorize(&record).await?;
		scope.update(&mut record).await?;
		Ok(Some(record))
	}
	.await;
	let Some(record) = scope.finish(accepted).await? else {
		return Ok(());
	};
	let policy = repository.fetch_policy();
	let outcome = match record.data["url"].as_str().map(str::to_owned) {
		Some(url) => {
			let targets = record.data["targets"].clone();
			// Run the HTTP fetch in an isolated child root so the DB withdrawal poll
			// never shares a task or transaction boundary with external I/O (ADR 0234).
			let mut fetch = spawn_isolated_root(outside, move |child| {
				Box::pin(async move { transport.fetch(child, &url, &targets, &policy).await })
			});
			let deadline = tokio::time::Instant::now() + StdDuration::from_secs(60);
			let mut waiting = false;
			if check_withdrawn(repository, &record, &mut waiting).await {
				Err(Error::Forbidden)
			} else {
				loop {
					let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
					if remaining.is_zero() {
						break Err(Error::upstream(
							crate::upstream::Service::Web,
							"fetch outbound document",
							"outbound timeout",
						));
					}
					match tokio::time::timeout(
						StdDuration::from_millis(200).min(remaining),
						fetch.wait(),
					)
					.await
					{
						Ok(output) => {
							output.apply_refusal_note();
							break output.value;
						}
						Err(_) => {
							if deadline <= tokio::time::Instant::now() {
								break Err(Error::upstream(
									crate::upstream::Service::Web,
									"fetch outbound document",
									"outbound timeout",
								));
							}
							if check_withdrawn(repository, &record, &mut waiting).await {
								break Err(Error::Forbidden);
							}
						}
					}
				}
			}
		}
		None => Err(Error::Forbidden),
	};
	let (status, bytes, final_url) = match outcome {
		Ok(result) => result,
		Err(Error::Invalid(code)) if code == "OUTBOUND_RESPONSE_LIMIT" => {
			return repository.fail(id, &code).await;
		}
		Err(_) => return repository.fail(id, "OUTBOUND_STOPPED").await,
	};
	let mut scope = repository.begin(&record).await?;
	let result = async {
		let mut record = scope.load(id).await?;
		let run = scope.authorize(&record).await?;
		let (file_id, digest) = scope.put(record.area_id, &bytes).await?;
		completed(&mut record, file_id, digest, status, &bytes, &final_url);
		scope.update(&mut record).await?;
		scope.event(&run, id, status).await?;
		Ok(None)
	}
	.await;
	scope.finish(result).await.map(|_| ())
}
pub async fn reconcile(
	outside: &mut OutsideTx,
	repository: &dyn OutboundRepository,
	transport: Arc<dyn OutboundTransport>,
	id: Uuid,
) {
	if let Err(error) = Box::pin(drive(outside, repository, transport, id)).await {
		// The database, not the operation, stopped this pass. An unattempted record stays
		// approved for the next pass, and an attempted one stays for uncertainty recovery.
		if matches!(error, Error::TemporaryDatabase(_)) {
			tracing::warn!(%id,%error,"outbound operation waits for the database");
			return;
		}
		tracing::warn!(%id,%error,"outbound operation stopped");
		let _ = repository
			.fail(
				id,
				aidash_domain::capabilities::operations::withdrawal::AUTHORITY_WITHDRAWN,
			)
			.await;
	}
}
#[cfg(test)]
mod tests;
