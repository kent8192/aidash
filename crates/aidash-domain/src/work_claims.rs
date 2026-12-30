//! Work Claims: who works on one identified piece of a Task, and until when (ADR 0286).
//!
//! Exploring needs no claim: several Runs may announce the same open question and all report what
//! they find. A claim is for work with a stable identity, such as page 123 of one input version. It
//! ends by the clock alone, so a crashed holder needs no cleanup and no restart buys more time.
use crate::artifact::{Artifact, CompletedRange};
use crate::ids::{ClaimGeneration, ClaimId, RunId, TaskId, WorkspaceId};
use crate::task::{RunAuthority, TaskRun};
use crate::text::refusals;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How long a grant or a renewal lasts.
pub const CLAIM_INTERVAL: Duration = Duration::minutes(5);
/// How long one holder may keep a claim, with all of its renewals.
pub const CLAIM_HARD_CAP: Duration = Duration::minutes(30);

refusals! {
	/// Why a claim gives no right, or no more time.
	pub enum ClaimRefusal {
		NotHolder => (
			"claim_not_held", FailsAgain,
			"Another Run holds this Work Claim, or it was granted again since."
		),
		Expired => (
			"claim_expired", FailsAgain,
			"This Work Claim has run out. Only a new grant gives it back."
		),
		NoNewProgress => (
			"claim_no_new_progress", FailsAgain,
			"This progress has already extended the Work Claim. Only new progress on the claimed work extends it."
		),
		AtHardCap => (
			"claim_at_hard_cap", FailsAgain,
			"The Work Claim ends 30 minutes after its grant and cannot go on for longer. Units published as an Artifact before then stay available to whoever goes on."
		),
	}
}

/// What makes two pieces of work the same one. A description in a Message does not.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct ClaimedResource {
	pub task_id: TaskId,
	/// What it is, such as `page`.
	pub resource_kind: String,
	pub resource_key: String,
	/// Which version of the input. Other versions are other work.
	pub input_version: String,
}

impl ClaimedResource {
	pub fn new(
		task_id: TaskId,
		resource_kind: impl Into<String>,
		resource_key: impl Into<String>,
		input_version: impl Into<String>,
	) -> Result<Self> {
		let resource = Self {
			task_id,
			resource_kind: resource_kind.into(),
			resource_key: resource_key.into(),
			input_version: input_version.into(),
		};
		for part in [
			&resource.resource_kind,
			&resource.resource_key,
			&resource.input_version,
		] {
			if part.trim().is_empty() || part.len() > 512 || part.chars().any(char::is_control) {
				return Err(Error::Invalid(
					"exclusive work has a kind, a key and an input version of 1 to 512 bytes"
						.into(),
				));
			}
		}
		Ok(resource)
	}
}

/// The claim on one resource. There is one row for each, whoever holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkClaim {
	pub id: ClaimId,
	pub workspace_id: WorkspaceId,
	#[serde(flatten)]
	pub resource: ClaimedResource,
	pub holder_run_id: RunId,
	/// Raised by each grant.
	pub claim_generation: ClaimGeneration,
	pub initial_granted_at: DateTime<Utc>,
	/// Set by the grant and never moved.
	pub hard_cap_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
	pub released_at: Option<DateTime<Utc>>,
	/// Peers that asked while someone else held it, in order.
	pub waiting_run_ids: Vec<RunId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquisition {
	Granted(ClaimGeneration),
	/// The caller holds it already. Asking again gives no more time.
	Held(ClaimGeneration),
	/// Someone else has it, or a peer that waited has the first right to it.
	Waiting,
}

/// What the Board shows about a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
	Held {
		holder_run_id: RunId,
		expires_at: DateTime<Utc>,
		hard_cap_at: DateTime<Utc>,
	},
	/// Anyone may take it.
	Free,
}

