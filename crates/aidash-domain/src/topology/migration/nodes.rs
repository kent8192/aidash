//! Durable multi-Node readiness, commit/abort and re-read protocol for a
//! Topology Migration (ADR 0213).
//!
//! Only authenticated hosts may issue protocol steps; authorization, human
//! confirmation and cost boundaries are always established from local host
//! state, never from caller JSON.

pub mod resolver;

pub use resolver::{
	CoordinatorActivity, CoordinatorWaitResolver, ParticipantActivity, ParticipantWaitResolver,
};

use crate::nodes::NodeAddress;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn validate_migration_id(id: &str) -> Result<(), String> {
	if id.trim().is_empty() || id.contains('\0') || id.len() > 128 || id.trim() != id {
		return Err(
			"Use a nonempty migration id of at most 128 bytes without surrounding spaces.".into(),
		);
	}
	Ok(())
}

fn validate_nonempty(value: &str, field: &str) -> Result<(), String> {
	if value.trim().is_empty() || value.contains('\0') {
		return Err(format!("Supply a nonempty {field}."));
	}
	Ok(())
}

/// Work and constraints assigned to one participating Node for a migration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationNodeShare")]
#[serde(deny_unknown_fields)]
pub struct NodeShare {
	#[serde(default)]
	pub pieces: BTreeSet<String>,
	#[serde(default)]
	pub stop_tasks: BTreeSet<Uuid>,
	#[serde(default)]
	pub requires_confirmation: bool,
	#[serde(default)]
	pub estimated_cost_nanocredits: u64,
}

/// Readiness reported by an affected Node during preparation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationNodeReadiness")]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NodeReadiness {
	Pending,
	Ready {
		prepared_digest: String,
		prepared_at: DateTime<Utc>,
	},
	Refused {
		reason: String,
		refused_at: DateTime<Utc>,
	},
}

/// Single durable decision recorded by the requesting (coordinator) Node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CoordinatorDecision {
	Undecided,
	Committed {
		decided_at: DateTime<Utc>,
	},
	Aborted {
		reason: String,
		decided_at: DateTime<Utc>,
	},
}

/// Durable coordinator-side record of a multi-Node Topology Migration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorRecord {
	pub migration_id: String,
	pub coordinator: NodeAddress,
	pub from_revision: u64,
	pub plan_digest: String,
	pub shares: BTreeMap<NodeAddress, NodeShare>,
	pub readiness: BTreeMap<NodeAddress, NodeReadiness>,
	pub decision: CoordinatorDecision,
	pub final_checks_passed: bool,
	pub created_at: DateTime<Utc>,
}

/// Wire input to open multi-Node coordination on the requesting Node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationStart {
	pub migration_id: String,
	pub coordinator: NodeAddress,
	pub from_revision: u64,
	pub plan_digest: String,
	pub shares: BTreeMap<NodeAddress, NodeShare>,
}

/// Durable phase on a participating Node for one Topology Migration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationParticipantPhase")]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ParticipantPhase {
	Prepared {
		prepared_at: DateTime<Utc>,
	},
	Refused {
		reason: String,
		refused_at: DateTime<Utc>,
	},
	Committed {
		applied_at: DateTime<Utc>,
		local_stop_preserved: bool,
	},
	Aborted {
		reason: String,
		resumed_at: DateTime<Utc>,
	},
}

/// Durable participant-side record of a prepared or settled migration share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationParticipantRecord")]
pub struct ParticipantRecord {
	pub migration_id: String,
	#[schemars(with = "String")]
	pub coordinator: NodeAddress,
	#[schemars(with = "String")]
	pub participant: NodeAddress,
	pub plan_digest: String,
	pub paused_pieces: BTreeSet<String>,
	pub stop_tasks: BTreeSet<Uuid>,
	pub grant_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_id: Option<Uuid>,
	pub phase: ParticipantPhase,
}

/// Locked physical facts for a remote handoff. A missing root needs a
/// durable admission cancellation. No elapsed time can stand in for a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Execution {
	pub id: Uuid,
	pub phase: crate::RunPhase,
	pub control: crate::RunControl,
	pub control_source: crate::ControlSource,
	pub lease_owner: Option<Uuid>,
}
impl Execution {
	pub fn protected(&self) -> bool {
		self.control == crate::RunControl::Paused
			|| self.control_source == crate::ControlSource::DeploymentAdministrator
	}
}
pub fn handoff_ready(
	executions: &[Execution],
	admission: Uuid,
	cancelled: bool,
	pending_stop: bool,
) -> bool {
	!pending_stop
		&& (cancelled
			|| executions
				.iter()
				.any(|r| r.id == admission && r.phase.is_terminal()))
		&& executions.iter().all(|r| {
			!r.protected()
				&& r.lease_owner.is_none()
				&& (r.phase.is_terminal() || r.control == crate::RunControl::Cancelled)
		})
}

