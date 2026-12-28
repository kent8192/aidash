//! Current authorization, activation and durable recovery apply outside HTTP too.
use crate::{
	Error, Result,
	generation::{policy, publication},
	ports::generation::provisioning::{GenerationActivationScope, GenerationProvisioning},
	registry::DefinitionValidation,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::{policy::Spec, requests::Request},
	registry::{EntityRef, Entry},
};

pub async fn activate(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	validation: &DefinitionValidation,
) -> Result<()> {
	for attempt in 1..=crate::subnode_journal::MAX_ATTEMPTS {
		let result = activate_once(outside, repository, requested, validation).await;
		if attempt == crate::subnode_journal::MAX_ATTEMPTS
			|| !result
				.as_ref()
				.is_err_and(crate::subnode_journal::is_conflict)
		{
			return result;
		}
	}
	unreachable!()
}

async fn activate_once(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	validation: &DefinitionValidation,
) -> Result<()> {
	// The Task's Read dependencies may need other Nodes, which cannot be asked
	// under the exclusive lock; a shared lease checks them first. A real refusal
	// is the admission denial it always was; a Node that did not answer leaves
	// the job queued (#751).
	if !repository.visible_shared(outside, requested).await? {
		return Err(Error::Conflict("generated agent admission denied".into()));
	}
	repository
		.with_activation(
			outside,
			requested,
			Box::new(move |scope, _| {
				Box::pin(async move {
					// A rejected admission must roll back its proposed policy revision. A denial
					// referencing that uncommitted revision cannot be retained independently;
					// reconciliation records the durable failure through a separate transaction.
					activate_in(scope, requested, validation)
						.await
						.map_err(|error| match error {
							Error::ForbiddenBecause(_) => {
								Error::Conflict("generated agent admission denied".into())
							}
							error => error,
						})
				})
			}),
		)
		.await
}

