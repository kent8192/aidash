//! One recoverable coordinator step over durable storage and participant ports.
use crate::{
	Error, Result,
	ports::transactions::coordination::{
		CoordinatorRepository, ParticipantTransport, RecoveryScope,
	},
};
use aidash_domain::transactions::{
	CoordinatorDecision, CoordinatorTransition, Manifest,
	authority::{Decision, Status},
	coordination::{
		LocalStatus, ParticipantOperation, Vote, decision_matches, next_participant,
		next_transition, validate_acknowledgement,
	},
	share::Share,
};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct Coordinator {
	repository: Arc<dyn CoordinatorRepository>,
	transport: Arc<dyn ParticipantTransport>,
}

impl Coordinator {
	pub fn new(
		repository: Arc<dyn CoordinatorRepository>,
		transport: Arc<dyn ParticipantTransport>,
	) -> Self {
		Self {
			repository,
			transport,
		}
	}

	pub async fn status(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Status> {
		self.repository.status(outside, id).await
	}

	pub async fn votes(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Vec<Vote>> {
		self.repository.votes(outside, id).await
	}

	/// The coordinator's decision for the participant holding `share`.
	pub async fn decision(
		&self,
		outside: &mut crate::OutsideTx,
		share: &Share,
	) -> Result<Decision> {
		let proof =
			if aidash_domain::nodes::same_deployment(&share.coordinator, self.repository.node_id())
			{
				self.status(outside, share.id).await?.decision()
			} else {
				self.transport.decision(outside, share).await?
			};
		if !decision_matches(share, &share.digest()?, &proof) {
			return Err(Error::Conflict(
				"coordinator decision does not match participant manifest".into(),
			));
		}
		Ok(proof)
	}

	pub async fn abort(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Status> {
		// Peer I/O holds the recovery lease. Deployment Administrator abort must still compete for
		// the immutable decision under the storage row lock, without that lease.
		self.repository
			.transition(
				outside,
				id,
				CoordinatorTransition::Decide(CoordinatorDecision::Abort),
				"Deployment Administrator requested abort",
			)
			.await?;
		let existing = self.status(outside, id).await?;
		if existing.decision.as_deref() == Some("COMMIT") {
			return Err(Error::Conflict("commit is irrevocable".into()));
		}
		Ok(existing)
	}

	/// Recovery repeats this exact step without process-local outcome assumptions.
	pub async fn advance(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Status> {
		let mut scope = self.repository.acquire_recovery(outside, id).await?;
		let result = self.advance_locked(outside, scope.as_mut(), id).await;
		scope.release().await?;
		result
	}

	async fn advance_locked(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &mut dyn RecoveryScope,
		id: Uuid,
	) -> Result<Status> {
		let state = self.status(outside, id).await?;
		if state.complete {
			return Ok(state);
		}
		scope.touch(outside).await?;
		let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
		if state.decision.is_none() && manifest.deadline <= self.repository.now() {
			self.repository
				.transition(
					outside,
					id,
					CoordinatorTransition::Decide(CoordinatorDecision::Abort),
					"deadline elapsed before durable decision",
				)
				.await?;
			return self.status(outside, id).await;
		}
		let votes = self.votes(outside, id).await?;
		if let Some((vote, operation)) = next_participant(&state, &votes)? {
			let share = state.share(&vote.node_id)?;
			match self.send(outside, &state, &share, operation).await {
				Ok(response) => {
					validate_acknowledgement(&share, &state, operation, &response)?;
					self.repository.fault(id, "coordinator.vote.before").await?;
					self.repository
						.settle_authority(outside, id, &vote.node_id, &response.phase)
						.await?;
					scope
						.acknowledge(outside, &vote.node_id, &response.phase)
						.await?;
					self.repository.fault(id, "coordinator.vote.after").await?;
				}
				Err(error) => {
					// Only a reservation can be refused because another transaction
					// owns the gate. Older peers also signal pending for a busy row
					// during prepare. A lost reservation is an explicit conflict.
					if state.decision.is_none()
						&& (matches!(
							error,
							Error::Conflict(_)
								| Error::Invalid(_) | Error::NotFound(_)
								| Error::ForbiddenBecause(_)
								| Error::Unauthorized
						) || (operation == ParticipantOperation::Reserve
							&& matches!(error, Error::TransactionPending)
							&& self.repository.scoped(outside, id).await?))
					{
						self.repository
							.transition(
								outside,
								id,
								CoordinatorTransition::Decide(CoordinatorDecision::Abort),
								&error.to_string(),
							)
							.await?;
					} else {
						scope.record_error(outside, &error.to_string()).await?;
					}
				}
			}
		} else {
			let (change, detail) = next_transition(&state, &votes)?;
			self.repository
				.transition(outside, id, change, detail)
				.await?;
		}
		self.status(outside, id).await
	}

	/// Send one participant its own share, never the manifest (ADR 0151).
	async fn send(
		&self,
		outside: &mut crate::OutsideTx,
		state: &Status,
		share: &Share,
		operation: ParticipantOperation,
	) -> Result<LocalStatus> {
		let node = &share.part.node_id;
		if operation == ParticipantOperation::Reserve {
			self.repository
				.issue_authority(outside, state, node)
				.await?;
		}
		self.transport.send(outside, share, node, operation).await
	}

	pub async fn recover_once(&self, outside: &mut crate::OutsideTx) -> Result<()> {
		self.recover_kind(outside, false).await?;
		self.recover_kind(outside, true).await
	}

	pub async fn recover_kind(&self, outside: &mut crate::OutsideTx, aborted: bool) -> Result<()> {
		let batch = self.repository.recovery_batch(outside, aborted).await?;
		for id in batch.ids() {
			if let Err(error) = self.advance(outside, *id).await {
				tracing::warn!(%id, %error, "atomic transaction recovery pending");
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
