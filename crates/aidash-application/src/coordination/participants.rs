//! Public Task facts only. Do not serialize an Agent definition, Run context or storage key.
use super::*;
use aidash_domain::{
	RunPhase, RunWaitDetail, WaitReason,
	message::{Author, BoardEntryKind},
};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Participant {
	pub run_id: RunId,
	pub agent_id: String,
	pub agent_version: String,
	pub agent_name: String,
	pub specialty: String,
	pub is_task_local_specialist: bool,
	pub execution_state: ParticipantExecution,
	pub announced_work: Vec<String>,
	pub work_claims: Vec<WorkClaim>,
	pub published_artifacts: Vec<PublishedArtifact>,
	pub waiting_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParticipantExecution {
	pub phase: RunPhase,
	pub wait_reason: Option<WaitReason>,
	pub wait_detail: Option<RunWaitDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishedArtifact {
	#[serde(flatten)]
	pub reference: ArtifactVersionRef,
	pub name: String,
}

impl WorkspaceState {
	pub fn participant_list(
		&self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Vec<Participant>> {
		self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		let details = self.wait_details(auth.task_id, now)?;
		let mut list = Vec::new();
		for run in state
			.runs
			.values()
			.filter(|r| r.role_kind == RunKind::Participant)
		{
			let agent = run.agent();
			let (agent_name, specialty) = if let Some(local) = state.specialists.get(&agent) {
				(
					local.name.clone(),
					local
						.uses
						.skills
						.iter()
						.cloned()
						.collect::<Vec<_>>()
						.join(", "),
				)
			} else if let Some(saved) = self.registry.agents.get(&agent) {
				(saved.definition.name.clone(), saved.description.clone())
			} else {
				(run.agent_id.clone(), String::new())
			};
			let wait_detail = details.get(&run.id).copied();
			list.push(Participant {
				run_id: run.id,
				agent_id: run.agent_id.clone(),
				agent_version: run.agent_version.clone(),
				agent_name,
				specialty,
				is_task_local_specialist: run.is_task_local_specialist,
				execution_state: ParticipantExecution {
					phase: run.phase,
					wait_reason: run.wait_reason,
					wait_detail,
				},
				announced_work: state
					.messages
					.iter()
					.filter(|m| {
						m.author == Author::Run(run.id)
							&& m.board_kind == Some(BoardEntryKind::Announcement)
					})
					.map(|m| m.body.clone())
					.collect(),
				work_claims: state
					.claims
					.iter()
					.filter(|claim| claim.holder_run_id == run.id && claim.is_live(now))
					.cloned()
					.collect(),
				published_artifacts: state
					.artifacts
					.iter()
					.filter(|a| {
						a.author_run_id == run.id && !state.withdrawn.contains(&a.reference())
					})
					.map(|a| PublishedArtifact {
						reference: a.reference(),
						name: a.name.clone(),
					})
					.collect(),
				waiting_reason: wait_detail
					.map(|detail| detail.to_string())
					.or_else(|| run.wait_reason.map(|reason| reason.to_string())),
			});
		}
		Ok(list)
	}
}
