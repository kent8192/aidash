use super::*;
use aidash_domain::{
	NoticePriority, PeerWait, PeerWaitCondition as Condition, PeerWaitOutcome, PeerWaitRefusal,
	PeerWaitRegistration, PeerWaitResolution as Resolution,
	message::Author,
	peer_wait::{ImpossibleCondition, ImpossibleReason},
};

impl WorkspaceState {
	/// Validate a `peer_wait` request and resolve it immediately when a condition already holds,
	/// without releasing the Run's lease yet. External ACP calls use this during the turn so the
	/// Worker can suspend and checkpoint the Execution Pod before calling [`Self::commit_peer_wait`].
	pub fn prepare_peer_wait(
		&mut self,
		auth: RunAuthority,
		mut request: PeerWait,
		now: DateTime<Utc>,
	) -> Result<PeerWaitOutcome> {
		let run = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		for condition in &mut request.any_of {
			if let Condition::ClaimReleased {
				claim_id,
				claim_generation,
			} = condition && claim_generation.is_none()
			{
				*claim_generation = state
					.claims
					.iter()
					.find(|claim| claim.id == *claim_id)
					.map(|claim| claim.claim_generation);
			}
		}
		let mut wait = request
			.register(&run.peer_wait_history, state.last_task_seq(), now)
			.map_err(aidash_domain::Error::from)?;
		let id = auth.run_id;
		let state = self.task_mut(auth.task_id)?;
		if let Some(reason) = state.evaluate_wait(id, &mut wait, now) {
			state
				.runs
				.get_mut(&id)
				.expect("admitted Run")
				.peer_wait_history
				.record(&wait, &reason);
			return Ok(PeerWaitOutcome::Resolved(reason));
		}
		if !state.can_escape(id, &wait) {
			return Err(aidash_domain::Error::from(PeerWaitRefusal::CircularWait).into());
		}
		Ok(PeerWaitOutcome::Waiting(wait))
	}

	/// Commit a previously prepared [`PeerWaitRegistration`], re-evaluating whether a condition
	/// matched meanwhile before releasing the Run's lease and claims.
	pub fn commit_peer_wait(
		&mut self,
		auth: RunAuthority,
		mut wait: PeerWaitRegistration,
		now: DateTime<Utc>,
	) -> Result<PeerWaitOutcome> {
		self.participant(auth, now)?;
		let id = auth.run_id;
		let state = self.task_mut(auth.task_id)?;
		if let Some(reason) = state.evaluate_wait(id, &mut wait, now) {
			state
				.runs
				.get_mut(&id)
				.expect("admitted Run")
				.peer_wait_history
				.record(&wait, &reason);
			return Ok(PeerWaitOutcome::Resolved(reason));
		}
		if !state.can_escape(id, &wait) {
			return Err(aidash_domain::Error::from(PeerWaitRefusal::CircularWait).into());
		}

		let run = state.runs.get_mut(&id).expect("admitted Run");
		run.peer_wait = Some(wait.clone());
		run.leave(&auth, Leave::Wait(WaitReason::Peer), now)
			.map_err(aidash_domain::Error::from)?;
		state.cleanup(id, now);
		for claim in &mut state.claims {
			if claim.holder_run_id == id && claim.is_live(now) {
				claim.released_at = Some(now);
			} else if wait.any_of.iter().any(|c| {
				matches!(
					c,
					Condition::ClaimReleased { claim_id, claim_generation: Some(generation) }
						if *claim_id == claim.id && *generation == claim.claim_generation
				)
			}) {
				claim.wait(id);
			}
		}
		state.resolve_peer_waits(now)?;
		Ok(PeerWaitOutcome::Waiting(wait))
	}

	pub fn peer_wait(
		&mut self,
		auth: RunAuthority,
		request: PeerWait,
		now: DateTime<Utc>,
	) -> Result<PeerWaitOutcome> {
		match self.prepare_peer_wait(auth, request, now)? {
			resolved @ PeerWaitOutcome::Resolved(_) => Ok(resolved),
			PeerWaitOutcome::Waiting(wait) => self.commit_peer_wait(auth, wait, now),
		}
	}
}

impl TaskState {
	fn live_peer(&self, id: RunId, other: RunId) -> bool {
		id != other
			&& self
				.run(other)
				.is_ok_and(|r| r.role_kind == RunKind::Participant && !r.phase.has_ended())
	}