/// Host-verified local authority, consent, budget and stop state.
///
/// Intentionally does not implement `Deserialize`: governance checks may only
/// come from verified local host state, never from caller JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalGovernance {
	pub authorized: bool,
	pub confirmed: bool,
	pub within_cost_boundary: bool,
	pub locally_stopped_or_revoked: bool,
	pub work_settled: bool,
	pub premise_valid: bool,
}

/// Coordinator decision returned to an authenticated participant on re-read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationOutcome")]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
	Pending,
	Committed {
		decided_at: DateTime<Utc>,
	},
	Aborted {
		reason: String,
		decided_at: DateTime<Utc>,
	},
}

/// Authenticated coordinator-to-participant prepare request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationPrepareRequest")]
#[serde(deny_unknown_fields)]
pub struct PrepareRequest {
	pub migration_id: String,
	#[schemars(with = "String")]
	pub coordinator: NodeAddress,
	#[schemars(with = "String")]
	pub participant: NodeAddress,
	pub plan_digest: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub subnode: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub grant_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_id: Option<Uuid>,
	pub share: NodeShare,
}

/// Participant-to-coordinator readiness reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationPrepareResponse")]
#[serde(deny_unknown_fields)]
pub struct PrepareResponse {
	pub migration_id: String,
	#[schemars(with = "String")]
	pub participant: NodeAddress,
	pub plan_digest: String,
	pub readiness: NodeReadiness,
}

/// Authenticated participant-to-coordinator re-read request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationRereadRequest")]
#[serde(deny_unknown_fields)]
pub struct RereadRequest {
	pub migration_id: String,
	pub plan_digest: String,
}

/// Coordinator-to-participant re-read reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationRereadResponse")]
#[serde(deny_unknown_fields)]
pub struct RereadResponse {
	pub migration_id: String,
	pub plan_digest: String,
	pub outcome: Outcome,
}

/// Authenticated coordinator-to-participant decision delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TopologyMigrationApplyDecisionRequest")]
#[serde(deny_unknown_fields)]
pub struct ApplyDecisionRequest {
	pub migration_id: String,
	pub plan_digest: String,
	pub outcome: Outcome,
}

/// Durable journal events for multi-Node migration coordination and participation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
	CoordinationStarted(CoordinatorRecord),
	NodeReadinessRecorded {
		migration_id: String,
		node: NodeAddress,
		readiness: NodeReadiness,
	},
	DecisionRecorded {
		migration_id: String,
		decision: CoordinatorDecision,
		final_checks_passed: bool,
	},
	ParticipantRecorded(ParticipantRecord),
	ParticipantOutcomeApplied {
		migration_id: String,
		phase: ParticipantPhase,
	},
}

impl Event {
	/// The reasons that a Node or the Conductor gave.
	pub(crate) fn texts_mut(&mut self) -> Vec<&mut String> {
		fn readiness(readiness: &mut NodeReadiness) -> Option<&mut String> {
			match readiness {
				NodeReadiness::Refused { reason, .. } => Some(reason),
				NodeReadiness::Pending | NodeReadiness::Ready { .. } => None,
			}
		}
		fn decision(decision: &mut CoordinatorDecision) -> Option<&mut String> {
			match decision {
				CoordinatorDecision::Aborted { reason, .. } => Some(reason),
				CoordinatorDecision::Undecided | CoordinatorDecision::Committed { .. } => None,
			}
		}
		fn phase(phase: &mut ParticipantPhase) -> Option<&mut String> {
			match phase {
				ParticipantPhase::Refused { reason, .. }
				| ParticipantPhase::Aborted { reason, .. } => Some(reason),
				ParticipantPhase::Prepared { .. } | ParticipantPhase::Committed { .. } => None,
			}
		}
		match self {
			Self::CoordinationStarted(record) => record
				.readiness
				.values_mut()
				.filter_map(readiness)
				.chain(decision(&mut record.decision))
				.collect(),
			Self::NodeReadinessRecorded {
				readiness: state, ..
			} => readiness(state).into_iter().collect(),
			Self::DecisionRecorded {
				decision: state, ..
			} => decision(state).into_iter().collect(),
			Self::ParticipantRecorded(record) => phase(&mut record.phase).into_iter().collect(),
			Self::ParticipantOutcomeApplied { phase: state, .. } => {
				phase(state).into_iter().collect()
			}
		}
	}
}

/// Durable multi-Node migration state folded into the Subnode Journal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub coordinator: BTreeMap<String, CoordinatorRecord>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub participant: BTreeMap<String, ParticipantRecord>,
}

impl State {
	pub fn is_empty(&self) -> bool {
		self.coordinator.is_empty() && self.participant.is_empty()
	}

