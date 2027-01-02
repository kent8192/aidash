//! Exclusive work and immutable results in one Workspace transaction (ADR 0286).
use crate::coordination::{TaskState, WorkspaceState};
use crate::{Error, Result};
use aidash_domain::{
	Artifact, ArtifactVersionRef, BoardEntryKind, Message, RunAuthority, WorkClaim,
	artifact::{CompletedRange, NewArtifact},
	external_operations::ClaimHold,
	ids::ClaimId,
	message::Author,
	work_claims::{Acquisition, ClaimedResource, Progress, WorkClaimRenewal},
};
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Only the host supplies test output and counters, observed on the current execution.
/// A tool request can name a published version. It cannot deserialize an observation.
pub enum ClaimProgress<'a> {
	Published(ArtifactVersionRef),
	Test {
		observed_at: DateTime<Utc>,
		command: &'a str,
		exit_code: i32,
		output: &'a [u8],
	},
	Count {
		observed_at: DateTime<Utc>,
		unit: &'a str,
		through: u64,
	},
}

/// The published versions a successor can read and the units still needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handover {
	pub published: Vec<ArtifactVersionRef>,
	pub remaining: Vec<CompletedRange>,
}

fn missing_claim() -> Error {
	Error::NotFound("Work Claim".into())
}

impl TaskState {
	pub(crate) fn claim(&self, id: ClaimId) -> Result<&WorkClaim> {
		self.claims
			.iter()
			.find(|c| {
				c.id == id
					&& c.workspace_id == self.task.workspace_id
					&& c.resource.task_id == self.task.id
			})
			.ok_or_else(missing_claim)
	}

	/// A grant and its publications are linked through Board Messages. Two
	/// resources may use the same input and the same unit names independently.
	fn published_for(&self, id: ClaimId) -> Vec<Artifact> {
		let versions: BTreeSet<_> = self
			.messages
			.iter()
			.filter(|m| m.claim_id == Some(id))
			.flat_map(|m| m.artifact_refs.iter().copied())
			.collect();
		self.artifacts
			.iter()
			.filter(|a| {
				a.workspace_id == self.task.workspace_id
					&& a.task_id == self.task.id
					&& versions.contains(&a.reference())
					&& !self.withdrawn.contains(&a.reference())
			})
			.cloned()
			.collect()
	}

	fn progress(
		&self,
		claim: &WorkClaim,
		evidence: ClaimProgress<'_>,
		now: DateTime<Utc>,
	) -> Result<Progress> {
		let stale = || Error::Conflict("progress must advance the current grant".into());
		let previous = self
			.renewals
			.iter()
			.filter(|r| r.claim_id == claim.id && r.claim_generation == claim.claim_generation)
			.map(|r| r.renewed_at)
			.max();
		let fresh = |at| {
			at >= claim.initial_granted_at && at <= now && previous.is_none_or(|last| at > last)
		};
		match evidence {
			ClaimProgress::Published(reference) => self
				.published_for(claim.id)
				.iter()
				.find(|a| a.reference() == reference && fresh(a.created_at))
				.and_then(|a| Progress::from_artifact(claim, a))
				.ok_or_else(stale),
			ClaimProgress::Test {
				observed_at,
				command,
				exit_code,
				output,
			} if fresh(observed_at) && !command.trim().is_empty() => {
				Ok(Progress::from_test(claim, command, exit_code, output))
			}
			ClaimProgress::Count {
				observed_at,
				unit,
				through,
			} if fresh(observed_at) && i64::try_from(through).is_ok() => {
				Progress::from_count(claim, unit, through, &self.published_for(claim.id))?
					.ok_or_else(stale)
			}
			_ => Err(stale()),
		}
	}
}

impl WorkspaceState {
	/// Insert or lock the unique resource row and announce each grant exactly once.
	pub fn claim_work(
		&mut self,
		auth: RunAuthority,
		resource: ClaimedResource,
		now: DateTime<Utc>,
	) -> Result<(ClaimId, Acquisition)> {
		let run = self.participant(auth, now)?.clone();
		let resource = ClaimedResource::new(
			resource.task_id,
			resource.resource_kind,
			resource.resource_key,
			resource.input_version,
		)?;
		let state = self.task_mut(auth.task_id)?;
		state.resolve_peer_waits(now)?;
		let (claim, acquired) = match state.claims.iter_mut().find(|c| c.resource == resource) {
			Some(claim) => {
				let acquired = claim.acquire(
					&run,
					&auth,
					|id| {
						state.runs.get(&id).is_some_and(|r| {
							(r.phase.is_executing() && !r.lease_has_expired(now))
								|| r.wait_reason == Some(aidash_domain::WaitReason::Peer)
						})
					},
					now,
				)?;
				(claim, acquired)
			}
			None => {
				let claim = WorkClaim::grant(Uuid::new_v4().into(), resource, &run, &auth, now)?;
				let acquired = Acquisition::Granted(claim.claim_generation);
				state.claims.push(claim);
				(state.claims.last_mut().expect("inserted claim"), acquired)
			}
		};
		let id = claim.id;
		if matches!(acquired, Acquisition::Granted(_)) {
			let message = Message::of_claim(Uuid::new_v4().into(), &state.task, claim);
			state.announce(message)?;
		}
		Ok((id, acquired))
	}