	fn can_escape(&self, caller: RunId, proposed: &PeerWaitRegistration) -> bool {
		let mut work = vec![caller];
		let mut visited = BTreeSet::new();
		while let Some(id) = work.pop() {
			if !visited.insert(id) {
				continue;
			}
			let wait = if id == caller {
				proposed
			} else if let Some(wait) = self.runs[&id].peer_wait.as_ref() {
				wait
			} else {
				return true;
			};
			for condition in &wait.any_of {
				if wait.impossible.iter().any(|x| x.condition == *condition) {
					continue;
				}
				match condition {
					Condition::Elapsed { .. } | Condition::ClaimReleased { .. } => return true,
					Condition::MessageFrom { run_id } => {
						if self.live_peer(id, *run_id) {
							work.push(*run_id);
						}
					}
					Condition::Reply { message_id } => {
						let Some(target) = self.messages.iter().find(|m| m.id == *message_id)
						else {
							continue;
						};
						if target.recipient_run_ids.is_empty() {
							work.extend(
								self.runs
									.keys()
									.copied()
									.filter(|other| self.live_peer(id, *other)),
							);
						} else {
							work.extend(
								target
									.recipient_run_ids
									.iter()
									.copied()
									.filter(|other| self.live_peer(id, *other)),
							);
						}
					}
					Condition::Mention | Condition::Artifact { .. } => {
						work.extend(
							self.runs
								.keys()
								.copied()
								.filter(|other| self.live_peer(id, *other)),
						);
					}
				}
			}
		}
		false
	}

	fn impossible(&self, id: RunId, c: &Condition) -> Option<ImpossibleReason> {
		let has_peer = || self.runs.keys().any(|other| self.live_peer(id, *other));
		match c {
			Condition::MessageFrom { run_id } if !self.live_peer(id, *run_id) => {
				Some(ImpossibleReason::RunUnavailable)
			}
			Condition::Reply { message_id } => {
				let Some(target) = self.messages.iter().find(|m| m.id == *message_id) else {
					return Some(ImpossibleReason::MissingMessage);
				};
				if target.recipient_run_ids.is_empty() {
					(!has_peer()).then_some(ImpossibleReason::NoOtherParticipant)
				} else {
					(!target
						.recipient_run_ids
						.iter()
						.any(|other| self.live_peer(id, *other)))
					.then_some(ImpossibleReason::RunUnavailable)
				}
			}
			Condition::Artifact {
				artifact_id,
				minimum_version,
			} => {
				let mut versions = self.artifacts.iter().filter(|a| a.id == *artifact_id);
				if self
					.withdrawn
					.iter()
					.any(|v| v.artifact_id == *artifact_id && v.version >= *minimum_version)
					|| (versions.clone().next().is_some()
						&& versions.all(|a| self.withdrawn.contains(&a.reference())))
				{
					Some(ImpossibleReason::ArtifactWithdrawn)
				} else {
					(!has_peer()).then_some(ImpossibleReason::NoOtherParticipant)
				}
			}
			Condition::ClaimReleased {
				claim_id,
				claim_generation,
			} if !self.claims.iter().any(|claim| {
				claim.id == *claim_id
					&& claim.holder_run_id != id
					&& claim_generation.is_none_or(|g| g <= claim.claim_generation)
			}) =>
			{
				Some(ImpossibleReason::ClaimUnavailable)
			}
			Condition::Mention if !has_peer() => Some(ImpossibleReason::NoOtherParticipant),
			_ => None,
		}
	}