	pub fn apply(&mut self, event: &Event) -> Result<(), String> {
		match event {
			Event::CoordinationStarted(record) => {
				if let Some(existing) = self.coordinator.get(&record.migration_id) {
					if existing.plan_digest != record.plan_digest
						|| existing.coordinator != record.coordinator
						|| existing.from_revision != record.from_revision
						|| existing.shares != record.shares
					{
						return Err(format!(
							"Conflicting multi-Node coordination for migration {}.",
							record.migration_id
						));
					}
					return Ok(());
				}
				let validated = CoordinatorRecord::new(
					CoordinationStart {
						migration_id: record.migration_id.clone(),
						coordinator: record.coordinator.clone(),
						from_revision: record.from_revision,
						plan_digest: record.plan_digest.clone(),
						shares: record.shares.clone(),
					},
					record.created_at,
				)?;
				self.coordinator
					.insert(validated.migration_id.clone(), validated);
				Ok(())
			}
			Event::NodeReadinessRecorded {
				migration_id,
				node,
				readiness,
			} => {
				let record = self
					.coordinator
					.get_mut(migration_id)
					.ok_or_else(|| format!("Unknown multi-Node migration {migration_id}."))?;
				let digest = record.plan_digest.clone();
				record.record_readiness(node, &digest, readiness.clone())
			}
			Event::DecisionRecorded {
				migration_id,
				decision,
				final_checks_passed,
			} => {
				let record = self
					.coordinator
					.get_mut(migration_id)
					.ok_or_else(|| format!("Unknown multi-Node migration {migration_id}."))?;
				match decision {
					CoordinatorDecision::Undecided => {
						Err("Cannot persist an undecided final migration decision.".into())
					}
					CoordinatorDecision::Committed { decided_at } => {
						if !*final_checks_passed {
							return Err("Cannot commit when final checks failed.".into());
						}
						record.commit(true, *decided_at)
					}
					CoordinatorDecision::Aborted { reason, decided_at } => {
						record.abort(reason, *decided_at)
					}
				}
			}
			Event::ParticipantRecorded(record) => {
				if !matches!(
					record.phase,
					ParticipantPhase::Prepared { .. } | ParticipantPhase::Refused { .. }
				) {
					return Err("A participant must prepare or refuse before a decision.".into());
				}
				if let Some(existing) = self.participant.get(&record.migration_id) {
					if matches!(existing.phase, ParticipantPhase::Refused { .. })
						!= matches!(record.phase, ParticipantPhase::Refused { .. })
						|| existing.plan_digest != record.plan_digest
						|| existing.coordinator != record.coordinator
						|| existing.participant != record.participant
						|| existing.grant_id != record.grant_id
						|| existing.task_id != record.task_id
						|| existing.stop_tasks != record.stop_tasks
						|| existing.paused_pieces != record.paused_pieces
					{
						return Err(format!(
							"Conflicting participant preparation for migration {}.",
							record.migration_id
						));
					}
					return Ok(());
				}
				validate_migration_id(&record.migration_id)?;
				validate_nonempty(&record.plan_digest, "plan digest")?;
				self.participant
					.insert(record.migration_id.clone(), record.clone());
				Ok(())
			}
			Event::ParticipantOutcomeApplied {
				migration_id,
				phase,
			} => {
				let record = self
					.participant
					.get_mut(migration_id)
					.ok_or_else(|| format!("Unknown participant migration {migration_id}."))?;
				let coordinator = record.coordinator.clone();
				match phase {
					ParticipantPhase::Prepared { .. } | ParticipantPhase::Refused { .. } => {
						Err("Outcome application cannot return to preparation.".into())
					}
					ParticipantPhase::Committed {
						applied_at,
						local_stop_preserved,
					} => record
						.apply_outcome(
							&coordinator,
							&Outcome::Committed {
								decided_at: *applied_at,
							},
							*local_stop_preserved,
							*applied_at,
						)
						.map(|_| ()),
					ParticipantPhase::Aborted { reason, resumed_at } => record
						.apply_outcome(
							&coordinator,
							&Outcome::Aborted {
								reason: reason.clone(),
								decided_at: *resumed_at,
							},
							false,
							*resumed_at,
						)
						.map(|_| ()),
				}
			}
		}
	}
}

impl CoordinatorRecord {
	pub fn new(start: CoordinationStart, now: DateTime<Utc>) -> Result<Self, String> {
		validate_migration_id(&start.migration_id)?;
		validate_nonempty(&start.plan_digest, "plan digest")?;
		if start.shares.is_empty() {
			return Err("A multi-Node migration requires at least one participating Node.".into());
		}
		if start.shares.contains_key(&start.coordinator) {
			return Err("Coordinator Node cannot also appear as a remote participant.".into());
		}
		let readiness = start
			.shares
			.keys()
			.cloned()
			.map(|node| (node, NodeReadiness::Pending))
			.collect();
		Ok(Self {
			migration_id: start.migration_id,
			coordinator: start.coordinator,
			from_revision: start.from_revision,
			plan_digest: start.plan_digest,
			shares: start.shares,
			readiness,
			decision: CoordinatorDecision::Undecided,
			final_checks_passed: false,
			created_at: now,
		})
	}

