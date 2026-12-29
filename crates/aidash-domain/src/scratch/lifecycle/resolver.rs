//! Read-only progress witnesses for the lifecycle reducer (ADR 0231 §3).
use super::{CheckpointKey, CheckpointState, LayerState, Pod, PodState, Slot, StorageState, layer};
use chrono::{DateTime, Utc};
use std::num::NonZeroU64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodWaitResolver {
	RunnerProvision {
		generation: NonZeroU64,
		lease_expires_at: Option<DateTime<Utc>>,
	},
	RunnerTermination {
		generation: NonZeroU64,
		lease_expires_at: Option<DateTime<Utc>>,
	},
	RunningLease {
		generation: NonZeroU64,
		lease_expires_at: Option<DateTime<Utc>>,
		stop_at: Option<DateTime<Utc>>,
	},
	PooledIdle {
		generation: NonZeroU64,
		lease_expires_at: Option<DateTime<Utc>>,
	},
	/// PodGone or TerminationConfirmed per generation, or NodeGone for its node.
	RetiringProof { generations: Vec<NonZeroU64> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodActivity {
	Active,
	Suspended(PodWaitResolver),
	Quiet,
}

impl Pod {
	fn current_resolver(&self) -> Option<PodWaitResolver> {
		let generation = self.generation;
		let lease_expires_at = self.lease_expires_at;
		Some(match self.state {
			PodState::Provisioning => PodWaitResolver::RunnerProvision {
				generation,
				lease_expires_at,
			},
			PodState::Draining => PodWaitResolver::RunnerTermination {
				generation,
				lease_expires_at,
			},
			PodState::Running => PodWaitResolver::RunningLease {
				generation,
				lease_expires_at,
				stop_at: self.stop_at,
			},
			PodState::Pooled => PodWaitResolver::PooledIdle {
				generation,
				lease_expires_at,
			},
			PodState::Stopped | PodState::Lost => return None,
		})
	}

	fn retiring_proof(&self) -> Option<PodWaitResolver> {
		(!self.retiring.is_empty()).then(|| PodWaitResolver::RetiringProof {
			generations: self.retiring.iter().map(|old| old.generation).collect(),
		})
	}

	/// Primary obligation. A replacement does not discharge older incarnations.
	pub fn wait_resolver(&self) -> Option<PodWaitResolver> {
		self.retiring_proof().or_else(|| self.current_resolver())
	}

	pub fn activity(&self) -> PodActivity {
		match self.wait_resolver() {
			Some(PodWaitResolver::RunningLease { stop_at: None, .. }) => PodActivity::Active,
			Some(wait) => PodActivity::Suspended(wait),
			None => PodActivity::Quiet,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayerWaitResolver {
	/// Saving cannot issue its final snapshot until all writers are gone.
	PodQuiet {
		task_generation: NonZeroU64,
		stop_at: Option<DateTime<Utc>>,
	},
	/// SnapshotUploaded, SaveFailed, or the request timeout on Tick.
	Snapshot {
		checkpoint: CheckpointKey,
		task_generation: NonZeroU64,
		answer_by: Option<DateTime<Utc>>,
	},
	/// A request sent under an earlier Task generation. Its reply is stale and
	/// ignored. Tick retires it at `answer_by`, then asks again under the
	/// current generation if a volume remains, or records the copy missing.
	StaleSnapshot {
		checkpoint: CheckpointKey,
		sent_generation: NonZeroU64,
		answer_by: Option<DateTime<Utc>>,
	},
	RetrySnapshot {
		checkpoint: CheckpointKey,
		task_generation: NonZeroU64,
		retry_at: DateTime<Utc>,
	},
	SaveAgainOrDiscard {
		task_generation: NonZeroU64,
		can_discard: bool,
	},
	CopyChecked {
		checkpoint: CheckpointKey,
		digest: String,
	},
	VolumeGone {
		task_generation: NonZeroU64,
		claim_uid: Option<String>,
	},
	VolumeResized {
		task_generation: NonZeroU64,
		target: Option<u64>,
	},
	GrowthWanted {
		target: Option<u64>,
	},
	/// Requires a recovered Sample, even after the hold interval elapses.
	RecoveredSample {
		clear_at: Option<DateTime<Utc>>,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotWaitResolver {
	Pod(PodWaitResolver),
	Layer(LayerWaitResolver),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotActivity {
	Active,
	Suspended(SlotWaitResolver),
	Quiet,
}

impl Slot {
	/// All obligations, including background work and the normal running lease.
	pub fn wait_resolvers(&self) -> Vec<SlotWaitResolver> {
		use LayerWaitResolver as Wait;
		let mut waits = Vec::new();
		if let Some(pod) = &self.pod {
			waits.extend(
				pod.retiring_proof()
					.into_iter()
					.chain(pod.current_resolver())
					.map(SlotWaitResolver::Pod),
			);
		}
		let mut push = |wait| waits.push(SlotWaitResolver::Layer(wait));
		let task_generation = self.layer.task_generation;
		match self.layer.state {
			LayerState::Saving
				if (self.layer.claim_uid.is_none() && !self.pod_quiet())
					|| (self.layer.claim_uid.is_some() && !self.ready_for_final_snapshot()) =>
			{
				push(Wait::PodQuiet {
					task_generation,
					stop_at: self.pod.as_ref().and_then(|pod| pod.stop_at),
				})
			}
			// Once draining (or quiet when unclaimed), settle has requested the
			// final checkpoint below or begun release.
			LayerState::Saving | LayerState::Active | LayerState::Stowed | LayerState::Released => {
			}
			LayerState::Unsaved => push(Wait::SaveAgainOrDiscard {
				task_generation,
				can_discard: self.layer.task_ended,
			}),
			LayerState::Recovering => {
				if self.layer.has_volume {
					push(Wait::VolumeGone {
						task_generation,
						claim_uid: self.layer.claim_uid.clone(),
					});
				} else if let Some(copy) = self.newest_saved() {
					// verify_newest resolves immediately when there is no saved copy.
					push(Wait::CopyChecked {
						checkpoint: copy.key,
						digest: copy.digest.clone().unwrap_or_default(),
					});
				}
			}
			LayerState::Releasing if self.pod_quiet() => push(Wait::VolumeGone {
				task_generation,
				claim_uid: self.layer.claim_uid.clone(),
			}),
			LayerState::Releasing => {}
		}
		for copy in &self.checkpoints {
			let checkpoint = copy.key;
			match copy.state {
				CheckpointState::Saved | CheckpointState::Missing => {}
				CheckpointState::Pending | CheckpointState::Lost => {
					if copy.requested {
						push(match copy.request_generation {
							Some(sent) if sent != task_generation => Wait::StaleSnapshot {
								checkpoint,
								sent_generation: sent,
								answer_by: copy.retry_at,
							},
							sent => Wait::Snapshot {
								checkpoint,
								task_generation: sent.unwrap_or(task_generation),
								answer_by: copy.retry_at,
							},
						});
					} else if let Some(retry_at) = copy.retry_at {
						push(Wait::RetrySnapshot {
							checkpoint,
							task_generation,
							retry_at,
						});
					}
				}
			}
		}
		let target = self.storage.target;
		match self.storage.state {
			StorageState::Steady => {}
			StorageState::Short => push(Wait::GrowthWanted { target }),
			StorageState::Growing => push(Wait::VolumeResized {
				task_generation,
				target,
			}),
		}
		if self.storage.held && self.layer.has_volume {
			push(Wait::RecoveredSample {
				clear_at: self
					.storage
					.clear_since
					.map(|since| since + layer::HOLD_CLEARS_AFTER),
			});
		}
		waits
	}

	/// A normal running lease is active unless another obligation is pending.
	pub fn activity(&self) -> SlotActivity {
		let mut activity = SlotActivity::Quiet;
		for wait in self.wait_resolvers() {
			match wait {
				SlotWaitResolver::Pod(PodWaitResolver::RunningLease { stop_at: None, .. }) => {
					activity = SlotActivity::Active
				}
				other => return SlotActivity::Suspended(other),
			}
		}
		activity
	}
}

#[cfg(test)]
mod tests;