	fn evaluate_wait(
		&self,
		id: RunId,
		wait: &mut PeerWaitRegistration,
		now: DateTime<Utc>,
	) -> Option<Resolution> {
		let run = &self.runs[&id];
		let inbox = &self.inboxes[&id];
		let after = run
			.peer_wait_history
			.last_match_task_seq
			.max(inbox.joined_at_task_seq);
		let mut first = None;
		let mut first_key = None;
		let mut consider = |at: DateTime<Utc>, seq: u64, reason: Resolution| {
			let key = (at, seq);
			if at <= now && first_key.is_none_or(|prior| key < prior) {
				first_key = Some(key);
				first = Some(reason);
			}
		};
		for notice in inbox.pending(&self.messages) {
			if notice.priority == NoticePriority::Urgent {
				consider(
					notice.created_at,
					notice.task_seq,
					Resolution::Urgent {
						notice_id: notice.id,
					},
				);
			}
		}
		for condition in &wait.any_of {
			let matched = |message: Option<&Message>, artifact_version, claim_generation| {
				Resolution::Matched {
					condition: condition.clone(),
					message_id: message.map(|m| m.id),
					task_seq: message.map(|m| m.task_seq),
					artifact_version,
					claim_generation,
				}
			};
			match condition {
				Condition::Elapsed { seconds } => consider(
					wait.registered_at + Duration::seconds((*seconds).into()),
					0,
					matched(None, None, None),
				),
				Condition::ClaimReleased {
					claim_id,
					claim_generation,
				} => {
					if let Some(claim) = self.claims.iter().find(|claim| claim.id == *claim_id) {
						let generation = claim_generation.unwrap_or(claim.claim_generation);
						if generation < claim.claim_generation {
							consider(
								claim.initial_granted_at,
								0,
								matched(None, None, Some(generation)),
							);
						} else if generation == claim.claim_generation {
							consider(
								claim
									.released_at
									.unwrap_or(claim.expires_at)
									.min(claim.expires_at),
								0,
								matched(None, None, Some(generation)),
							);
						}
					}
				}
				Condition::Artifact {
					artifact_id,
					minimum_version,
				} => {
					if let Some(a) = self
						.artifacts
						.iter()
						.filter(|a| {
							a.id == *artifact_id
								&& a.version >= *minimum_version
								&& !self.withdrawn.contains(&a.reference())
						})
						.min_by_key(|a| a.version)
					{
						consider(a.created_at, 0, matched(None, Some(a.version), None));
					}
				}
				Condition::Reply { .. } | Condition::MessageFrom { .. } | Condition::Mention => {
					if let Some(m) = self.messages.iter().find(|m| {
						m.task_seq > after
							&& m.author != Author::Run(id)
							&& match condition {
								Condition::Reply { message_id } => {
									m.reply_to_id == Some(*message_id)
								}
								Condition::MessageFrom { run_id } => {
									m.author == Author::Run(*run_id)
								}
								Condition::Mention => m.recipient_run_ids.contains(&id),
								_ => false,
							}
					}) {
						consider(m.created_at, m.task_seq, matched(Some(m), None, None));
					}
				}
			}
		}
		consider(
			wait.deadline_at,
			u64::MAX,
			Resolution::TimedOut {
				deadline_at: wait.deadline_at,
			},
		);
		if first.is_some() {
			return first;
		}
		wait.impossible = wait
			.any_of
			.iter()
			.filter_map(|condition| {
				self.impossible(id, condition)
					.map(|reason| ImpossibleCondition {
						condition: condition.clone(),
						reason,
					})
			})
			.collect();
		(wait.impossible.len() == wait.any_of.len()).then(|| Resolution::Impossible {
			conditions: wait.impossible.clone(),
		})
	}

	pub fn peer_wait_deadline(&self, wait: &PeerWaitRegistration) -> DateTime<Utc> {
		wait.any_of
			.iter()
			.filter_map(|condition| match condition {
				Condition::Elapsed { seconds } => {
					Some(wait.registered_at + Duration::seconds((*seconds).into()))
				}
				Condition::ClaimReleased {
					claim_id,
					claim_generation,
				} => self
					.claims
					.iter()
					.find(|claim| {
						claim.id == *claim_id
							&& claim_generation.is_none_or(|g| g == claim.claim_generation)
					})
					.map(|claim| {
						claim
							.released_at
							.unwrap_or(claim.expires_at)
							.min(claim.expires_at)
					}),
				_ => None,
			})
			.fold(wait.deadline_at, DateTime::min)
	}

	pub(super) fn peer_ready_at(&self, run: &TaskRun, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
		let mut wait = run.peer_wait.clone()?;
		self.evaluate_wait(run.id, &mut wait, now)?;
		Some(self.peer_wait_deadline(&wait).min(now))
	}

	/// Wake each matching Run exactly once, recording the result for the next lease.
	pub fn resolve_peer_waits(&mut self, now: DateTime<Utc>) -> Result<()> {
		let waiting: Vec<_> = self
			.runs
			.values()
			.filter(|r| r.wait_reason == Some(WaitReason::Peer))
			.filter_map(|r| Some((r.id, r.peer_wait.clone()?)))
			.collect();
		for (id, mut wait) in waiting {
			let Some(resolution) = self.evaluate_wait(id, &mut wait, now) else {
				self.runs.get_mut(&id).expect("waiting Run").peer_wait = Some(wait);
				continue;
			};
			let run = self.runs.get_mut(&id).expect("waiting Run");
			run.peer_wait_history.record(&wait, &resolution);
			let harness = self
				.activities
				.iter()
				.rev()
				.find(|activity| activity.run_id == id)
				.map_or(aidash_domain::HarnessKind::InternalModel, |a| {
					a.harness_kind
				});
			self.record(
				id,
				harness,
				aidash_domain::run_activity::NewActivity {
					kind: aidash_domain::RunActivityKind::CoordinationCall,
					label: "peer_wait".into(),
					status: Some("done".into()),
					started_at: wait.registered_at,
					finished_at: Some(now),
					usage: Default::default(),
					payload: serde_json::Map::from_iter([
						("tool_name".to_owned(), serde_json::json!("peer_wait")),
						("peer_wait".into(), serde_json::to_value(&wait)?),
						("resolved_at".into(), serde_json::json!(now)),
						("resolution".into(), serde_json::to_value(&resolution)?),
					]),
				},
				None,
			)?;
			self.resolve_wait(
				id,
				serde_json::to_value(PeerWaitOutcome::Resolved(resolution))?,
				now,
			)?;
		}
		Ok(())
	}
}