	/// Record a readiness reply from an authenticated participant Node.
	/// A refusal forces an abort; a committed migration cannot be reopened.
	pub fn record_readiness(
		&mut self,
		from: &NodeAddress,
		plan_digest: &str,
		readiness: NodeReadiness,
	) -> Result<(), String> {
		if !self.shares.contains_key(from) {
			return Err(format!(
				"Node {from} is not part of migration {}.",
				self.migration_id
			));
		}
		if plan_digest != self.plan_digest {
			return Err("Plan digest mismatch for migration readiness.".into());
		}
		match (&self.decision, &readiness) {
			(
				CoordinatorDecision::Committed { .. },
				NodeReadiness::Ready {
					prepared_digest, ..
				},
			) if prepared_digest == &self.plan_digest => {
				return Ok(());
			}
			(CoordinatorDecision::Committed { .. }, _) => {
				return Err("Cannot change readiness after the migration committed.".into());
			}
			(CoordinatorDecision::Aborted { .. }, NodeReadiness::Ready { .. }) => {
				return Err("Migration already aborted; a ready reply cannot reopen it.".into());
			}
			(CoordinatorDecision::Aborted { .. }, NodeReadiness::Refused { .. }) => {
				return Ok(());
			}
			(_, NodeReadiness::Pending) => {
				return Err("Cannot downgrade readiness back to pending.".into());
			}
			(
				CoordinatorDecision::Undecided,
				NodeReadiness::Ready {
					prepared_digest, ..
				},
			) => {
				if prepared_digest != &self.plan_digest {
					return Err("Prepared digest does not match the coordinated plan.".into());
				}
				if let Some(NodeReadiness::Ready {
					prepared_digest: existing_digest,
					..
				}) = self.readiness.get(from)
					&& existing_digest == prepared_digest
				{
					return Ok(());
				}
				self.readiness.insert(from.clone(), readiness);
			}
			(CoordinatorDecision::Undecided, NodeReadiness::Refused { reason, refused_at }) => {
				if matches!(self.readiness.get(from), Some(NodeReadiness::Ready { .. })) {
					return Err("Participant already reported ready for this migration.".into());
				}
				validate_nonempty(reason, "refusal reason")?;
				self.readiness.insert(from.clone(), readiness.clone());
				self.decision = CoordinatorDecision::Aborted {
					reason: reason.clone(),
					decided_at: *refused_at,
				};
			}
		}
		Ok(())
	}

	/// Every affected Node must be Ready with matching digest. A majority is insufficient.
	pub fn all_ready(&self) -> bool {
		!self.shares.is_empty()
			&& self.shares.keys().all(|node| {
				matches!(
					self.readiness.get(node),
					Some(NodeReadiness::Ready { prepared_digest, .. }) if prepared_digest == &self.plan_digest
				)
			})
	}

	/// Record a single durable commit decision once every Node is ready and final checks pass.
	pub fn commit(&mut self, final_checks_passed: bool, now: DateTime<Utc>) -> Result<(), String> {
		match &self.decision {
			CoordinatorDecision::Committed { .. } => return Ok(()),
			CoordinatorDecision::Aborted { reason, .. } => {
				return Err(format!(
					"Migration {} already aborted: {reason}",
					self.migration_id
				));
			}
			CoordinatorDecision::Undecided => {}
		}
		if !self.all_ready() {
			return Err("Every affected Node must be ready before commit.".into());
		}
		if !final_checks_passed {
			self.final_checks_passed = false;
			self.decision = CoordinatorDecision::Aborted {
				reason: "Final pre-commit checks failed.".into(),
				decided_at: now,
			};
			return Err("Final pre-commit checks failed; migration aborted.".into());
		}
		self.final_checks_passed = true;
		self.decision = CoordinatorDecision::Committed { decided_at: now };
		Ok(())
	}

	/// Explicitly abort an undecided migration. Cannot overturn a commit.
	pub fn abort(&mut self, reason: &str, now: DateTime<Utc>) -> Result<(), String> {
		validate_nonempty(reason, "abort reason")?;
		match &self.decision {
			CoordinatorDecision::Committed { .. } => {
				Err("Cannot abort an already committed migration.".into())
			}
			CoordinatorDecision::Aborted { .. } => Ok(()),
			CoordinatorDecision::Undecided => {
				self.final_checks_passed = false;
				self.decision = CoordinatorDecision::Aborted {
					reason: reason.trim().to_owned(),
					decided_at: now,
				};
				Ok(())
			}
		}
	}

	/// Authenticated re-read for an affected participant Node.
	/// Never infers abort while undecided.
	pub fn reread(&self, caller: &NodeAddress, plan_digest: &str) -> Result<Outcome, String> {
		if !self.shares.contains_key(caller) {
			return Err(format!(
				"Host {caller} is not a participant of migration {}.",
				self.migration_id
			));
		}
		if plan_digest != self.plan_digest {
			return Err("Plan digest mismatch on migration re-read.".into());
		}
		Ok(match &self.decision {
			CoordinatorDecision::Undecided => Outcome::Pending,
			CoordinatorDecision::Committed { decided_at } => Outcome::Committed {
				decided_at: *decided_at,
			},
			CoordinatorDecision::Aborted { reason, decided_at } => Outcome::Aborted {
				reason: reason.clone(),
				decided_at: *decided_at,
			},
		})
	}
}