pub async fn activate_in(
	scope: &mut dyn GenerationActivationScope,
	requested: &Request,
	validation: &DefinitionValidation,
) -> Result<()> {
	let job = scope.load(&requested.tenant, requested.id).await?;
	if job.status != GenerationStatus::Queued {
		return Ok(());
	}
	if job.expires_at <= scope.now() {
		return Err(Error::Conflict("generation request expired".into()));
	}
	scope.replace_subjects(job.subject_chain.clone());
	if !scope.visible_row(&job).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	scope.require_request(&job).await?;
	let current = scope.current_policy(&job).await?;
	if !current.spec.enabled {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	let mut spec: Spec = serde_json::from_value(scope.pinned_policy(&job).await?)?;
	// The pinned revision never changes, so it keeps the exposure tools of its day (#2506).
	aidash_domain::registry::bindings::repin_exposure_tools(
		scope.node_id(),
		&mut spec.template.config,
	);
	let _config = policy::validate(validation, &spec, &scope.snapshot().bundle)?;

	let snapshot = scope.bindings(&spec.template).await?;
	policy::validate_template_snapshot(&snapshot)?;
	for (reference, action) in snapshot
		.definitions
		.iter()
		.filter(|d| d.identity != snapshot.agent)
		.map(|d| {
			(
				d.identity.local(),
				crate::registry::bindings::component_action(&d.definition.kind),
			)
		})
		.chain(
			spec.embedding
				.iter()
				.map(|c| (c.provider.clone(), "embedding.invoke")),
		) {
		scope.catalog_entry(&reference, "registry.read").await?;
		scope.catalog_entry(&reference, action).await?;
	}
	publication::publish(scope, &job, &spec).await?;
	let entry: Entry = serde_json::from_value(job.definition.clone())?;
	scope
		.activate(&job, "generation-service", "registered approved definition")
		.await?;
	scope
		.delegate(
			job.task_id,
			&EntityRef {
				id: entry.id,
				version: entry.version,
			},
		)
		.await?;
	scope.announce_active(&job).await
}

pub async fn terminal(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	status: GenerationStatus,
	reason: &str,
) -> Result<()> {
	for attempt in 1..=crate::subnode_journal::MAX_ATTEMPTS {
		let result = terminal_once(outside, repository, requested, status, reason).await;
		if attempt == crate::subnode_journal::MAX_ATTEMPTS
			|| !result
				.as_ref()
				.is_err_and(crate::subnode_journal::is_conflict)
		{
			return result;
		}
	}
	unreachable!()
}

async fn terminal_once(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	status: GenerationStatus,
	reason: &str,
) -> Result<()> {
	repository
		.with_terminal(
			outside,
			requested,
			Box::new(move |scope, _| {
				Box::pin(async move {
					let job = scope.load(&requested.tenant, requested.id).await?;
					if job.active() {
						// A reconciler may have completed this Run while waiting for the lock.
						let phase = scope.run_phase(&job).await?;
						let terminal = match phase.as_deref() {
							Some("COMPLETED") => Some(GenerationStatus::Completed),
							Some("FAILED") => Some(GenerationStatus::Failed),
							Some("CANCELLED") => Some(GenerationStatus::Stopped),
							_ => None,
						};
						// A generated agent outlives the Run it was generated for while
						// another chain of the same root person uses it, a Duty included;
						// its lifetime, when one is set, still ends it (#1012 decision 49).
						if terminal.is_some()
							&& status != GenerationStatus::Expired
							&& job.status == GenerationStatus::Active
							&& scope.in_use(&job).await?
						{
							return Ok(());
						}
						let (status, reason) = if let Some(status) = terminal {
							(status, "run reached terminal state")
						} else {
							(status, reason)
						};
						scope
							.transition(&job, status, "generation-service", reason)
							.await?;
					}
					Ok(())
				})
			}),
		)
		.await
}

/// Recover a bounded batch while preserving remote-before-local and lock order.
pub async fn reconcile_remote(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
) -> Result<()> {
	next_pass_if_busy(repository.dispatch_remote(outside).await)?;
	next_pass_if_busy(repository.reconcile_foreign(outside).await)?;
	Ok(())
}

pub async fn reconcile_local(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProvisioning,
	validation: &DefinitionValidation,
) -> Result<usize> {
	let mut visibility = repository.begin_read(outside).await?;
	let jobs = visibility.jobs(outside).await?;
	let count = jobs.len();
	for job in jobs {
		// One unit of work per job (ADR 0153): an Atomic Transaction that
		// commits mid-pass fails only the job it interrupts.
		drop(visibility);
		visibility = repository.begin_read(outside).await?;
		let result = if job.expires_at <= repository.now() {
			terminal(
				outside,
				repository,
				&job,
				GenerationStatus::Expired,
				"generation lifetime elapsed",
			)
			.await
		} else if job.status == GenerationStatus::Queued {
			match activate(outside, repository, &job, validation).await {
				Err(Error::NodeUnreachable { node, .. }) => {
					// Nothing was refused: the job stays queued for the next tick,
					// and the others in this one still run.
					tracing::warn!(job = %job.id, %node, "a Node did not answer; the generation request stays queued");
					Ok(())
				}
				Err(error) if admission_rejected(&error) => {
					terminal(
						outside,
						repository,
						&job,
						GenerationStatus::Failed,
						&error.to_string(),
					)
					.await
				}
				result => result,
			}
		} else if job.status == GenerationStatus::PendingApproval {
			// No Run exists before approval, so only its ended Task selects a
			// pending request: the request is withdrawn (#1408).
			terminal(
				outside,
				repository,
				&job,
				GenerationStatus::Stopped,
				"its Task ended before approval",
			)
			.await
		} else {
			terminal(
				outside,
				repository,
				&job,
				GenerationStatus::Failed,
				"run reached terminal state",
			)
			.await
		};
		if !outside.is_usable() {
			return result.map(|()| count);
		}
		next_pass_if_busy(result)?;
	}
	if count > 0 {
		visibility.notify();
	}
	Ok(count)
}

/// A job whose Tenant refused its Authority Change, or that an Atomic
/// Transaction's commit interrupted, waits for the next pass, and the other
/// jobs go on without it.
fn next_pass_if_busy(result: Result<()>) -> Result<()> {
	match result {
		Err(Error::PolicyBusy { .. }) => Ok(()),
		// A commit interrupted the job; the next pass sees its fresh state.
		Err(Error::VisibilityChanged) => {
			tracing::debug!("an atomic transaction committed during provisioning; next pass");
			Ok(())
		}
		result => result,
	}
}

fn admission_rejected(error: &Error) -> bool {
	matches!(
		error,
		Error::Unauthorized
			| Error::ForbiddenBecause(_)
			| Error::Invalid(_)
			| Error::Conflict(_)
			| Error::Domain(aidash_domain::Error::Invalid(_) | aidash_domain::Error::Conflict(_))
	)
}

#[cfg(test)]
mod tests;