	/// Keep the grant's original hard cap and insert the fingerprint with the renewal.
	pub fn renew_claim(
		&mut self,
		auth: RunAuthority,
		held: ClaimHold,
		evidence: ClaimProgress<'_>,
		now: DateTime<Utc>,
	) -> Result<WorkClaimRenewal> {
		let run = self.participant(auth, now)?.clone();
		let state = self.task_mut(auth.task_id)?;
		let index = state
			.claims
			.iter()
			.position(|c| c.id == held.claim_id)
			.ok_or_else(missing_claim)?;
		let progress = state.progress(&state.claims[index], evidence, now)?;
		let renewal = state.claims[index].renew(
			(&run, &auth),
			held.claim_generation,
			&progress,
			&state.renewals,
			now,
		)?;
		state.renewals.push(renewal.clone());
		Ok(renewal)
	}

	pub fn release_claim(
		&mut self,
		auth: RunAuthority,
		held: ClaimHold,
		now: DateTime<Utc>,
	) -> Result<()> {
		let run = self.participant(auth, now)?.clone();
		let state = self.task_mut(auth.task_id)?;
		let claim = state
			.claims
			.iter_mut()
			.find(|c| c.id == held.claim_id)
			.ok_or_else(missing_claim)?;
		claim.release(&run, &auth, held.claim_generation, now)?;
		state.resolve_peer_waits(now)
	}

	/// The authoritative digest, size and storage key come from a completed blob write.
	/// The message and immutable version commit with the execution and claim checks.
	pub fn publish(
		&mut self,
		auth: RunAuthority,
		mut new: NewArtifact,
		under: Option<ClaimHold>,
		now: DateTime<Utc>,
	) -> Result<Artifact> {
		let run = self.participant(auth, now)?.clone();
		if self.tasks.values().any(|state| {
			state.task.id != auth.task_id && state.artifacts.iter().any(|a| a.id == new.id)
		}) {
			return Err(Error::Conflict(
				"this Artifact belongs to another Task".into(),
			));
		}
		let state = self.task_mut(auth.task_id)?;
		let newest = state
			.artifacts
			.iter()
			.filter(|a| a.id == new.id)
			.max_by_key(|a| a.version);
		if state.messages.iter().any(|m| {
			m.claim_id.is_some()
				&& m.claim_id != under.map(|h| h.claim_id)
				&& m.artifact_refs.iter().any(|r| r.artifact_id == new.id)
		}) {
			return Err(Error::Conflict(
				"another Work Claim owns this Artifact".into(),
			));
		}
		let grant = if let Some(held) = under {
			let claim = state.claim(held.claim_id)?;
			if new
				.input_version
				.as_ref()
				.is_some_and(|input| input != &claim.resource.input_version)
			{
				return Err(Error::Invalid(
					"the published input differs from the claimed input".into(),
				));
			}
			new.input_version = Some(claim.resource.input_version.clone());
			Some((claim, held.claim_generation))
		} else {
			None
		};
		let artifact = Artifact::publish(new, newest, &state.task, &run, &auth, grant, now)?;
		if state
			.artifacts
			.iter()
			.any(|a| a.name == artifact.name && a.version == artifact.version)
		{
			return Err(Error::Conflict(
				"this Artifact name and version are published already".into(),
			));
		}
		state.artifacts.push(artifact.clone());
		if let Some(held) = under {
			let (kind, body) = match &artifact.completed_range {
				Some(range) => (
					BoardEntryKind::Handover,
					format!(
						"Published {} {} through {} in {} v{}.",
						range.unit(),
						range.from(),
						range.through(),
						artifact.name,
						artifact.version
					),
				),
				None => (
					BoardEntryKind::Progress,
					format!("Published {} v{}.", artifact.name, artifact.version),
				),
			};
			state.announce(Message {
				id: Uuid::new_v4().into(),
				workspace_id: auth.workspace_id,
				task_id: auth.task_id,
				author: Author::Run(auth.run_id),
				recipient_run_ids: vec![],
				priority: Default::default(),
				reason: None,
				task_seq: 0,
				goal_revision: None,
				reply_to_id: None,
				board_kind: Some(kind),
				body,
				artifact_refs: vec![artifact.reference()],
				claim_id: Some(held.claim_id),
				mcp_client: None,
				created_at: now,
			})?;
		} else {
			state.resolve_peer_waits(now)?;
		}
		Ok(artifact)
	}

	pub fn handover(
		&self,
		auth: RunAuthority,
		held: ClaimHold,
		range: &CompletedRange,
		now: DateTime<Utc>,
	) -> Result<Handover> {
		self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let claim = state.claim(held.claim_id)?;
		claim
			.authorizes(auth.run_id, held.claim_generation, now)
			.map_err(aidash_domain::Error::from)?;
		let published = state.published_for(claim.id);
		let remaining = range.remaining(&claim.resource.input_version, &published);
		Ok(Handover {
			published: published.iter().map(Artifact::reference).collect(),
			remaining,
		})
	}
}

#[cfg(test)]
mod tests;