impl ParticipantRecord {
	/// Evaluate local authority, consent, cost and stop rules on a participating Node.
	///
	/// On success, records `Prepared` with conflicting work paused until the
	/// coordinator's durable decision is retrieved. On refusal, records `Refused`
	/// and returns the refusal without pausing work for a commit.
	pub fn prepare(
		existing: Option<&Self>,
		authenticated_sender: &NodeAddress,
		req: &PrepareRequest,
		governance: LocalGovernance,
		now: DateTime<Utc>,
	) -> Result<(Self, NodeReadiness), String> {
		validate_migration_id(&req.migration_id)?;
		validate_nonempty(&req.plan_digest, "plan digest")?;
		if authenticated_sender != &req.coordinator || req.coordinator == req.participant {
			return Err("Authenticated host does not match migration coordinator.".into());
		}
		if let Some(prior) = existing {
			if prior.migration_id != req.migration_id
				|| prior.plan_digest != req.plan_digest
				|| prior.coordinator != req.coordinator
				|| prior.participant != req.participant
				|| prior.grant_id != req.grant_id
				|| prior.task_id != req.task_id
				|| prior.stop_tasks != req.share.stop_tasks
				|| (matches!(prior.phase, ParticipantPhase::Prepared { .. })
					&& prior.paused_pieces != req.share.pieces)
			{
				return Err("Conflicting migration preparation for the same migration id.".into());
			}
			let readiness = match &prior.phase {
				ParticipantPhase::Prepared { prepared_at } => NodeReadiness::Ready {
					prepared_digest: prior.plan_digest.clone(),
					prepared_at: *prepared_at,
				},
				ParticipantPhase::Refused { reason, refused_at } => NodeReadiness::Refused {
					reason: reason.clone(),
					refused_at: *refused_at,
				},
				ParticipantPhase::Committed { applied_at, .. } => NodeReadiness::Ready {
					prepared_digest: prior.plan_digest.clone(),
					prepared_at: *applied_at,
				},
				ParticipantPhase::Aborted { reason, resumed_at } => NodeReadiness::Refused {
					reason: reason.clone(),
					refused_at: *resumed_at,
				},
			};
			return Ok((prior.clone(), readiness));
		}

		let refusal = if !governance.authorized {
			Some("Host is not authorized on this Node.")
		} else if governance.locally_stopped_or_revoked {
			Some("A local stop or grant revocation is active on this Node.")
		} else if req.share.requires_confirmation && !governance.confirmed {
			Some("Required human confirmation is missing on this Node.")
		} else if !governance.within_cost_boundary {
			Some("Local cost or Budget boundary exceeded.")
		} else if !governance.premise_valid {
			Some("Migration premise no longer matches local work.")
		} else if !governance.work_settled {
			Some("Affected operations on this Node have not settled.")
		} else {
			None
		};

		if let Some(reason) = refusal {
			let record = Self {
				migration_id: req.migration_id.clone(),
				coordinator: req.coordinator.clone(),
				participant: req.participant.clone(),
				plan_digest: req.plan_digest.clone(),
				paused_pieces: BTreeSet::new(),
				stop_tasks: req.share.stop_tasks.clone(),
				grant_id: req.grant_id,
				task_id: req.task_id,
				phase: ParticipantPhase::Refused {
					reason: reason.into(),
					refused_at: now,
				},
			};
			let readiness = NodeReadiness::Refused {
				reason: reason.into(),
				refused_at: now,
			};
			return Ok((record, readiness));
		}

		let record = Self {
			migration_id: req.migration_id.clone(),
			coordinator: req.coordinator.clone(),
			participant: req.participant.clone(),
			plan_digest: req.plan_digest.clone(),
			paused_pieces: req.share.pieces.clone(),
			stop_tasks: req.share.stop_tasks.clone(),
			grant_id: req.grant_id,
			task_id: req.task_id,
			phase: ParticipantPhase::Prepared { prepared_at: now },
		};
		let readiness = NodeReadiness::Ready {
			prepared_digest: req.plan_digest.clone(),
			prepared_at: now,
		};
		Ok((record, readiness))
	}

	/// Whether a conflicting piece must stay paused on this Node.
	pub fn is_piece_paused(&self, piece_id: &str) -> bool {
		self.paused_pieces.contains(piece_id)
			&& matches!(
				self.phase,
				ParticipantPhase::Prepared { .. }
					| ParticipantPhase::Committed {
						local_stop_preserved: true,
						..
					}
			)
	}

	/// Prepared work cannot unilaterally resume on timeout or transport loss.
	pub fn can_resume_unilaterally(&self) -> bool {
		matches!(self.phase, ParticipantPhase::Aborted { .. })
	}

