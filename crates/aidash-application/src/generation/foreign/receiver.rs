//! Foreign preparation revalidates Home identity and current receiver policy on every retry.
use crate::{
	Error, OutsideTx, Result, ports::generation::foreign::receiver::ForeignGenerationReceiver,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	generation::{intent::Prepared, requests::Assignment},
	registry::EntityRef,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub async fn prepare(
	outside: &mut OutsideTx,
	repository: &dyn ForeignGenerationReceiver,
	source: &str,
	id: Uuid,
) -> Result<Prepared> {
	let intent = repository.describe(outside, source, id).await?;
	if intent.id != id
		|| intent.home_node != source
		|| intent.target_node != repository.node_id()
		|| intent.expires_at <= repository.now()
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let source_owned = source.to_owned();
	let subject = intent.source_subject.clone();
	let node_id = repository.node_id().to_owned();
	let slot = Arc::new(Mutex::new(None::<Prepared>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			source_owned.clone(),
			subject,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					let node = scope.node_resource().await?;
					scope.require(&node, "federation.execute").await?;
					scope
						.require(
							&scope.resource(
								"task",
								&format!("{source_owned}/tasks/{}", intent.task.id),
								json!({}),
							),
							"task.read",
						)
						.await?;
					scope
						.require(
							&scope.resource("generation_policy", &intent.policy_id, json!({})),
							"generation.request",
						)
						.await?;
					scope
						.require(
							&scope.resource("generation_policy", &intent.policy_id, json!({})),
							"generation.read",
						)
						.await?;
					let policy = scope.policy(&intent.policy_id).await?;
					if policy.revision != intent.policy_revision || !policy.spec.enabled {
						return Err(Error::Conflict("generation policy revision changed".into()));
					}
					let spec = policy.spec.clone();
					let mut job =
						if let Some(job) = scope.existing(&source_owned, intent.task.id).await? {
							let authority = scope.authority();
							if job.foreign_intent != Some(json!(intent))
								|| job.credential_id != authority.credential_id
								|| job.subject_chain != authority.subjects
								|| job.tenant != authority.tenant
							{
								return Err(Error::Conflict(
									"foreign generation already has a different binding".into(),
								));
							}
							job
						} else {
							if scope.replayed(&source_owned, id).await? {
								return Err(Error::Conflict(
									"foreign generation intent already finished".into(),
								));
							}
							let Assignment::Generated { generation } =
								scope.create(&intent, policy).await?
							else {
								return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
							};
							*generation
						};
					if job.phase() == aidash_domain::generation::lifecycle::Phase::Queued {
						scope.publish(&job, &spec).await?;
						scope.mark_prepared(job.id).await?;
						job.mark_prepared()?;
					}
					*slot_for_work
						.lock()
						.expect("foreign generation prepare slot") = Some(Prepared {
						intent_id: id,
						node_id,
						request_id: job.id,
						agent: EntityRef {
							id: job.agent_id,
							version: job.agent_version,
						},
						status: job.status,
						prepared: job.prepared,
						expires_at: job.expires_at,
					});
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("foreign generation prepare slot")
		.take()
		.ok_or_else(|| Error::Internal("foreign generation prepare lost its value".into()))
}

#[cfg(test)]
mod tests;