impl WorkClaim {
	/// The first grant for `resource`.
	pub fn grant(
		id: ClaimId,
		resource: ClaimedResource,
		run: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Self> {
		run.admits_work_on(run.workspace_id, resource.task_id, authority, now)?;
		Ok(Self {
			id,
			workspace_id: run.workspace_id,
			resource,
			holder_run_id: run.id,
			claim_generation: ClaimGeneration::FIRST,
			initial_granted_at: now,
			hard_cap_at: now + CLAIM_HARD_CAP,
			expires_at: now + CLAIM_INTERVAL,
			released_at: None,
			waiting_run_ids: Vec::new(),
		})
	}

	/// Whether `run` works on the Task of the claimed work. A stale Worker, a Goal judge and a Run
	/// of another Task take, keep and give back nothing.
	fn admits(&self, run: &TaskRun, authority: &RunAuthority, now: DateTime<Utc>) -> Result<()> {
		Ok(run.admits_work_on(self.workspace_id, self.resource.task_id, authority, now)?)
	}

	pub fn is_live(&self, now: DateTime<Utc>) -> bool {
		self.released_at.is_none() && now < self.expires_at
	}

	pub fn state(&self, now: DateTime<Utc>) -> ClaimState {
		if self.is_live(now) {
			ClaimState::Held {
				holder_run_id: self.holder_run_id,
				expires_at: self.expires_at,
				hard_cap_at: self.hard_cap_at,
			}
		} else {
			ClaimState::Free
		}
	}

	/// Take the claim, or wait for it. An ended grant is free at once: no cleanup has to have run.
	///
	/// A peer that waited goes before the last holder. `is_at_work` says whether a waiting Run
	/// still wants or has a Slot: one that is gone or waits for a person holds nobody up.
	pub fn acquire(
		&mut self,
		run: &TaskRun,
		authority: &RunAuthority,
		is_at_work: impl Fn(RunId) -> bool,
		now: DateTime<Utc>,
	) -> Result<Acquisition> {
		self.admits(run, authority, now)?;
		let run = run.id;
		if self.is_live(now) {
			if self.holder_run_id == run {
				return Ok(Acquisition::Held(self.claim_generation));
			}
			self.wait(run);
			return Ok(Acquisition::Waiting);
		}
		let last_holder = self.holder_run_id;
		self.waiting_run_ids.retain(|&waiting| is_at_work(waiting));
		let waited = run != last_holder && self.waiting_run_ids.contains(&run);
		let is_preceded = self
			.waiting_run_ids
			.iter()
			.any(|&waiting| waiting != run && waiting != last_holder);
		if is_preceded && !waited {
			self.wait(run);
			return Ok(Acquisition::Waiting);
		}
		self.claim_generation = self.claim_generation.next()?;
		self.holder_run_id = run;
		self.initial_granted_at = now;
		self.hard_cap_at = now + CLAIM_HARD_CAP;
		self.expires_at = now + CLAIM_INTERVAL;
		self.released_at = None;
		self.waiting_run_ids.retain(|&waiting| waiting != run);
		Ok(Acquisition::Granted(self.claim_generation))
	}

	fn wait(&mut self, run: RunId) {
		if !self.waiting_run_ids.contains(&run) {
			self.waiting_run_ids.push(run);
		}
	}

	/// Whether a result about the claimed work may be committed. Whoever commits it checks the
	/// execution generation too ([`TaskRun::admits_work_on`]).
	pub fn authorizes(
		&self,
		run: RunId,
		generation: ClaimGeneration,
		now: DateTime<Utc>,
	) -> std::result::Result<(), ClaimRefusal> {
		if run != self.holder_run_id
			|| generation != self.claim_generation
			|| self.released_at.is_some()
		{
			return Err(ClaimRefusal::NotHolder);
		}
		if now >= self.expires_at {
			return Err(ClaimRefusal::Expired);
		}
		Ok(())
	}

	/// Extend the claim for progress that has not extended it before. `earned` holds every earlier
	/// renewal of this claim.
	pub fn renew(
		&mut self,
		(run, authority): (&TaskRun, &RunAuthority),
		generation: ClaimGeneration,
		progress: &Progress,
		earned: &[WorkClaimRenewal],
		now: DateTime<Utc>,
	) -> Result<WorkClaimRenewal> {
		self.admits(run, authority, now)?;
		self.authorizes(run.id, generation, now)?;
		if self.expires_at >= self.hard_cap_at {
			return Err(ClaimRefusal::AtHardCap.into());
		}
		if progress.claim != self.id
			|| progress.workspace != self.workspace_id
			|| progress.generation != generation
		{
			return Err(ClaimRefusal::NoNewProgress.into());
		}
		let fingerprint = progress.fingerprint();
		let earned = || earned.iter().filter(|r| r.claim_id == self.id);
		let is_behind = |renewal: &WorkClaimRenewal| {
			renewal.claim_generation == self.claim_generation
				&& progress.counted().zip(renewal.counted()).is_some_and(
					|((unit, through), (earned_unit, earned_through))| {
						unit == earned_unit && through <= earned_through
					},
				)
		};
		if earned().any(|r| r.progress_fingerprint == fingerprint || is_behind(r)) {
			return Err(ClaimRefusal::NoNewProgress.into());
		}
		self.expires_at = (now + CLAIM_INTERVAL).min(self.hard_cap_at);
		let counted = progress.counted();
		Ok(WorkClaimRenewal {
			claim_id: self.id,
			claim_generation: self.claim_generation,
			progress_fingerprint: fingerprint,
			counted_unit: counted.map(|(unit, _)| unit.to_owned()),
			counted_through: counted.map(|(_, through)| through),
			renewed_at: now,
			expires_at: self.expires_at,
		})
	}

	/// The work is done or given up: free for the next Run at once.
	pub fn release(
		&mut self,
		run: &TaskRun,
		authority: &RunAuthority,
		generation: ClaimGeneration,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admits(run, authority, now)?;
		self.authorizes(run.id, generation, now)?;
		self.released_at = Some(now);
		Ok(())
	}

	/// `run` ended: it holds nothing and waits for nothing any more.
	pub fn forget(&mut self, run: RunId, now: DateTime<Utc>) {
		self.waiting_run_ids.retain(|&waiting| waiting != run);
		if self.holder_run_id == run && self.is_live(now) {
			self.released_at = Some(now);
		}
	}
}

/// Progress the host observed on the claimed work. An Agent's word for it, a heartbeat or elapsed
/// time is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
	workspace: WorkspaceId,
	claim: ClaimId,
	generation: ClaimGeneration,
	observed: Observed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Observed {
	/// Content nobody had before, whatever name or version it was published under.
	Content {
		sha256: String,
	},
	Test {
		sha256: String,
	},
	Counted {
		unit: String,
		through: u64,
	},
}

impl Progress {
	fn record(claim: &WorkClaim, observed: Observed) -> Self {
		Self {
			workspace: claim.workspace_id,
			claim: claim.id,
			generation: claim.claim_generation,
			observed,
		}
	}
	/// The holder published an Artifact from the claimed input during this grant.
	pub fn from_artifact(claim: &WorkClaim, artifact: &Artifact) -> Option<Self> {
		let is_of_this_grant = artifact.workspace_id == claim.workspace_id
			&& artifact.task_id == claim.resource.task_id
			&& artifact.author_run_id == claim.holder_run_id
			&& artifact.input_version.as_deref() == Some(claim.resource.input_version.as_str())
			&& artifact.created_at >= claim.initial_granted_at
			&& claim.is_live(artifact.created_at);
		is_of_this_grant.then(|| {
			Self::record(
				claim,
				Observed::Content {
					sha256: format!(
						"sha256:{}",
						artifact
							.sha256
							.strip_prefix("sha256:")
							.unwrap_or(&artifact.sha256)
					),
				},
			)
		})
	}