	/// A commit never overrides a local stop or revocation.
	pub fn can_execute_committed_work(&self, current_local_stopped_or_revoked: bool) -> bool {
		matches!(
			self.phase,
			ParticipantPhase::Committed {
				local_stop_preserved: false,
				..
			}
		) && !current_local_stopped_or_revoked
	}

	/// Apply the Coordinator's authenticated decision.
	///
	/// `Outcome::Pending` leaves `Prepared` unchanged (cannot infer abort).
	/// Returns `Ok(true)` if the phase transitioned, `Ok(false)` if unchanged/idempotent.
	pub fn apply_outcome(
		&mut self,
		authenticated_sender: &NodeAddress,
		outcome: &Outcome,
		local_stopped_or_revoked: bool,
		now: DateTime<Utc>,
	) -> Result<bool, String> {
		if authenticated_sender != &self.coordinator {
			return Err(
				"Only the authenticated coordinator Node can supply the migration decision.".into(),
			);
		}
		match (&mut self.phase, outcome) {
			(_, Outcome::Pending) => Ok(false),
			(ParticipantPhase::Prepared { .. }, Outcome::Committed { .. }) => {
				self.phase = ParticipantPhase::Committed {
					applied_at: now,
					local_stop_preserved: local_stopped_or_revoked,
				};
				Ok(true)
			}
			(ParticipantPhase::Prepared { .. }, Outcome::Aborted { reason, .. }) => {
				self.phase = ParticipantPhase::Aborted {
					reason: reason.clone(),
					resumed_at: now,
				};
				Ok(true)
			}
			(
				ParticipantPhase::Committed {
					local_stop_preserved,
					..
				},
				Outcome::Committed { .. },
			) => {
				if local_stopped_or_revoked && !*local_stop_preserved {
					*local_stop_preserved = true;
					return Ok(true);
				}
				Ok(false)
			}
			(ParticipantPhase::Aborted { .. }, Outcome::Aborted { .. })
			| (ParticipantPhase::Refused { .. }, Outcome::Aborted { .. }) => Ok(false),
			(ParticipantPhase::Committed { .. }, Outcome::Aborted { .. }) => {
				Err("Conflicting abort after commit on participant Node.".into())
			}
			(ParticipantPhase::Aborted { .. }, Outcome::Committed { .. }) => {
				Err("Conflicting commit after abort on participant Node.".into())
			}
			(ParticipantPhase::Refused { .. }, Outcome::Committed { .. }) => {
				Err("Participant refused preparation and cannot accept a commit.".into())
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	pub(super) fn node(name: &str) -> NodeAddress {
		NodeAddress::derived("aidash://test", name)
	}

	fn now() -> DateTime<Utc> {
		Utc::now()
	}

	fn share(piece: &str) -> NodeShare {
		NodeShare {
			pieces: BTreeSet::from([piece.to_owned()]),
			stop_tasks: BTreeSet::new(),
			requires_confirmation: false,
			estimated_cost_nanocredits: 100,
		}
	}

	pub(super) fn allowed() -> LocalGovernance {
		LocalGovernance {
			authorized: true,
			confirmed: true,
			within_cost_boundary: true,
			locally_stopped_or_revoked: false,
			work_settled: true,
			premise_valid: true,
		}
	}

	pub(super) fn three_node_start() -> CoordinationStart {
		CoordinationStart {
			migration_id: "mig-1".into(),
			coordinator: node("coord"),
			from_revision: 1,
			plan_digest: "digest-1".into(),
			shares: BTreeMap::from([
				(node("n1"), share("p1")),
				(node("n2"), share("p2")),
				(node("n3"), share("p3")),
			]),
		}
	}

	#[test]
	fn majority_insufficient_cannot_commit() {
		let t = now();
		let mut coord = CoordinatorRecord::new(three_node_start(), t).unwrap();
		coord
			.record_readiness(
				&node("n1"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		coord
			.record_readiness(
				&node("n2"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		assert!(!coord.all_ready());
		assert!(coord.commit(true, t).is_err());
		assert_eq!(coord.decision, CoordinatorDecision::Undecided);

		coord
			.record_readiness(
				&node("n3"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		assert!(coord.all_ready());
		coord.commit(true, t).unwrap();
		assert!(matches!(
			coord.decision,
			CoordinatorDecision::Committed { .. }
		));
	}

	#[test]
	fn reject_forces_abort_and_blocks_later_commit() {
		let t = now();
		let mut coord = CoordinatorRecord::new(three_node_start(), t).unwrap();
		coord
			.record_readiness(
				&node("n1"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		let req = PrepareRequest {
			migration_id: "mig-1".into(),
			coordinator: node("coord"),
			participant: node("n2"),
			plan_digest: "digest-1".into(),
			subnode: None,
			grant_id: None,
			task_id: None,
			share: NodeShare {
				requires_confirmation: true,
				..share("p2")
			},
		};
		let (part, readiness) = ParticipantRecord::prepare(
			None,
			&node("coord"),
			&req,
			LocalGovernance {
				confirmed: false,
				..allowed()
			},
			t,
		)
		.unwrap();
		assert!(matches!(part.phase, ParticipantPhase::Refused { .. }));
		assert!(!part.is_piece_paused("p2"));

		coord
			.record_readiness(&node("n2"), "digest-1", readiness)
			.unwrap();
		assert!(matches!(
			coord.decision,
			CoordinatorDecision::Aborted { .. }
		));
		assert!(
			coord
				.record_readiness(
					&node("n3"),
					"digest-1",
					NodeReadiness::Ready {
						prepared_digest: "digest-1".into(),
						prepared_at: t,
					},
				)
				.is_err()
		);
		assert!(coord.commit(true, t).is_err());
		assert!(matches!(
			coord.reread(&node("n1"), "digest-1").unwrap(),
			Outcome::Aborted { .. }
		));
	}

	#[test]
	fn restart_preserves_prepared_pause_and_recovers_via_reread() {
		let t = now();
		let mut coord_state = State::default();
		let mut coord = CoordinatorRecord::new(
			CoordinationStart {
				migration_id: "mig-restart".into(),
				coordinator: node("coord"),
				from_revision: 2,
				plan_digest: "digest-r".into(),
				shares: BTreeMap::from([(node("n1"), share("p1"))]),
			},
			t,
		)
		.unwrap();
		let req = PrepareRequest {
			migration_id: "mig-restart".into(),
			coordinator: node("coord"),
			participant: node("n1"),
			plan_digest: "digest-r".into(),
			subnode: None,
			grant_id: None,
			task_id: None,
			share: share("p1"),
		};
		let (part, readiness) =
			ParticipantRecord::prepare(None, &node("coord"), &req, allowed(), t).unwrap();
		coord
			.record_readiness(&node("n1"), "digest-r", readiness)
			.unwrap();
		coord.commit(true, t).unwrap();
		coord_state
			.coordinator
			.insert(coord.migration_id.clone(), coord);

		let mut part_state = State::default();
		part_state
			.participant
			.insert(part.migration_id.clone(), part);

		// Simulate process restart via durable serialization round-trip.
		let coord_restarted: State =
			serde_json::from_str(&serde_json::to_string(&coord_state).unwrap()).unwrap();
		let mut part_restarted: State =
			serde_json::from_str(&serde_json::to_string(&part_state).unwrap()).unwrap();

		let restored = part_restarted.participant.get_mut("mig-restart").unwrap();
		assert!(restored.is_piece_paused("p1"));
		assert!(!restored.can_resume_unilaterally());

		let outcome = coord_restarted
			.coordinator
			.get("mig-restart")
			.unwrap()
			.reread(&node("n1"), "digest-r")
			.unwrap();
		assert!(matches!(outcome, Outcome::Committed { .. }));
		assert!(
			restored
				.apply_outcome(&node("coord"), &outcome, false, t)
				.unwrap()
		);
		assert!(restored.can_execute_committed_work(false));
		assert!(!restored.is_piece_paused("p1"));
		// Idempotent replay of the same outcome makes no second transition.
		assert!(
			!restored
				.apply_outcome(&node("coord"), &outcome, false, t)
				.unwrap()
		);
	}

	#[test]
	fn cannot_infer_abort_when_pending_or_after_timeout() {
		let t = now();
		let coord = CoordinatorRecord::new(three_node_start(), t).unwrap();
		let req = PrepareRequest {
			migration_id: "mig-1".into(),
			coordinator: node("coord"),
			participant: node("n1"),
			plan_digest: "digest-1".into(),
			subnode: None,
			grant_id: None,
			task_id: None,
			share: share("p1"),
		};
		let (mut part, _) =
			ParticipantRecord::prepare(None, &node("coord"), &req, allowed(), t).unwrap();

		// Even much later while coordinator is still Undecided, re-read returns Pending.
		let later = t + chrono::Duration::hours(24);
		let outcome = coord.reread(&node("n1"), "digest-1").unwrap();
		assert_eq!(outcome, Outcome::Pending);
		assert!(
			!part
				.apply_outcome(&node("coord"), &outcome, false, later)
				.unwrap()
		);
		assert!(matches!(part.phase, ParticipantPhase::Prepared { .. }));
		assert!(part.is_piece_paused("p1"));
		assert!(!part.can_resume_unilaterally());
	}

	#[test]
	fn no_unilateral_resume_and_commit_never_overrides_local_stop() {
		let t = now();
		let req = PrepareRequest {
			migration_id: "mig-stop".into(),
			coordinator: node("coord"),
			participant: node("n1"),
			plan_digest: "digest-s".into(),
			subnode: None,
			grant_id: None,
			task_id: None,
			share: share("p1"),
		};
		let (mut part, _) =
			ParticipantRecord::prepare(None, &node("coord"), &req, allowed(), t).unwrap();
		assert!(!part.can_resume_unilaterally());
		assert!(!part.can_execute_committed_work(false));

		// Unauthenticated or wrong sender cannot deliver commit or abort.
		assert!(
			part.apply_outcome(
				&node("impostor"),
				&Outcome::Aborted {
					reason: "fake".into(),
					decided_at: t
				},
				false,
				t
			)
			.is_err()
		);
		assert!(matches!(part.phase, ParticipantPhase::Prepared { .. }));

		// Even when coordinator commits, an active local stop/revocation stays enforced.
		assert!(
			part.apply_outcome(
				&node("coord"),
				&Outcome::Committed { decided_at: t },
				true,
				t
			)
			.unwrap()
		);
		assert!(!part.can_execute_committed_work(false));
		assert!(part.is_piece_paused("p1"));
		// A replay without the stop cannot unstick it, and a terminal phase
		// cannot be smuggled into a new journal as a preparation.
		assert!(
			!part
				.apply_outcome(
					&node("coord"),
					&Outcome::Committed { decided_at: t },
					false,
					t
				)
				.unwrap()
		);
		assert!(!part.can_execute_committed_work(false));
		assert!(
			State::default()
				.apply(&Event::ParticipantRecorded(part))
				.is_err()
		);
	}

	#[test]
	fn rejects_conflicting_plan_digest_and_enforces_cost_boundary() {
		let t = now();
		let mut state = State::default();
		let coord = CoordinatorRecord::new(three_node_start(), t).unwrap();
		state.apply(&Event::CoordinationStarted(coord)).unwrap();

		let conflicting = CoordinatorRecord::new(
			CoordinationStart {
				plan_digest: "different-digest".into(),
				..three_node_start()
			},
			t,
		)
		.unwrap();
		assert!(
			state
				.apply(&Event::CoordinationStarted(conflicting))
				.is_err()
		);

		let req = PrepareRequest {
			migration_id: "mig-1".into(),
			coordinator: node("coord"),
			participant: node("n3"),
			plan_digest: "digest-1".into(),
			subnode: None,
			grant_id: None,
			task_id: None,
			share: share("p3"),
		};
		let (part, readiness) = ParticipantRecord::prepare(
			None,
			&node("coord"),
			&req,
			LocalGovernance {
				within_cost_boundary: false,
				..allowed()
			},
			t,
		)
		.unwrap();
		assert!(matches!(part.phase, ParticipantPhase::Refused { .. }));
		assert!(matches!(readiness, NodeReadiness::Refused { .. }));
	}

	#[test]
	fn rejects_conflicting_grant_or_task_replay_and_ready_to_refused_flip() {
		let t = now();
		let grant_a = Uuid::new_v4();
		let grant_b = Uuid::new_v4();
		let task_a = Uuid::new_v4();
		let mut s = share("p1");
		s.stop_tasks.insert(task_a);
		let req = PrepareRequest {
			migration_id: "mig-replay".into(),
			coordinator: node("coord"),
			participant: node("n1"),
			plan_digest: "digest-1".into(),
			subnode: None,
			grant_id: Some(grant_a),
			task_id: Some(task_a),
			share: s.clone(),
		};
		let (part, _) =
			ParticipantRecord::prepare(None, &node("coord"), &req, allowed(), t).unwrap();
		// Replaying with a different grant_id or different stop_tasks fails closed.
		let mut other_grant = req.clone();
		other_grant.grant_id = Some(grant_b);
		assert!(
			ParticipantRecord::prepare(Some(&part), &node("coord"), &other_grant, allowed(), t)
				.is_err()
		);

		let mut coord = CoordinatorRecord::new(three_node_start(), t).unwrap();
		coord
			.record_readiness(
				&node("n1"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		// Ready -> Ready with same digest is idempotent; Ready -> Refused is rejected.
		coord
			.record_readiness(
				&node("n1"),
				"digest-1",
				NodeReadiness::Ready {
					prepared_digest: "digest-1".into(),
					prepared_at: t,
				},
			)
			.unwrap();
		assert!(
			coord
				.record_readiness(
					&node("n1"),
					"digest-1",
					NodeReadiness::Refused {
						reason: "late refusal".into(),
						refused_at: t,
					},
				)
				.is_err()
		);
	}
}

#[test]
fn handoff_requires_stop_and_drain_even_after_admission_cancellation() {
	use crate::{ControlSource, RunControl, RunPhase};
	let id = Uuid::nil();
	let mut row = Execution {
		id,
		phase: RunPhase::Ready,
		control: RunControl::Cancelled,
		control_source: ControlSource::System,
		lease_owner: None,
	};
	assert!(handoff_ready(&[row], id, true, false));
	assert!(!handoff_ready(&[row], id, false, false));
	assert!(!handoff_ready(&[row], id, true, true));
	row.lease_owner = Some(id);
	assert!(!handoff_ready(&[row], id, true, false));
	row.lease_owner = None;
	row.phase = RunPhase::Completed;
	for source in [
		ControlSource::Tenant,
		ControlSource::DeploymentAdministrator,
	] {
		row.control = RunControl::Paused;
		row.control_source = source;
		assert!(!handoff_ready(&[row], id, true, false));
	}
}
