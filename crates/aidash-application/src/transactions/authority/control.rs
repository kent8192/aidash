//! Durable transaction authority is checked by every HTTP, peer and recovery caller.
use super::{checks, request, sealed_request, source_checks};
use crate::{
	Error, Result,
	ports::transactions::{
		TransactionAuthorityScope,
		authority::{AuthorityRepository, SourcePurpose},
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::execution::ExecutionPrincipal,
	transactions::{
		CoordinatorDecision, CoordinatorTransition, Manifest,
		authority::{Binding, Origin, Preflight, Status},
		share::Share,
	},
};
use futures_util::{TryStreamExt, stream};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Whether `node` needs the remote preflight: every Node but the
/// coordinator's own and those of the submitting Tenant. `Manifest::validate`
/// admits no other Node of the coordinator's Deployment, so every such Node
/// is on another Deployment.
async fn remote_node(
	repository: &dyn AuthorityRepository,
	tenant: &str,
	coordinator: &str,
	node: &str,
) -> Result<bool> {
	if node == coordinator {
		return Ok(false);
	}
	Ok(repository.node_tenant(node).await?.as_deref() != Some(tenant))
}

pub async fn preflight(
	repository: Arc<dyn AuthorityRepository>,
	caller: &str,
	input: &Preflight,
) -> Result<()> {
	let receiver = repository
		.receiver()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?
		.to_owned();
	if !input.permits(caller, &receiver) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let input_owned = input.clone();
	repository
		.with_mapped(
			input,
			Box::new(move |scope| {
				Box::pin(async move {
					scope.gate().await?;
					checks(
						scope.authority(),
						&input_owned,
						&receiver,
						"transaction.submit",
					)
					.await?;
					let authority = scope.authority();
					let binding = Binding {
						request: input_owned.clone(),
						local: Origin::from(&authority.identity()),
						subjects: authority.subjects().to_vec(),
					};
					scope.bind(input_owned.id, &binding).await
				})
			}),
		)
		.await
}

pub async fn submit(
	repository: Arc<dyn AuthorityRepository>,
	identity: &ExecutionPrincipal,
	manifest: &Manifest,
) -> Result<Status> {
	repository.validate(manifest)?;
	if aidash_domain::nodes::deployment_of(&manifest.coordinator)
		!= aidash_domain::nodes::deployment_of(repository.node_id())
	{
		return Err(Error::Invalid("submit to the named coordinator".into()));
	}
	if repository
		.node_tenant(&manifest.coordinator)
		.await?
		.as_deref()
		!= Some(&identity.tenant)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let origin = Origin::from(identity);
	// The same manifest always gets the same seed, so a resubmission after a
	// crash seals it as the preflights already sent did.
	let seed = repository.seed(manifest)?;
	enum Submitted {
		/// An earlier submission stored it: nothing new to run.
		Replayed(Status),
		Stored(Status),
	}
	let slot = Arc::new(Mutex::new(None::<Submitted>));
	let slot_for_work = Arc::clone(&slot);
	let repo_for_work = Arc::clone(&repository);
	let manifest_for_work = manifest.clone();
	let origin_for_work = origin.clone();
	repository
		.with_source(
			&origin,
			SourcePurpose::Submission,
			Box::new(move |scope| {
				Box::pin(async move {
					source_checks(
						scope.authority(),
						&manifest_for_work,
						&seed,
						&origin_for_work,
						"transaction.submit",
					)
					.await?;
					match scope.status(manifest_for_work.id).await {
						Ok(existing) => {
							scope
								.match_origin(manifest_for_work.id, &origin_for_work)
								.await?;
							if existing.manifest != json!(&manifest_for_work) {
								return Err(Error::Conflict(
									"transaction manifest is immutable".into(),
								));
							}
							*slot_for_work.lock().expect("submission status slot") =
								Some(Submitted::Replayed(existing));
							return Ok(());
						}
						Err(Error::NotFound(_)) => {}
						Err(error) => return Err(error),
					}
					scope.gate().await?;
					let subjects = scope.authority().subjects().to_vec();
					let sub = scope.submission()?;
					// Admission remains uncommitted under the original authority locks until
					// every remote preflight succeeds, including its current policy decision.
					let stored = sub
						.submit(&manifest_for_work, &seed, &origin_for_work)
						.await?;
					// A concurrent submission of the same manifest may have sealed it first.
					let seed = stored.seed.clone();
					let binding = Binding {
						request: sealed_request(
							&manifest_for_work,
							&seed,
							&origin_for_work,
							&manifest_for_work.coordinator,
						)?,
						local: origin_for_work.clone(),
						subjects,
					};
					sub.bind(manifest_for_work.id, &binding).await?;
					let mut remote = vec![];
					for node in &manifest_for_work.participants {
						if remote_node(
							repo_for_work.as_ref(),
							&origin_for_work.tenant,
							&manifest_for_work.coordinator,
							&node.node_id,
						)
						.await?
						{
							remote.push(node);
						}
					}
					stream::iter(remote.into_iter().map(Ok::<_, Error>))
						// allow-same-task-mux: remote-Deployment HTTP preflight fan-out under SubmissionScope; each route lookup runs its DB tx on its own task, and abort must synchronously drop SubmissionScope
						.try_for_each_concurrent(8, |node| {
							let origin = &origin_for_work;
							let seed = &seed;
							let manifest = &manifest_for_work;
							let repo = repo_for_work.as_ref();
							async move {
								let input = sealed_request(manifest, seed, origin, &node.node_id)?;
								repo.remote_preflight(&node.node_id, &input).await
							}
						})
						.await?;
					repo_for_work
						.fault(manifest_for_work.id, "coordinator.submit.before")
						.await?;
					*slot_for_work.lock().expect("submission status slot") =
						Some(Submitted::Stored(stored));
					Ok(())
				})
			}),
		)
		.await?;
	let submitted = slot
		.lock()
		.expect("submission status slot")
		.take()
		.ok_or_else(|| Error::Internal("authority scope lost its submission".into()))?;
	let stored = match submitted {
		Submitted::Replayed(existing) => return Ok(existing),
		Submitted::Stored(stored) => stored,
	};
	repository
		.fault(manifest.id, "coordinator.submit.after")
		.await?;
	repository.wake();
	Ok(stored)
}

/// A source attempt survives process loss; only a durable outcome clears it.
pub async fn issue(
	outside: &mut crate::OutsideTx,
	repository: Arc<dyn AuthorityRepository>,
	state: &Status,
	node: &str,
) -> Result<()> {
	let Some(origin) = repository.origin(outside, state.id).await? else {
		return Ok(());
	};
	let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
	let state_id = state.id;
	let state_seed = state.seed.clone();
	let node_owned = node.to_owned();
	let origin_for_work = origin.clone();
	let repo_for_work = Arc::clone(&repository);
	repository
		.with_source(
			&origin,
			SourcePurpose::Protocol,
			Box::new(move |scope| {
				Box::pin(async move {
					source_checks(
						scope.authority(),
						&manifest,
						&state_seed,
						&origin_for_work,
						"transaction.submit",
					)
					.await?;
					if node_owned != manifest.coordinator {
						scope.trusted(&node_owned).await?;
					}
					scope.insert_attempt(state_id, &node_owned).await?;
					repo_for_work
						.fault(state_id, "authority.issue.before")
						.await
				})
			}),
		)
		.await?;
	repository.fault(state.id, "authority.issue.after").await
}

pub async fn ticket(
	outside: &mut crate::OutsideTx,
	repository: Arc<dyn AuthorityRepository>,
	id: Uuid,
	node: &str,
) -> Result<Preflight> {
	let origin = repository
		.origin(outside, id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let slot = Arc::new(Mutex::new(None::<Preflight>));
	let slot_for_work = Arc::clone(&slot);
	let node_owned = node.to_owned();
	let origin_for_work = origin.clone();
	repository
		.with_source(
			&origin,
			SourcePurpose::Protocol,
			Box::new(move |scope| {
				Box::pin(async move {
					scope.trusted(&node_owned).await?;
					let state = scope.status(id).await?;
					if state.decision.is_some() || !scope.pending_attempt(id, &node_owned).await? {
						return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
					}
					let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
					source_checks(
						scope.authority(),
						&manifest,
						&state.seed,
						&origin_for_work,
						"transaction.submit",
					)
					.await?;
					let proof =
						sealed_request(&manifest, &state.seed, &origin_for_work, &node_owned)?;
					*slot_for_work.lock().expect("ticket proof slot") = Some(proof);
					Ok(())
				})
			}),
		)
		.await?;
	let proof = slot
		.lock()
		.expect("ticket proof slot")
		.take()
		.ok_or_else(|| Error::Internal("authority scope lost its proof".into()))?;
	repository.fault(id, "authority.checked.after").await?;
	Ok(proof)
}

/// The native participant retains the verified access until its protected write.
pub async fn prepare_admission(
	outside: &mut crate::OutsideTx,
	repository: &dyn AuthorityRepository,
	caller: &str,
	share: &Share,
) -> Result<Option<Binding>> {
	let Some(bound) = repository.binding(outside, share.id).await? else {
		if repository.origin(outside, share.id).await?.is_some() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		return Ok(None);
	};
	// The binding is for the Node this repository serves: the one a request was
	// admitted for, or the coordinator itself for its own work.
	let node = repository.receiver().unwrap_or(&share.coordinator);
	if share.part.node_id != node
		|| bound.request != request(share, &bound.request.origin)?
		|| caller != bound.request.coordinator
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(Some(bound))
}

pub async fn check_admission(
	scope: &mut dyn TransactionAuthorityScope,
	repository: &dyn AuthorityRepository,
	bound: &Binding,
	caller: &str,
) -> Result<()> {
	checks(
		scope,
		&bound.request,
		repository.receiver().unwrap_or(&bound.request.coordinator),
		"transaction.submit",
	)
	.await?;
	if Origin::from(&scope.identity()) != bound.local || scope.subjects() != bound.subjects {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	if !aidash_domain::nodes::same_deployment(caller, repository.node_id())
		&& repository.remote_ticket(caller, bound.request.id).await? != bound.request
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(())
}

/// The immutable owner survives credential rotation and hides other transactions.
pub async fn require_owner(
	outside: &mut crate::OutsideTx,
	repository: &dyn AuthorityRepository,
	identity: &ExecutionPrincipal,
	id: Uuid,
) -> Result<Origin> {
	repository
		.origin(outside, id)
		.await?
		.filter(|origin| origin.tenant == identity.tenant && origin.subject == identity.subject)
		.ok_or_else(|| Error::NotFound("transaction".into()))
}

pub async fn manage(
	outside: &mut crate::OutsideTx,
	repository: Arc<dyn AuthorityRepository>,
	identity: &ExecutionPrincipal,
	state: &Status,
	action: &str,
) -> Result<()> {
	let origin = require_owner(outside, repository.as_ref(), identity, state.id).await?;
	let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
	let source_origin = Origin::from(identity);
	let state_id = state.id;
	let state_seed = state.seed.clone();
	let action_owned = action.to_owned();
	let repo_for_work = Arc::clone(&repository);
	repository
		.with_source(
			&source_origin,
			SourcePurpose::Protocol,
			Box::new(move |scope| {
				Box::pin(async move {
					scope.audit(action_owned != "transaction.read");
					if action_owned == "transaction.abort" {
						scope.hold(state_id).await?;
					}
					source_checks(
						scope.authority(),
						&manifest,
						&state_seed,
						&origin,
						"transaction.read",
					)
					.await?;
					if action_owned != "transaction.read" {
						let authority = scope.authority();
						let resource = authority.resource(
							"transaction",
							state_id,
							json!({
								"coordinator":manifest.coordinator,
								"participants":manifest.participants.iter().map(|p| &p.node_id).collect::<Vec<_>>()
							}),
						);
						authority.require(&resource, &action_owned).await?;
					}
					for node in &manifest.participants {
						if remote_node(
							repo_for_work.as_ref(),
							&origin.tenant,
							&manifest.coordinator,
							&node.node_id,
						)
						.await?
						{
							let input =
								sealed_request(&manifest, &state_seed, &origin, &node.node_id)?;
							repo_for_work.remote_access(&node.node_id, &input).await?;
						}
					}
					let sub = scope.submission()?;
					if action_owned == "transaction.abort" {
						sub.transition(
							state_id,
							CoordinatorTransition::Decide(CoordinatorDecision::Abort),
							"subject requested abort",
						)
						.await?;
						// The status is read in the same transaction after decision arbitration.
						if sub.status(state_id).await?.decision.as_deref() == Some("COMMIT") {
							return Err(Error::Conflict("commit is irrevocable".into()));
						}
						repo_for_work
							.fault(state_id, "coordinator.abort.before")
							.await?;
					}
					Ok(())
				})
			}),
		)
		.await?;
	if action == "transaction.abort" {
		repository
			.fault(state.id, "coordinator.abort.after")
			.await?;
	}
	Ok(())
}

pub async fn read_access(
	outside: &mut crate::OutsideTx,
	repository: Arc<dyn AuthorityRepository>,
	caller: &str,
	input: &Preflight,
) -> Result<()> {
	if caller != input.coordinator {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let bound = repository
		.binding(outside, input.id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if bound.request != *input {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let receiver = repository
		.receiver()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?
		.to_owned();
	let input_owned = input.clone();
	repository
		.with_mapped(
			input,
			Box::new(move |scope| {
				Box::pin(async move {
					scope.audit(false);
					if Origin::from(&scope.authority().identity()) != bound.local {
						return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
					}
					checks(
						scope.authority(),
						&input_owned,
						&receiver,
						"transaction.read",
					)
					.await
				})
			}),
		)
		.await
}

#[cfg(test)]
mod tests;