	/// The host ran `command` for the holder and recorded this outcome of the tests. The same
	/// outcome of the same command is no new result.
	pub fn from_test(claim: &WorkClaim, command: &str, exit_code: i32, output: &[u8]) -> Self {
		let mut hasher = Sha256::new();
		hasher.update((command.len() as u64).to_be_bytes());
		hasher.update(command);
		hasher.update(exit_code.to_be_bytes());
		hasher.update(output);
		Self::record(
			claim,
			Observed::Test {
				sha256: format!("sha256:{:x}", hasher.finalize()),
			},
		)
	}

	/// The host counted the units a command has completed. Units that are already published for
	/// the same input are no progress of this holder.
	pub fn from_count(
		claim: &WorkClaim,
		unit: &str,
		through: u64,
		published: &[Artifact],
	) -> Result<Option<Self>> {
		let counted = CompletedRange::new(unit, through, through)?;
		let is_new = !published.iter().any(|a| {
			a.workspace_id == claim.workspace_id
				&& a.task_id == claim.resource.task_id
				&& a.input_version.as_ref() == Some(&claim.resource.input_version)
				&& a.completed_range.as_ref().is_some_and(|range| {
					range.unit() == counted.unit()
						&& (range.from()..=range.through()).contains(&through)
				})
		});
		Ok(is_new.then(|| {
			Self::record(
				claim,
				Observed::Counted {
					unit: unit.to_owned(),
					through,
				},
			)
		}))
	}

	fn counted(&self) -> Option<(&str, u64)> {
		match &self.observed {
			Observed::Counted { unit, through } => Some((unit, *through)),
			Observed::Content { .. } | Observed::Test { .. } => None,
		}
	}

	/// A count starts over with each holder, who continues from what was published. Content and
	/// test results are the same for everyone.
	fn fingerprint(&self) -> String {
		match &self.observed {
			Observed::Content { sha256 } => format!("artifact:{sha256}"),
			Observed::Test { sha256 } => format!("test:{sha256}"),
			Observed::Counted { unit, through } => {
				format!("count:{}:{unit}:{through}", self.generation)
			}
		}
	}
}

/// One renewal and the progress that earned it. A fingerprint earns one renewal of a claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkClaimRenewal {
	pub claim_id: ClaimId,
	pub claim_generation: ClaimGeneration,
	pub progress_fingerprint: String,
	pub counted_unit: Option<String>,
	pub counted_through: Option<u64>,
	pub renewed_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
}

impl WorkClaimRenewal {
	fn counted(&self) -> Option<(&str, u64)> {
		self.counted_unit.as_deref().zip(self.counted_through)
	}
}
