//! Pure domain state machine for Work Queues, congestion-driven dynamic scaling,
//! the Breaker Hold, per-item Item Output Folders, and ACP External Agent
//! concurrency and Shared Outage contracts (ADR 0193, ADR 0244).
pub mod delivery;
pub mod execution;
pub mod follow_up;
mod outlook;
mod pilot;
pub mod resolver;

pub use outlook::QueueOutlook;
pub use pilot::PilotOccasion;
pub use resolver::{
	ItemActivity, ItemWaitResolver, ParticipantActivity, ParticipantWaitResolver,
	QueueAdmissionWait,
};

use super::{QueueItemInput, QueueItemSpec};
pub use crate::external_agent::{AcpProfileMode, ProfileHoldKind, ProfileHoldResolution};
use crate::settlement::{
	DispatchRole, GateRefusal, PilotExit, PilotGate, PilotGateEvent, PilotGateInput, PilotGateView,
	QueueAdmissionDecision, QueueConditions, QueueId,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default initial concurrency for slow-start dynamic scaling.
pub const DEFAULT_INITIAL_CONCURRENCY: u32 = 4;
/// Default consecutive initial-failure threshold before a queue enters a Breaker Hold.
pub const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
/// Default consecutive system-Intervention threshold before holding new dispatches (ADR 0227 §6).
///
/// Distinct from [`DEFAULT_CIRCUIT_BREAKER_THRESHOLD`]: an Intervention hold pauses
/// dispatches without cancelling pending items, and ignores logical failures and
/// protected human, safety, or budget stops.
pub const DEFAULT_INTERVENTION_HOLD_THRESHOLD: u32 = 3;
/// How many Breaker Holds the Conductor may resume. The next one waits for a
/// person (#1849).
pub const CONDUCTOR_BREAKER_RESUMES: u32 = 2;

/// Validate a Work Queue name (`^[a-z][a-z0-9_-]{0,63}$`).
pub fn valid_queue_name(name: &str) -> bool {
	let bytes = name.as_bytes();
	!bytes.is_empty()
		&& bytes.len() <= 64
		&& bytes[0].is_ascii_lowercase()
		&& bytes
			.iter()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Validate an item ID that is safe as one Item Output Folder name.
pub fn valid_item_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= 128
		&& id != "."
		&& id != ".."
		&& !id.contains('/')
		&& !id.contains('\\')
		&& !id.contains('\0')
		&& id
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Normalize shorthand string or structured item input into a full Task item spec.
pub fn normalize_item(input: &QueueItemInput, index: usize) -> QueueItemSpec {
	match input {
		QueueItemInput::Structured(spec) => spec.clone(),
		QueueItemInput::Shorthand(value) => {
			let sanitized: String = value
				.chars()
				.map(|c| {
					if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
						c
					} else {
						'-'
					}
				})
				.take(64)
				.collect();
			let trimmed = sanitized.trim_matches(['-', '.']);
			let item_id = if !trimmed.is_empty() && valid_item_id(trimmed) {
				format!("{:04}-{trimmed}", index + 1)
			} else {
				format!("item-{:04}", index + 1)
			};
			QueueItemSpec {
				item_id,
				instruction: format!("Process input: {value}"),
				inputs: vec![super::QueueItemInputValue::Text(value.clone())],
				completion_criteria: None,
				evidence_requirements: vec![],
			}
		}
	}
}

/// Why a congestion signal reached the scaler (ADR 0193, #1403).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CongestionKind {
	/// A provider answered 429 / 503 / overloaded, optionally with Retry-After.
	Throttle,
	/// The Deployment had no Pod capacity left and the item had to wait.
	CapacityWait,
	/// Scheduling the item took abnormally long.
	SchedulingDelay,
}

/// One congestion observation of an evaluation pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Congestion {
	pub kind: CongestionKind,
	/// When the provider said to retry (`Retry-After`), if it did.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retry_after_until: Option<DateTime<Utc>>,
}

/// What one evaluation pass observed about a queue (decisions 1-5, #1403).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScalingSignals {
	/// Responses (finished Runs) seen since the previous pass.
	pub responses: u32,
	pub congestion: Option<Congestion>,
	/// The window was full: every allowed slot was running during the pass.
	pub window_full: bool,
}

/// The outcome of one scaler evaluation, for metrics and logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalingChange {
	Increased {
		from: u32,
		to: u32,
		slow_start: bool,
	},
	Decreased {
		from: u32,
		to: u32,
		kind: CongestionKind,
	},
	Unchanged,
}

/// Seconds a halving blocks the next halving (one decrease per round trip).
pub const DECREASE_HOLDOFF_SECS: i64 = 30;
/// Seconds after which a quiet round counts as complete without enough responses.
pub const QUIET_ROUND_SECS: i64 = 60;

/// Whether the queue may start new items on this pass (decisions 9 and 12).
///
/// A Soft Limit never appears here: it does not affect a queue (ADR 0143).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchAdmission {
	/// A Hard Limit refused the Budget.
	pub budget_refused: bool,
	/// The Deployment is out of capacity; do not start more items.
	pub capacity_waiting: bool,
	pub now: DateTime<Utc>,
}

/// The person-owned protective ceiling of one Work Queue (ADR 0193).
///
/// A person sets it per (Thread, queue) through the queue limit control. The
/// Conductor never chooses or changes it, and the Topology document never
/// carries it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueLimit {
	pub max_concurrency: u32,
	#[schemars(length(min = 1, max = 500))]
	pub why_limit: String,
}

/// Characters a limit's reason may use (ADR 0146).
pub const MAX_LIMIT_REASON: usize = 500;

impl QueueLimit {
	/// The rule the person-facing control and the endpoint both apply.
	pub fn validate(&self) -> Result<(), String> {
		if self.max_concurrency < 1 {
			return Err("max_concurrency must be at least 1.".into());
		}
		if self.why_limit.trim().is_empty() || self.why_limit.chars().count() > MAX_LIMIT_REASON {
			return Err(
				"State which external resource the limit protects in why_limit, in 1 to 500 characters (ADR 0146)."
					.into(),
			);
		}
		Ok(())
	}
}

/// Slow-start + AIMD concurrency controller fed by evaluation passes
/// (ADR 0193, #1403). Item outcomes never touch it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AimdScaler {
	pub current_limit: u32,
	/// `None` until the first congestion: slow start is unbounded.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ssthresh: Option<u32>,
	#[serde(default)]
	pub responses_in_round: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub round_started_at: Option<DateTime<Utc>>,
	/// No second halving before this instant.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decrease_holdoff_until: Option<DateTime<Utc>>,
	/// No new item starts before this instant (provider Retry-After).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub dispatch_hold_until: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_concurrency: Option<u32>,
}

impl Default for AimdScaler {
	fn default() -> Self {
		Self::from_limit(None)
	}
}

impl AimdScaler {
	/// Start slow-start under the person's protective ceiling, when one is set.
	pub fn from_limit(max_concurrency: Option<u32>) -> Self {
		let initial = max_concurrency.map_or(DEFAULT_INITIAL_CONCURRENCY, |cap| {
			DEFAULT_INITIAL_CONCURRENCY.min(cap)
		});
		Self {
			current_limit: initial.max(1),
			ssthresh: None,
			responses_in_round: 0,
			round_started_at: None,
			decrease_holdoff_until: None,
			dispatch_hold_until: None,
			max_concurrency,
		}
	}

	/// Update the person's protective max_concurrency. A person's edit, like a
	/// live Topology Request before it, applies from the next dispatch slot
	/// without cancelling running items.
	pub fn set_max_concurrency(&mut self, max_concurrency: Option<u32>) {
		self.max_concurrency = max_concurrency;
		if let Some(cap) = max_concurrency {
			self.current_limit = self.current_limit.min(cap.max(1));
		}
	}

	/// Lower an untouched start to the number of runnable items when that is
	/// smaller (#1403 decision 1): a queue of two items starts at two, not four.
	/// A scaler that has already seen a round or a congestion keeps what it learned.
	pub fn start_within(&mut self, runnable: usize) {
		if self.ssthresh.is_none() && self.round_started_at.is_none() {
			let runnable = u32::try_from(runnable).unwrap_or(u32::MAX).max(1);
			self.current_limit = self.current_limit.min(runnable);
		}
	}

	/// The dispatch ceiling: the learned limit under the person's cap, at least 1.
	pub fn effective_limit(&self) -> u32 {
		let mut limit = self.current_limit.max(1);
		if let Some(cap) = self.max_concurrency {
			limit = limit.min(cap.max(1));
		}
		limit
	}

	/// Whether a full window still grows by itself, after a quiet round at the latest.
	fn may_grow(&self) -> bool {
		self.max_concurrency
			.is_none_or(|cap| self.effective_limit() < cap)
	}

	fn reset_round(&mut self, now: DateTime<Utc>) {
		self.responses_in_round = 0;
		self.round_started_at = Some(now);
	}

	/// Start a new round when the scaler missed evaluation passes (#1457).
	/// A failed or skipped pass rolls back and leaves `round_started_at`
	/// stale; the gap was not observed, so it must not count as a quiet round.
	/// Call before `evaluate`; a congestion signal in that pass still halves.
	pub fn restart_round_after_gap(
		&mut self,
		last_evaluated_at: Option<DateTime<Utc>>,
		max_gap: chrono::Duration,
		now: DateTime<Utc>,
	) {
		if last_evaluated_at.is_some_and(|at| now - at > max_gap) {
			self.reset_round(now);
		}
	}

	/// Apply one evaluation pass. Grows at most one step per call.
	pub fn evaluate(&mut self, signals: ScalingSignals, now: DateTime<Utc>) -> ScalingChange {
		if let Some(congestion) = signals.congestion {
			if let Some(until) = congestion.retry_after_until {
				self.dispatch_hold_until =
					Some(self.dispatch_hold_until.map_or(until, |h| h.max(until)));
			}
			if self.decrease_holdoff_until.is_some_and(|until| now < until) {
				return ScalingChange::Unchanged;
			}
			let from = self.current_limit;
			let halved = (from / 2).max(1);
			self.ssthresh = Some(halved);
			self.current_limit = halved;
			let floor = chrono::Duration::seconds(DECREASE_HOLDOFF_SECS);
			let hold = congestion
				.retry_after_until
				.map_or(floor, |until| (until - now).max(floor));
			self.decrease_holdoff_until = Some(
				now.checked_add_signed(hold)
					.unwrap_or(DateTime::<Utc>::MAX_UTC),
			);
			self.reset_round(now);
			return ScalingChange::Decreased {
				from,
				to: halved,
				kind: congestion.kind,
			};
		}
		if !signals.window_full {
			// RFC 7661 cwnd validation: an unfilled window proves nothing.
			self.reset_round(now);
			return ScalingChange::Unchanged;
		}
		let started = *self.round_started_at.get_or_insert(now);
		self.responses_in_round = self.responses_in_round.saturating_add(signals.responses);
		let quiet = now - started >= chrono::Duration::seconds(QUIET_ROUND_SECS);
		if self.responses_in_round < self.current_limit && !quiet {
			return ScalingChange::Unchanged;
		}
		let from = self.current_limit;
		let slow_start = self.ssthresh.is_none_or(|t| from < t);
		let grown = if slow_start {
			from.saturating_mul(2)
		} else {
			from.saturating_add(1)
		};
		self.current_limit = self
			.max_concurrency
			.map_or(grown, |cap| grown.min(cap.max(1)));
		self.reset_round(now);
		if self.current_limit == from {
			ScalingChange::Unchanged
		} else {
			ScalingChange::Increased {
				from,
				to: self.current_limit,
				slow_start,
			}
		}
	}
}

/// Initial consecutive-failure circuit breaker.
/// Trips only when zero items have succeeded and `threshold` consecutive
/// logical failures occur. A trip holds dispatch instead of cancelling the
/// queue: the Breaker Hold (#1849, ADR 0244).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CircuitBreaker {
	pub threshold: u32,
	pub consecutive_logical_failures: u32,
	pub successes: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub hold: Option<BreakerHold>,
	/// Breaker Holds the Conductor has resumed. Only the first
	/// [`CONDUCTOR_BREAKER_RESUMES`] are its to resume.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub conductor_resumes: u32,
	/// Breaker Holds so far, which keys each hold's notices.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub trips: u32,
	/// Failures while nothing has succeeded and no hold is on. Each may still
	/// join a hold and be retried, so its final effects wait until a success,
	/// the queue running dry or a close settles it.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub unsettled: BTreeSet<String>,
}

impl Default for CircuitBreaker {
	fn default() -> Self {
		Self {
			threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
			consecutive_logical_failures: 0,
			successes: 0,
			hold: None,
			conductor_resumes: 0,
			trips: 0,
			unsettled: BTreeSet::new(),
		}
	}
}

impl CircuitBreaker {
	/// Whether only a person may resume the current hold.
	pub fn person_required(&self) -> bool {
		self.hold.is_some() && self.conductor_resumes >= CONDUCTOR_BREAKER_RESUMES
	}

	/// The resumes left to the Conductor.
	pub fn conductor_resumes_left(&self) -> u32 {
		CONDUCTOR_BREAKER_RESUMES.saturating_sub(self.conductor_resumes)
	}
}

/// Separate queue hold triggered by consecutive system Interventions (ADR 0227 §6).
///
/// Never feeds into [`CircuitBreaker`] and never cancels pending items; pauses new
/// dispatches until resolved or cleared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InterventionHold {
	pub threshold: u32,
	pub consecutive_system_interventions: u32,
	pub held: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_kind: Option<crate::intervention::Kind>,
}

impl Default for InterventionHold {
	fn default() -> Self {
		Self {
			threshold: DEFAULT_INTERVENTION_HOLD_THRESHOLD,
			consecutive_system_interventions: 0,
			held: false,
			reason: None,
			last_kind: None,
		}
	}
}

impl InterventionHold {
	/// Only unprotected system Interventions count toward the queue hold.
	/// Manual pauses, Safety Stops, and Budget stops (even with `ControlSource::System`)
	/// are excluded.
	pub fn counts_toward_hold(kind: crate::intervention::Kind) -> bool {
		let summary = kind.summary(uuid::Uuid::nil(), false);
		summary.origin == crate::ControlSource::System
			&& summary.protection == crate::intervention::Protection::None
	}

	pub fn on_intervention(&mut self, kind: crate::intervention::Kind, reason: &str) -> bool {
		if !Self::counts_toward_hold(kind) {
			return false;
		}
		self.consecutive_system_interventions =
			self.consecutive_system_interventions.saturating_add(1);
		if self.consecutive_system_interventions >= self.threshold.max(1) {
			self.held = true;
			self.last_kind = Some(kind);
			self.reason = Some(format!(
				"Intervention hold active after {} consecutive system Interventions (last: {reason}).",
				self.consecutive_system_interventions
			));
		}
		self.held
	}

	/// Resets the consecutive streak on progress without silently lifting an active hold.
	pub fn on_progress(&mut self) {
		if !self.held {
			self.consecutive_system_interventions = 0;
		}
	}

	/// Lifts the hold cleanly once resolved or cleared.
	pub fn clear(&mut self) {
		self.consecutive_system_interventions = 0;
		self.held = false;
		self.reason = None;
		self.last_kind = None;
	}
}

/// All four safety invariants required before returning a Work Queue Slot when an
/// Item Run pauses (ADR 0227 §6, ADR 0226 §4 Property 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SlotParkingSafety {
	/// 1. The Attempt is uniquely identified (matches item Task and attempt number).
	pub attempt_uniquely_identified: bool,
	/// 2. The previous writer cannot write (lease released, pause committed).
	pub writer_fenced: bool,
	/// 3. External side effects are settled or fenced against replay.
	pub side_effects_settled_or_fenced: bool,
	/// 4. Resuming or re-dispatching cannot double-count the Attempt.
	pub cannot_double_count: bool,
}

impl SlotParkingSafety {
	pub fn all_hold(self) -> bool {
		self.attempt_uniquely_identified
			&& self.writer_fenced
			&& self.side_effects_settled_or_fenced
			&& self.cannot_double_count
	}

	pub fn first_violation(self) -> Option<&'static str> {
		if !self.attempt_uniquely_identified {
			Some("attempt_not_uniquely_identified")
		} else if !self.writer_fenced {
			Some("writer_not_fenced")
		} else if !self.side_effects_settled_or_fenced {
			Some("side_effects_not_settled_or_fenced")
		} else if !self.cannot_double_count {
			Some("attempt_could_double_count")
		} else {
			None
		}
	}
}

/// ADR 0187 continuation semantics when releasing a scoped ACP outage hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutageContinuation {
	/// The reported external allowance reset time elapsed.
	Reset,
	/// Newer Task input woke this specific Item while leaving siblings held.
	NewTaskInput,
}

/// Scopes a `WaitingOutage` item to the exact dependency scope, Attempt, and hold generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutageHoldScope {
	pub dependency_scope: String,
	pub attempt: u32,
	pub generation: u64,
}

/// Dispatch is held after the circuit breaker trips. Running items go on, and
/// the failed items keep their Task Layers so a resume can retry them (#1849).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BreakerHold {
	pub reason: String,
	/// The failed items a resume retries first. A failure during the hold
	/// joins it.
	pub failed_items: BTreeSet<String>,
}

/// Who resumes a Breaker Hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakerResumer {
	Conductor,
	Person,
}

/// Why a Breaker Hold resume was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeRefusal {
	NotHeld,
	PersonRequired,
}

impl ResumeRefusal {
	pub fn message(self) -> &'static str {
		match self {
			Self::NotHeld => "This Work Queue is not in a Breaker Hold.",
			Self::PersonRequired => {
				"The Conductor has used its Breaker Hold resumes. A person must resume or close this Work Queue."
			}
		}
	}
}

/// The Breaker Hold as the Card and the Conductor see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BreakerHoldView {
	pub reason: String,
	pub failed_items: Vec<String>,
	pub conductor_resumes_left: u32,
	pub person_required: bool,
}

/// Legacy ACP External Agent profile key retained for historical Journal replay.
/// New code must use [`crate::external_agent::AcpProfileKey`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcpProfileKey {
	pub requester: String,
	pub harness: String,
}

/// Generation-scoped hold record stored as a `Vec` on [`WorkQueueState`] so JSON
/// serialization works across multiple profiles and simultaneous hold kinds (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileHoldRecord {
	pub hold_id: uuid::Uuid,
	pub profile: crate::external_agent::AcpProfileKey,
	pub kind: ProfileHoldKind,
	pub hold_generation: u64,
	pub credential_generation: u64,
	pub reason: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resets_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub expired: bool,
}

/// Highest hold generation already resolved for one `(profile, kind)` (ADR 0252 §6).
///
/// The hold record goes away when it is resolved. Without this, an open that
/// arrives late would bring the same hold back with nobody left to resolve it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedProfileHold {
	pub profile: crate::external_agent::AcpProfileKey,
	pub kind: ProfileHoldKind,
	pub hold_generation: u64,
}

/// Outcome of applying [`WorkQueueState::resolve_profile_hold`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileHoldReleaseEffect {
	pub applied: bool,
	/// Items that wait for no other hold and may be readmitted.
	pub released_items: Vec<String>,
	pub failed_items: Vec<String>,
	pub expired_items: Vec<String>,
}

/// Coalesced sign-in gate per `(requester, harness)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SignInHold {
	pub profile: AcpProfileKey,
	pub request_id: String,
}

/// ADR 0184 Shared Outage hold (e.g. ACP subscription allowance exhaustion or provider outage).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SharedOutageHold {
	pub dependency_scope: String,
	pub reason: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reset_at: Option<String>,
	/// Exhausting a subscription allowance never authorizes metered billing or silent vendor switch.
	pub metered_fallback_forbidden: bool,
	/// Monotonic generation per queue to fence stale `HoldReleased` events (ADR 0227 §6).
	#[serde(default)]
	pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDigest {
	pub path: String,
	pub sha256: String,
	pub bytes: u64,
}

/// ACP-specific provenance retained in the aggregated Work Queue manifest (#1321's ACP delegation ADR + ADR 0193).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcpItemMetadata {
	pub exchange_id: String,
	pub harness: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub saved_files: Vec<FileDigest>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub findings_ref: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemStatus {
	Pending,
	Running,
	WaitingSignIn,
	WaitingApiKey,
	WaitingOutage,
	NeedsReconciliation,
	Completed,
	Failed,
	FoldConflict,
	Cancelled,
}

impl QueueItemStatus {
	pub fn is_terminal(self) -> bool {
		matches!(
			self,
			Self::Completed | Self::Failed | Self::FoldConflict | Self::Cancelled
		)
	}

	pub const fn from_hold_kind(kind: ProfileHoldKind) -> Self {
		match kind {
			ProfileHoldKind::SignIn => Self::WaitingSignIn,
			ProfileHoldKind::ApiKey => Self::WaitingApiKey,
			ProfileHoldKind::AllowanceOutage => Self::WaitingOutage,
		}
	}
}

fn is_zero(value: &u32) -> bool {
	*value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueuePass {
	pub choice: Option<super::team::LoopChoice>,
	pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueItemRecord {
	/// The first entry also identifies the receiver of an older single-entry item.
	/// Before per-item routing only the enclosing queue slot stored the receiver.
	#[serde(default)]
	pub entry: String,
	#[serde(default)]
	pub entries: BTreeSet<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wave_name: Option<String>,
	pub item_id: String,
	pub wave: String,
	pub spec: QueueItemSpec,
	pub output_dir: String,
	pub status: QueueItemStatus,
	/// Park a corrective handoff without occupying a slot or closing its wave.
	#[serde(default)]
	pub awaiting_correction: bool,
	#[serde(default)]
	pub judgment_hold: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judgment_hold_cause: Option<crate::goal::machine::HoldCause>,
	/// True when the item's slot was safely returned after a Run pause (ADR 0227 §6).
	/// Stays ineligible for Activation until Resume authorization and `Readmitted`.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub slot_parked: bool,
	/// Human Resume authorization separated from Work Queue slot re-admission.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub resume_authorized: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parked_intervention_id: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parked_intervention_generation: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parked_intervention_kind: Option<crate::intervention::Kind>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_scope: Option<AcpProfileKey>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_scope: Option<OutageHoldScope>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_continuation: Option<OutageContinuation>,
	pub attempts: u32,
	/// How many times the item went back to Pending because its Task waited out
	/// Pod capacity (#1503 decision 11). Kept apart from `attempts` so a
	/// capacity return is neither a retry nor a circuit-breaker failure, and so
	/// the next dispatch still gets a fresh Task.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub capacity_returns: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub child_task_id: Option<uuid::Uuid>,
	/// The failed Item Task a Breaker Hold resume retries. The retry gets a
	/// fresh Item Task, and its Participants continue from that Task's
	/// Participants' Layers (#1849).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retry_of: Option<uuid::Uuid>,
	/// Only this attempt may decide the route of its completed wave.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pass: Option<QueuePass>,
	/// The Task of the Participant that enqueued this item. The item's Task
	/// Layer starts from a snapshot of that Task's Layer (#1386); items from a
	/// Topology `source` have none and start from the Space Base.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_task_id: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acp: Option<AcpItemMetadata>,
	/// Profile holds this item waits for. It becomes runnable when none is left.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub held_by_hold_ids: BTreeSet<uuid::Uuid>,
	/// Requests about external Operations with an unknown outcome. No hold may
	/// make the item runnable while one is open.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub unreconciled: BTreeSet<uuid::Uuid>,
	/// The item occupies a slot of the concurrency limit. A waiting item keeps the
	/// slot it had while another of its Participants may still work. Once it gave
	/// the slot back, only `Readmitted` takes one again.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub keeps_slot: bool,
}

/// A Participant in the selected item, with no message contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueParticipant {
	pub id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_id: Option<uuid::Uuid>,
	pub status: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueEvent {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judgment_run: Option<crate::goal::investigation::JudgmentActivity>,
	pub seq: u64,
	pub operation: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub from: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub to: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub thread: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub round: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ManifestEntry {
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub deliveries: Vec<delivery::DeliveryView>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub follow_ups: Vec<follow_up::FollowUpSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wave_name: Option<String>,
	#[serde(default)]
	pub attempts: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub revision: Option<i64>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub participants: Vec<QueueParticipant>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub history: Vec<QueueEvent>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub topology: Option<serde_json::Value>,
	pub item_id: String,
	pub wave: String,
	pub status: QueueItemStatus,
	pub output_dir: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub child_task_id: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acp: Option<AcpItemMetadata>,
}

/// Combined manifest delivered when a wave or queue reaches terminal state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AggregatedManifest {
	pub queue: String,
	pub wave: String,
	pub total: usize,
	pub completed: usize,
	pub failed: usize,
	pub fold_conflicts: usize,
	pub cancelled: usize,
	pub circuit_broken: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub circuit_breaker_reason: Option<String>,
	pub items: Vec<ManifestEntry>,
}

/// Live summary exposed to Graph View / Card Topology API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkQueueSummary {
	#[serde(default)]
	pub capacity_waiting: bool,
	pub queue: String,
	pub current_wave: Option<String>,
	pub total: usize,
	pub pending: usize,
	pub running: usize,
	pub waiting_outage: usize,
	pub completed: usize,
	pub failed: usize,
	pub fold_conflicts: usize,
	pub cancelled: usize,
	pub current_concurrency: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_concurrency: Option<u32>,
	/// Whether the queue is in a Breaker Hold.
	pub circuit_broken: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention_hold: Option<InterventionHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub breaker_hold: Option<BreakerHoldView>,
	/// Present once the queue is large enough to need a verified pilot.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pilot: Option<PilotGateView>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_hold: Option<SignInHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_hold: Option<SharedOutageHold>,
	/// Active generation-scoped profile holds across profiles and hold kinds (ADR 0252).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub profile_holds: Vec<ProfileHoldRecord>,
	/// True once mandatory evidence gates were retired for this Card (ADR 0274).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub evidence_gates_retired: bool,
	pub items: Vec<ManifestEntry>,
}

/// Complete durable state of one Work Queue inside a Conducted Thread's team runtime.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkQueueState {
	pub queue: String,
	pub wave_counter: u32,
	pub current_wave: Option<String>,
	pub items: BTreeMap<String, QueueItemRecord>,
	pub scaler: AimdScaler,
	pub circuit_breaker: CircuitBreaker,
	#[serde(default)]
	pub intervention_hold: InterventionHold,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_hold: Option<SignInHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_hold: Option<SharedOutageHold>,
	#[serde(default)]
	pub outage_generation: u64,
	/// Generation-scoped multi-profile holds (stored as a `Vec` because JSON objects
	/// cannot use struct keys; ADR 0252).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub profile_holds: Vec<ProfileHoldRecord>,
	/// One entry per `(profile, kind)` that ever had a hold resolved.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub resolved_profile_holds: Vec<ResolvedProfileHold>,
	/// `None` until the first gate event of this queue is journaled, so a queue
	/// from before the gate replays under the rules it was written with.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pilot_gate: Option<PilotGate>,
	/// Unstarted items that an unresolved Deliverable Taint on an input holds, as
	/// the host journaled them last. Empty in every older journal.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub taint_held: BTreeSet<String>,
	pub stopped: bool,
}

impl WorkQueueState {
	/// A queue with no person-set limit scales unbounded-but-scaled from its
	/// slow-start default; `limit` is the person's protective ceiling.
	pub fn new(queue: impl Into<String>, limit: Option<u32>) -> Self {
		Self {
			queue: queue.into(),
			wave_counter: 0,
			current_wave: None,
			items: BTreeMap::new(),
			scaler: AimdScaler::from_limit(limit),
			circuit_breaker: CircuitBreaker::default(),
			intervention_hold: InterventionHold::default(),
			sign_in_hold: None,
			outage_hold: None,
			outage_generation: 0,
			profile_holds: Vec::new(),
			resolved_profile_holds: Vec::new(),
			pilot_gate: None,
			taint_held: BTreeSet::new(),
			stopped: false,
		}
	}

	/// Enqueue a wave of structured items from an authorized upstream producer.
	pub fn enqueue_wave(
		&mut self,
		entry: &str,
		wave_name: Option<String>,
		specs: Vec<QueueItemSpec>,
	) -> Result<(String, Vec<String>), String> {
		self.enqueue_entries(BTreeSet::from([entry.to_owned()]), wave_name, specs)
	}

	/// Validate the entire submission before changing the queue. A rejected
	/// final submission must leave the Feeder free to correct and resubmit it.
	pub fn enqueue_entries(
		&mut self,
		entries: BTreeSet<String>,
		wave_name: Option<String>,
		specs: Vec<QueueItemSpec>,
	) -> Result<(String, Vec<String>), String> {
		self.enqueue_identified(entries, wave_name, specs, uuid::Uuid::new_v4())
	}

	/// A Journal replay must use the same wave identity as the admitted operation.
	pub(super) fn enqueue_identified(
		&mut self,
		entries: BTreeSet<String>,
		wave_name: Option<String>,
		specs: Vec<QueueItemSpec>,
		wave_id: uuid::Uuid,
	) -> Result<(String, Vec<String>), String> {
		if self.stopped {
			return Err("This Work Queue has been stopped.".into());
		}
		if specs.is_empty() {
			return Err("Provide at least one item to enqueue.".into());
		}
		let entry = entries.first().ok_or("Provide at least one queue entry.")?;
		let wave = wave_id.to_string();
		let wave_name = wave_name.filter(|w| !w.trim().is_empty());
		let mut added = Vec::with_capacity(specs.len());
		let mut batch = BTreeMap::new();
		for spec in specs {
			if spec.instruction.trim().is_empty() {
				return Err(format!(
					"Item {:?} must include a non-blank Task instruction.",
					spec.item_id
				));
			}
			if !valid_queue_name(&self.queue) {
				return Err(format!("Invalid Work Queue name {:?}.", self.queue));
			}
			if !valid_item_id(&spec.item_id) {
				return Err(format!("Invalid Work Queue item_id ({:?})", spec.item_id));
			}
			if self.items.contains_key(&spec.item_id) || batch.contains_key(&spec.item_id) {
				return Err(format!(
					"Duplicate item_id {:?} in Work Queue {:?}.",
					spec.item_id, self.queue
				));
			}
			added.push(spec.item_id.clone());
			batch.insert(
				spec.item_id.clone(),
				QueueItemRecord {
					entry: entry.clone(),
					entries: entries.clone(),
					item_id: spec.item_id.clone(),
					wave: wave.clone(),
					wave_name: wave_name.clone(),
					spec,
					// Assigned with the Item Task, from that Task's Thread.
					output_dir: String::new(),
					status: QueueItemStatus::Pending,
					awaiting_correction: false,
					judgment_hold: false,
					judgment_hold_cause: None,
					slot_parked: false,
					resume_authorized: false,
					parked_intervention_id: None,
					parked_intervention_generation: None,
					parked_intervention_kind: None,
					sign_in_scope: None,
					outage_scope: None,
					outage_continuation: None,
					attempts: 0,
					capacity_returns: 0,
					child_task_id: None,
					retry_of: None,
					pass: None,
					source_task_id: None,
					summary: None,
					error: None,
					acp: None,
					held_by_hold_ids: BTreeSet::new(),
					unreconciled: BTreeSet::new(),
					keeps_slot: false,
				},
			);
		}
		if self.wave_counter == 0 {
			self.scaler.start_within(batch.len());
		}
		// Failures of a queue that ran dry were final; new items must not
		// reopen them.
		if self.circuit_breaker.hold.is_none()
			&& self.items.values().all(|item| item.status.is_terminal())
		{
			self.circuit_breaker.unsettled.clear();
		}
		self.wave_counter = self.wave_counter.saturating_add(1);
		self.items.extend(batch);
		self.current_wave = Some(wave.clone());
		Ok((wave, added))
	}

	pub fn dispatch_role(&self, item_id: &str) -> DispatchRole {
		self.pilot_gate
			.as_ref()
			.map_or(DispatchRole::BulkItem, |gate| gate.role(item_id))
	}

	/// Whether `item_id` is the current pilot sample.
	pub fn is_pilot_item(&self, item_id: &str) -> bool {
		self.dispatch_role(item_id) == DispatchRole::PilotSample
	}

	/// The items that wait for nothing of their own, in the one order every
	/// admission path uses: what a Breaker Hold reopened first (#1849), then by
	/// item ID. `ready` tells whether a correction's Back Pass reply is here.
	fn waiting_in_order(&self, ready: impl Fn(&str) -> bool) -> Vec<&QueueItemRecord> {
		let (mut retries, fresh): (Vec<_>, Vec<_>) = self
			.items
			.values()
			.filter(|item| {
				item.status == QueueItemStatus::Pending
					&& !item.judgment_hold
					&& !self.taint_held.contains(&item.item_id)
					&& (!item.slot_parked || item.resume_authorized)
					&& (!item.awaiting_correction || ready(&item.item_id))
			})
			.partition(|item| item.retry_of.is_some());
		retries.extend(fresh);
		retries
	}

	/// The one item that may start next, whatever starts it: a dispatch or the
	/// readmission of a correction. Slots are a separate question.
	pub fn next_runnable(&self, ready: impl Fn(&str) -> bool, now: DateTime<Utc>) -> Option<&str> {
		self.next_runnable_with_outage(ready, now, false)
	}

	/// As [`Self::next_runnable`]; when `only_new_task_input` is true during an
	/// active `outage_hold`, considers only items woken via ADR 0187 `NewTaskInput`.
	pub fn next_runnable_with_outage(
		&self,
		ready: impl Fn(&str) -> bool,
		now: DateTime<Utc>,
		only_new_task_input: bool,
	) -> Option<&str> {
		self.waiting_in_order(ready)
			.into_iter()
			.filter(|item| {
				!only_new_task_input
					|| item.outage_continuation == Some(OutageContinuation::NewTaskInput)
			})
			.map(|item| item.item_id.as_str())
			.find(|id| self.item_admitted(id, now))
	}

	/// The events one input leads to. Change the queue first: the gate looks at
	/// the items as they are after the input. Nothing changes here; journal the
	/// events and let [`Self::record_pilot`] apply them.
	pub fn decide_pilot(
		&self,
		queue: &QueueId,
		input: &PilotGateInput,
		now: DateTime<Utc>,
	) -> Result<Vec<PilotGateEvent>, GateRefusal> {
		self.decide_pilot_with_corrections(queue, input, |_| false, now)
	}

	/// As [`Self::decide_pilot`]; a correction whose reply has arrived may be
	/// the next sample too.
	pub fn decide_pilot_with_corrections(
		&self,
		queue: &QueueId,
		input: &PilotGateInput,
		ready: impl Fn(&str) -> bool,
		now: DateTime<Utc>,
	) -> Result<Vec<PilotGateEvent>, GateRefusal> {
		// The next sample may be one of the failures a retry reopens.
		let retried;
		let after = match input {
			PilotGateInput::Operator {
				exit: PilotExit::Retry,
				..
			} => {
				let mut queue = self.clone();
				queue.reopen_unsettled();
				retried = queue;
				&retried
			}
			_ => self,
		};
		let waiting: Vec<String> = after
			.waiting_in_order(ready)
			.into_iter()
			.map(|item| item.item_id.clone())
			.collect();
		match &self.pilot_gate {
			Some(gate) if gate.queue() != queue => Err(GateRefusal::Conflict),
			Some(gate) => gate.decide(input, &waiting, now),
			None => PilotGate::new(queue.clone()).decide(input, &waiting, now),
		}
	}

	/// Apply journaled gate events, all of them or none.
	pub fn record_pilot(
		&mut self,
		queue: &QueueId,
		events: &[PilotGateEvent],
	) -> crate::Result<()> {
		if queue.queue() != self.queue {
			return Err(crate::Error::Invalid(
				"Pilot Gate events belong to another Work Queue".into(),
			));
		}
		let mut gate = match &self.pilot_gate {
			Some(gate) if gate.queue() == queue => gate.clone(),
			Some(_) => {
				return Err(crate::Error::Invalid(
					"Pilot Gate events belong to another Root Thread".into(),
				));
			}
			None => PilotGate::new(queue.clone()),
		};
		for event in events {
			gate.apply(event)?;
		}
		if events.iter().any(|event| {
			matches!(
				event,
				PilotGateEvent::RetryGranted | PilotGateEvent::RetryDecided { .. }
			)
		}) {
			self.reopen_unsettled();
		}
		self.pilot_gate = Some(gate);
		Ok(())
	}

	/// The one admission decision of an item: the queue's own holds first, then
	/// a Deliverable Taint on its inputs, then the Pilot Gate (ADR 0253
	/// Section 4). `None` while no gate event is journaled; then only the first
	/// two apply.
	pub fn pilot_admission(
		&self,
		item_id: &str,
		now: DateTime<Utc>,
	) -> Option<QueueAdmissionDecision> {
		let conditions = QueueConditions {
			closed: self.stopped,
			breaker_held: self.circuit_breaker.hold.is_some(),
			item_tainted: self.taint_held.contains(item_id),
		};
		self.pilot_gate
			.as_ref()
			.map(|gate| gate.admission(item_id, conditions, now))
	}

	pub fn item_admitted(&self, item_id: &str, now: DateTime<Utc>) -> bool {
		match self.pilot_admission(item_id, now) {
			Some(decision) => matches!(decision, QueueAdmissionDecision::Admit(_)),
			None => {
				!self.stopped
					&& self.circuit_breaker.hold.is_none()
					&& !self.taint_held.contains(item_id)
			}
		}
	}

	/// Number of items currently runnable (used for K8s HPA metric `aidash_work_queue_runnable_items`).
	pub fn runnable_count(&self) -> usize {
		self.runnable_count_with_corrections(|_| false)
	}

	/// Count a waiting item when its Back Pass reply has arrived. The caller
	/// owns the pending notices, which are separate from the queue state.
	pub fn runnable_count_with_corrections(&self, ready: impl Fn(&str) -> bool) -> usize {
		self.runnable_count_with_corrections_at(ready, Utc::now())
	}

	/// Count items admitted at `now` under the unified admission evaluation.
	pub fn runnable_count_with_corrections_at(
		&self,
		ready: impl Fn(&str) -> bool,
		now: DateTime<Utc>,
	) -> usize {
		if self.stopped
			|| self.circuit_breaker.hold.is_some()
			|| self.intervention_hold.held
			|| self.sign_in_hold.is_some()
			|| self.outage_hold.is_some()
		{
			return 0;
		}
		self.waiting_in_order(ready)
			.into_iter()
			.filter(|item| self.item_admitted(&item.item_id, now))
			.count()
	}

	/// The number of items that occupy a slot.
	pub fn running_count(&self) -> usize {
		self.items.values().filter(|item| item.holds_slot()).count()
	}

	/// Whether every allowed slot is running (the `window_full` evaluation signal).
	pub fn window_full(&self) -> bool {
		self.running_count() >= self.scaler.effective_limit() as usize
	}

	/// Apply one evaluation pass to the dynamic concurrency window.
	pub fn evaluate(&mut self, signals: ScalingSignals, now: DateTime<Utc>) -> ScalingChange {
		self.scaler.evaluate(signals, now)
	}

	/// Select the next batch of Pending item IDs up to the dynamic concurrency window.
	/// A Soft Limit never reaches the queue (ADR 0143).
	pub fn next_dispatch_batch(&mut self, admission: DispatchAdmission) -> Vec<String> {
		self.take_pending(admission, usize::MAX)
	}

	/// Start just the first eligible item. The remaining slots stay available for a
	/// subsequent dispatch with fresh admission checks (ADR 0215).
	pub fn next_dispatch_item(&mut self, admission: DispatchAdmission) -> Option<String> {
		self.take_pending(admission, 1).pop()
	}

	/// Whether one item may occupy a slot, including a held judgment resuming
	/// without selecting a new item or spending another attempt.
	pub fn can_start(&self, admission: DispatchAdmission) -> bool {
		self.can_start_with_corrections(admission, |_| false)
	}

	/// As [`Self::can_start`]; a correction whose reply has arrived counts.
	pub fn can_start_with_corrections(
		&self,
		admission: DispatchAdmission,
		ready: impl Fn(&str) -> bool,
	) -> bool {
		if self.available_slots(admission) == 0 {
			return false;
		}
		let mut waiting = self
			.items
			.values()
			.filter(|item| item.status == QueueItemStatus::Pending)
			.peekable();
		waiting.peek().is_none()
			|| waiting.any(|item| item.judgment_hold)
			|| self.next_runnable(ready, admission.now).is_some()
	}

	pub(super) fn available_slots(&self, admission: DispatchAdmission) -> usize {
		self.dispatch_slots(admission).unwrap_or_default()
	}

	/// Available slots ignoring `outage_hold` solely for re-admitting a specific item
	/// released via ADR 0187 `OutageContinuation::NewTaskInput` while siblings remain held.
	pub(super) fn available_slots_for_new_task_input(&self, admission: DispatchAdmission) -> usize {
		if self.stopped
			|| self.circuit_breaker.hold.is_some()
			|| self.intervention_hold.held
			|| self.sign_in_hold.is_some()
			|| admission.budget_refused
			|| admission.capacity_waiting
			|| self
				.scaler
				.dispatch_hold_until
				.is_some_and(|until| admission.now < until)
		{
			return 0;
		}
		let limit = self.scaler.effective_limit() as usize;
		let running = self.running_count();
		limit.saturating_sub(running)
	}

	/// Returns the first parked item that has Resume authorization and can be
	/// re-admitted via `Readmitted` without bypassing slot concurrency limits
	/// or jumping ahead of an earlier eligible item in the unified queue order.
	pub fn next_readmittable_item(&self, admission: DispatchAdmission) -> Option<String> {
		let only_new_task_input = self.outage_hold.is_some();
		let head_id =
			self.next_runnable_with_outage(|_| false, admission.now, only_new_task_input)?;
		let candidate = self.items.get(head_id)?;
		if !((candidate.slot_parked && candidate.resume_authorized)
			|| (!candidate.slot_parked
				&& candidate.outage_continuation == Some(OutageContinuation::NewTaskInput)))
		{
			return None;
		}
		let slots = if candidate.outage_continuation == Some(OutageContinuation::NewTaskInput) {
			self.available_slots_for_new_task_input(admission)
		} else {
			self.available_slots(admission)
		};
		(slots > 0).then(|| candidate.item_id.clone())
	}

	/// True when the Run's slot was returned (or the item is not actively holding a slot)
	/// and therefore MUST NOT be activated until `Readmitted` completes (ADR 0226 §4 Prop 4).
	pub fn is_ineligible_for_activation(&self, item_id: &str) -> bool {
		match self.items.get(item_id) {
			Some(item) => item.status != QueueItemStatus::Running || item.slot_parked,
			None => true,
		}
	}

	/// True when at least one pending item was released via ADR 0187 `NewTaskInput`
	/// and can be re-admitted even while sibling items hold `outage_hold`.
	pub fn has_new_task_input_readmission(&self) -> bool {
		!self.stopped
			&& self.circuit_breaker.hold.is_none()
			&& !self.intervention_hold.held
			&& self.sign_in_hold.is_none()
			&& self.items.values().any(|item| {
				item.status == QueueItemStatus::Pending
					&& !item.judgment_hold
					&& !item.awaiting_correction
					&& item.outage_continuation == Some(OutageContinuation::NewTaskInput)
					&& (!item.slot_parked || item.resume_authorized)
			})
	}

	/// True when one item may occupy a slot, including a held judgment or
	/// ADR 0187 `NewTaskInput` continuation resuming inside the concurrency window.
	pub fn can_start_with_readmission(&self, admission: DispatchAdmission) -> bool {
		self.can_start_with_readmission_and_corrections(admission, |_| false)
	}

	/// As [`Self::can_start_with_readmission`]; a correction whose reply has arrived counts.
	pub fn can_start_with_readmission_and_corrections(
		&self,
		admission: DispatchAdmission,
		ready: impl Fn(&str) -> bool,
	) -> bool {
		self.can_start_with_corrections(admission, ready)
			|| (self.has_new_task_input_readmission()
				&& self.available_slots_for_new_task_input(admission) != 0)
	}

	fn take_pending(&mut self, admission: DispatchAdmission, maximum: usize) -> Vec<String> {
		let slots = self.available_slots(admission);
		if slots == 0 {
			return Vec::new();
		}
		// The batch is returned in item order, which is how the Journal compares it.
		// Stop before any ready readmission item so fresh dispatch never skips the
		// head of the unified runnable queue order.
		let mut ids: Vec<String> = self
			.waiting_in_order(|_| false)
			.into_iter()
			.filter(|item| self.item_admitted(&item.item_id, admission.now))
			.take_while(|item| {
				!item.slot_parked
					&& item.outage_continuation != Some(OutageContinuation::NewTaskInput)
			})
			.take(slots.min(maximum))
			.map(|item| item.item_id.clone())
			.collect();
		ids.sort_unstable();
		for id in &ids {
			if let Some(item) = self.items.get_mut(id) {
				item.status = QueueItemStatus::Running;
				item.attempts = item.attempts.saturating_add(1);
			}
		}
		ids
	}

	/// Record the Task whose Layer the given items start from (#1386).
	pub fn set_source_task(&mut self, item_ids: &[String], task_id: uuid::Uuid) {
		for id in item_ids {
			if let Some(item) = self.items.get_mut(id) {
				item.source_task_id = Some(task_id);
			}
		}
	}

	/// Bind the item's Task. `thread` is that Task's Thread, which assigns the
	/// Item Output Folder (#1846). Journals written before then carry none.
	pub fn bind_child_task(
		&mut self,
		item_id: &str,
		task_id: uuid::Uuid,
		thread: Option<uuid::Uuid>,
	) {
		if let Some(item) = self.items.get_mut(item_id) {
			if item.child_task_id != Some(task_id) {
				item.pass = None;
			}
			item.child_task_id = Some(task_id);
			if let Some(thread) = thread {
				item.output_dir = crate::scratch::fold::FoldScope::item_output_folder(
					thread,
					&self.queue,
					item_id,
				);
			}
		}
	}

	/// Record a confirmed success (Goal met). Only this resets the circuit breaker;
	/// item outcomes never change concurrency (decision 14, #1403). A success
	/// during a Breaker Hold resumes the queue without using a Conductor resume
	/// (#1849).
	pub fn record_success(
		&mut self,
		item_id: &str,
		summary: Option<String>,
		acp: Option<AcpItemMetadata>,
	) {
		let Some(item) = self.items.get_mut(item_id) else {
			return;
		};
		// A cancelled or already settled item is final: a late settlement of
		// its child Task must not revive it.
		if item.status.is_terminal() {
			return;
		}
		item.status = QueueItemStatus::Completed;
		item.slot_parked = false;
		item.resume_authorized = false;
		item.parked_intervention_id = None;
		item.parked_intervention_generation = None;
		item.parked_intervention_kind = None;
		item.sign_in_scope = None;
		item.outage_scope = None;
		item.outage_continuation = None;
		item.summary = summary;
		item.error = None;
		item.acp = acp;
		item.clear_waits();
		self.circuit_breaker.successes = self.circuit_breaker.successes.saturating_add(1);
		self.circuit_breaker.consecutive_logical_failures = 0;
		// The breaker can no longer trip, so earlier failures are final.
		self.circuit_breaker.unsettled.clear();
		self.reopen_held();
		self.intervention_hold.on_progress();
	}

	/// Record a Run Intervention on a running item, parking it and returning its
	/// concurrency slot ONLY when all four [`SlotParkingSafety`] invariants hold (ADR 0227 §6).
	/// Returns `Ok(true)` if the slot was returned, or `Ok(false)` if kept occupied.
	///
	/// Never touches [`CircuitBreaker`]. Only consecutive unprotected system Interventions
	/// advance [`InterventionHold`].
	pub fn park_for_intervention(
		&mut self,
		item_id: &str,
		kind: crate::intervention::Kind,
		intervention_id: uuid::Uuid,
		generation: i64,
		reason: String,
		safety: SlotParkingSafety,
	) -> Result<bool, &'static str> {
		let item = self.items.get_mut(item_id).ok_or("unknown_item")?;
		if item.status.is_terminal() {
			return Err("ended");
		}
		let already_parked = item.status == QueueItemStatus::Pending && item.slot_parked;
		if item.status != QueueItemStatus::Running && !already_parked {
			return Err("stale_holder");
		}
		let same_intervention = item.parked_intervention_id == Some(intervention_id)
			&& item.parked_intervention_generation == Some(generation);
		if same_intervention && already_parked {
			return Ok(true);
		}
		if !same_intervention {
			self.intervention_hold.on_intervention(kind, &reason);
		}
		item.parked_intervention_id = Some(intervention_id);
		item.parked_intervention_generation = Some(generation);
		item.parked_intervention_kind = Some(kind);
		item.error = Some(reason);
		if already_parked || safety.all_hold() {
			item.status = QueueItemStatus::Pending;
			item.slot_parked = true;
			item.resume_authorized = false;
			Ok(true)
		} else {
			item.slot_parked = false;
			item.resume_authorized = false;
			Ok(false)
		}
	}

	/// Record human Resume authorization for a parked item without allocating a slot
	/// or enabling worker Activation (ADR 0227 §6, ADR 0226 §4 Prop 4).
	pub fn authorize_parked_resume(
		&mut self,
		item_id: &str,
		intervention_id: uuid::Uuid,
		generation: i64,
	) -> Result<(), &'static str> {
		let item = self.items.get_mut(item_id).ok_or("unknown_item")?;
		if item.status.is_terminal() {
			return Err("ended");
		}
		if item.parked_intervention_id != Some(intervention_id)
			|| item.parked_intervention_generation != Some(generation)
		{
			return Err("stale_holder");
		}
		if item.slot_parked {
			if item.status != QueueItemStatus::Pending {
				return Err("stale_holder");
			}
			item.resume_authorized = true;
		} else {
			// Slot remained occupied; clearing the intervention metadata keeps the hold check honest.
			item.parked_intervention_id = None;
			item.parked_intervention_generation = None;
			item.parked_intervention_kind = None;
			item.error = None;
		}
		let any_unresolved_system = self.items.values().any(|i| {
			!i.status.is_terminal()
				&& i.parked_intervention_id.is_some()
				&& i.parked_intervention_kind
					.is_some_and(InterventionHold::counts_toward_hold)
				&& (!i.slot_parked || !i.resume_authorized)
		});
		if !any_unresolved_system {
			self.intervention_hold.clear();
		}
		Ok(())
	}

	/// Lift the separate Intervention queue hold cleanly without cancelling pending items.
	pub fn clear_intervention_hold(&mut self) {
		self.intervention_hold.clear();
	}

	/// Record a transient environment/429 error: re-queue for retry. Congestion reaches
	/// the scaler through evaluation signals, not through the item.
	pub fn record_transient_failure(&mut self, item_id: &str, error: String) {
		if self.stopped {
			return;
		}
		if let Some(item) = self.items.get_mut(item_id)
			&& !item.status.is_terminal()
		{
			item.status = QueueItemStatus::Pending;
			item.error = Some(error);
			item.clear_waits();
		}
	}

	/// An item whose Task waited out Pod capacity returns to Pending as
	/// "capacity" (#1503 decision 11). The capacity return is not a retry and
	/// never reaches the circuit breaker: the item unbinds the child Task that
	/// waited and the next dispatch works on a fresh one.
	pub fn record_capacity_return(&mut self, item_id: &str) {
		if self.stopped {
			return;
		}
		if let Some(item) = self.items.get_mut(item_id)
			&& !item.status.is_terminal()
		{
			item.status = QueueItemStatus::Pending;
			item.error = Some("capacity".into());
			item.child_task_id = None;
			item.pass = None;
			item.attempts = item.attempts.saturating_sub(1);
			item.capacity_returns = item.capacity_returns.saturating_add(1);
			item.clear_waits();
		}
	}

	/// Record a logical item failure (e.g., corrupt file or unmet Goal). Does not halt siblings
	/// unless the initial consecutive-failure circuit breaker trips, which holds
	/// dispatch: the Breaker Hold. Returns whether this failure started one.
	pub fn record_logical_failure(&mut self, item_id: &str, error: String) -> bool {
		match self.items.get_mut(item_id) {
			Some(item) if !item.status.is_terminal() => {
				item.status = QueueItemStatus::Failed;
				item.error = Some(error.clone());
				item.clear_waits();
			}
			_ => return false,
		}
		let breaker = &mut self.circuit_breaker;
		if let Some(hold) = &mut breaker.hold {
			hold.failed_items.insert(item_id.to_owned());
			return false;
		}
		breaker.consecutive_logical_failures =
			breaker.consecutive_logical_failures.saturating_add(1);
		if breaker.successes > 0 {
			return false;
		}
		breaker.unsettled.insert(item_id.to_owned());
		if breaker.consecutive_logical_failures < breaker.threshold {
			return false;
		}
		breaker.trips = breaker.trips.saturating_add(1);
		breaker.hold = Some(BreakerHold {
			reason: format!(
				"Circuit breaker tripped after {} consecutive initial failures.",
				breaker.consecutive_logical_failures
			),
			failed_items: std::mem::take(&mut breaker.unsettled),
		});
		true
	}

	/// Fail an item because a person refused what it needs. This says nothing about
	/// the other items, so the Circuit Breaker does not count it (ADR 0252 §6).
	pub fn record_refusal(&mut self, item_id: &str, reason: String) {
		if let Some(item) = self
			.items
			.get_mut(item_id)
			.filter(|item| !item.status.is_terminal())
		{
			item.status = QueueItemStatus::Failed;
			item.error = Some(reason);
			item.clear_waits();
		}
	}

	/// Resume a Breaker Hold: its failed items go back to Pending, ahead of the
	/// rest, and dispatch starts again (#1849). The Conductor has
	/// [`CONDUCTOR_BREAKER_RESUMES`] resumes; after those only a person may.
	pub fn resume_breaker(&mut self, by: BreakerResumer) -> Result<(), ResumeRefusal> {
		if self.stopped || self.circuit_breaker.hold.is_none() {
			return Err(ResumeRefusal::NotHeld);
		}
		if by == BreakerResumer::Conductor {
			if self.circuit_breaker.person_required() {
				return Err(ResumeRefusal::PersonRequired);
			}
			self.circuit_breaker.conductor_resumes += 1;
		}
		self.reopen_held();
		Ok(())
	}

	/// End the Breaker Hold, if any, and requeue its failed items as retries.
	fn reopen_held(&mut self) {
		let Some(hold) = self.circuit_breaker.hold.take() else {
			return;
		};
		self.reopen(hold.failed_items);
	}

	/// Requeue the failures that are not final yet, for a new pilot round
	/// (ADR 0253 Section 4). A Breaker Hold keeps its own until it is resumed.
	fn reopen_unsettled(&mut self) {
		if self.circuit_breaker.hold.is_some() || self.held_items().is_empty() {
			return;
		}
		let failed = std::mem::take(&mut self.circuit_breaker.unsettled);
		self.reopen(failed);
	}

	fn reopen(&mut self, failed: BTreeSet<String>) {
		self.circuit_breaker.consecutive_logical_failures = 0;
		for id in failed {
			if let Some(item) = self.items.get_mut(&id)
				&& item.status == QueueItemStatus::Failed
			{
				item.status = QueueItemStatus::Pending;
				item.retry_of = item.child_task_id.take().or(item.retry_of);
				item.pass = None;
				item.attempts = 0;
				item.clear_waits();
			}
		}
	}

	/// Whether the item's failure is not final yet: it waits in a Breaker Hold,
	/// or it failed while nothing has succeeded and other items are still
	/// open, so a hold may still retry it. Its final effects wait and its wave
	/// stays open.
	pub fn held(&self, item_id: &str) -> bool {
		if self.stopped {
			return false;
		}
		let breaker = &self.circuit_breaker;
		match &breaker.hold {
			Some(hold) => hold.failed_items.contains(item_id),
			// At most `threshold - 1` failures wait here, so the scan for an
			// open item stays rare.
			None => {
				breaker.unsettled.contains(item_id)
					&& self
						.items
						.get(item_id)
						.is_some_and(|item| item.status == QueueItemStatus::Failed)
					&& self.items.values().any(|item| !item.status.is_terminal())
			}
		}
	}

	/// Every item whose failure is not final yet (see [`Self::held`]).
	pub fn held_items(&self) -> BTreeSet<String> {
		if self.stopped {
			return BTreeSet::new();
		}
		let breaker = &self.circuit_breaker;
		if let Some(hold) = &breaker.hold {
			return hold.failed_items.clone();
		}
		if !self.items.values().any(|item| !item.status.is_terminal()) {
			return BTreeSet::new();
		}
		breaker
			.unsettled
			.iter()
			.filter(|id| {
				self.items
					.get(*id)
					.is_some_and(|item| item.status == QueueItemStatus::Failed)
			})
			.cloned()
			.collect()
	}

	/// The active Breaker Hold. A closed queue keeps its hold for its manifest,
	/// but nothing is held any more: its failures are final.
	pub fn breaker_hold(&self) -> Option<BreakerHoldView> {
		let hold = self
			.circuit_breaker
			.hold
			.as_ref()
			.filter(|_| !self.stopped)?;
		Some(BreakerHoldView {
			// Project from structured count rather than legacy persisted prose
			// so older records never leak restricted failure details.
			reason: format!(
				"Circuit breaker tripped after {} consecutive initial failures.",
				hold.failed_items.len()
			),
			failed_items: hold.failed_items.iter().cloned().collect(),
			conductor_resumes_left: self.circuit_breaker.conductor_resumes_left(),
			person_required: self.circuit_breaker.person_required(),
		})
	}

	/// Record a Fold path conflict on one item without halting siblings.
	pub fn record_fold_conflict(&mut self, item_id: &str, conflict: String) {
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::FoldConflict;
			item.error = Some(conflict);
			item.clear_waits();
		}
	}

	/// Coalesce ACP sign-in expiry to one `EXTERNAL_AGENT_SIGN_IN` gate per `(requester, harness)`.
	/// Returns `true` if a new Thread sign-in prompt should be emitted (false if already coalesced).
	pub fn record_acp_sign_in_required(
		&mut self,
		item_id: &str,
		profile: AcpProfileKey,
		request_id: String,
	) -> bool {
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::WaitingOutage;
			item.sign_in_scope = Some(profile.clone());
			item.outage_scope = None;
			item.outage_continuation = None;
		}
		if self
			.sign_in_hold
			.as_ref()
			.is_some_and(|h| h.profile == profile)
		{
			return false;
		}
		self.sign_in_hold = Some(SignInHold {
			profile,
			request_id,
		});
		true
	}

	/// Park queue on ACP subscription allowance exhaustion via ADR 0184 Shared Outage.
	/// Never trips the circuit breaker and never authorizes metered billing.
	pub fn record_acp_allowance_exhausted(
		&mut self,
		item_id: &str,
		profile: &AcpProfileKey,
		reset_at: Option<String>,
		reason: String,
	) {
		let scope = format!("acp:{}:{}", profile.requester, profile.harness);
		// Always mint a fresh monotonic per-item outage generation so re-opening
		// the same Item attempt while a sibling remains held can never reuse a
		// previously released generation (ADR 0227 §6).
		self.outage_generation = self.outage_generation.saturating_add(1);
		let item_generation = self.outage_generation;
		let hold_generation = match self.outage_hold.as_ref() {
			Some(existing) if existing.dependency_scope == scope => existing.generation,
			_ => item_generation,
		};
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::WaitingOutage;
			item.error = Some(reason.clone());
			item.sign_in_scope = None;
			item.outage_scope = Some(OutageHoldScope {
				dependency_scope: scope.clone(),
				attempt: item.attempts,
				generation: item_generation,
			});
			item.outage_continuation = None;
		}
		self.outage_hold = Some(SharedOutageHold {
			dependency_scope: scope,
			reason,
			reset_at,
			metered_fallback_forbidden: true,
			generation: hold_generation,
		});
	}

	/// Record an ACP disconnect with unknown outcome: requires reconciliation before retry.
	pub fn record_acp_unknown_disconnect(&mut self, item_id: &str, detail: String) {
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::NeedsReconciliation;
			item.error = Some(detail);
		}
	}

	/// Whether `hold` belongs to a generation that was already resolved.
	pub(super) fn profile_hold_is_late(&self, hold: &ProfileHoldRecord) -> bool {
		self.resolved_profile_holds.iter().any(|resolved| {
			resolved.profile == hold.profile
				&& resolved.kind == hold.kind
				&& hold.hold_generation <= resolved.hold_generation
		})
	}

	fn record_resolved_hold(&mut self, hold: ProfileHoldRecord) {
		match self
			.resolved_profile_holds
			.iter_mut()
			.find(|resolved| resolved.profile == hold.profile && resolved.kind == hold.kind)
		{
			Some(resolved) => {
				resolved.hold_generation = resolved.hold_generation.max(hold.hold_generation);
			}
			None => self.resolved_profile_holds.push(ResolvedProfileHold {
				profile: hold.profile,
				kind: hold.kind,
				hold_generation: hold.hold_generation,
			}),
		}
	}

	/// Record a request about an external Operation with an unknown outcome.
	/// The item stops being runnable until every such request is answered.
	pub fn open_reconciliation(&mut self, item_id: &str, request: uuid::Uuid, reason: String) {
		if let Some(item) = self
			.items
			.get_mut(item_id)
			.filter(|item| !item.status.is_terminal())
		{
			item.unreconciled.insert(request);
			item.status = QueueItemStatus::NeedsReconciliation;
			item.error = Some(reason);
		}
	}

	/// The request was answered, or its Run ended. Returns whether it was open.
	pub fn close_reconciliation(&mut self, item_id: &str, request: uuid::Uuid) -> bool {
		let Some(item) = self.items.get_mut(item_id) else {
			return false;
		};
		if item.status.is_terminal() || !item.unreconciled.remove(&request) {
			return false;
		}
		if item.unreconciled.is_empty() {
			item.status = QueueItemStatus::Pending;
			item.error = None;
			self.leave_wait(item_id);
		}
		true
	}

	/// Continue the item when nothing it waits for is left. It returns to its
	/// own slot if it kept one, and otherwise asks for one like any other item.
	/// Returns whether it left the wait.
	fn leave_wait(&mut self, item_id: &str) -> bool {
		let Some(item) = self.items.get_mut(item_id) else {
			return false;
		};
		if item.status == QueueItemStatus::NeedsReconciliation {
			return false;
		}
		if !item.held_by_hold_ids.is_empty() {
			self.show_profile_wait(item_id);
			return false;
		}
		item.status = if std::mem::take(&mut item.keeps_slot) {
			QueueItemStatus::Running
		} else {
			QueueItemStatus::Pending
		};
		true
	}

	/// Show a waiting item by the first of its open holds, in kind order. An
	/// item that waits for no hold keeps its status, and so does one with an
	/// unreconciled Operation: a hold says nothing about that outcome.
	fn show_profile_wait(&mut self, item_id: &str) {
		let Some(item) = self.items.get_mut(item_id) else {
			return;
		};
		if item.status.is_terminal() || item.status == QueueItemStatus::NeedsReconciliation {
			return;
		}
		if let Some(hold) = self
			.profile_holds
			.iter()
			.filter(|hold| item.held_by_hold_ids.contains(&hold.hold_id))
			.min_by_key(|hold| hold.kind)
		{
			item.status = QueueItemStatus::from_hold_kind(hold.kind);
			item.error = Some(hold.reason.clone());
		}
	}

	/// Open a generation-scoped hold for `(hold.profile, hold.kind)`, or join it.
	///
	/// Rejects generations that are stale or already resolved and conflicting
	/// `hold_id` assignments, and adds the hold to `item_id`. Items that wait for
	/// no hold keep running. A newer generation says that the older one was
	/// resolved, but not how: its items keep waiting for that resolution, which is
	/// on its way, so a refusal is never replaced by a later release. Returns
	/// `true` only when a new hold was inserted.
	pub fn open_profile_hold(&mut self, hold: ProfileHoldRecord, item_id: Option<&str>) -> bool {
		if self.stopped || self.profile_hold_is_late(&hold) {
			return false;
		}
		if self.profile_holds.iter().any(|h| {
			h.hold_id == hold.hold_id && (h.profile != hold.profile || h.kind != hold.kind)
		}) {
			return false;
		}
		let hold_id = hold.hold_id;
		let newest = self
			.profile_holds
			.iter()
			.filter(|h| h.profile == hold.profile && h.kind == hold.kind)
			.map(|h| (h.hold_generation, h.hold_id))
			.max_by_key(|(generation, _)| *generation);
		let is_new = match newest {
			Some((generation, _)) if hold.hold_generation < generation => return false,
			Some((generation, id)) if hold.hold_generation == generation => {
				if id != hold_id {
					return false;
				}
				false
			}
			_ => true,
		};
		if is_new {
			for old in self.older_holds(&hold) {
				self.drop_unused_hold(old);
			}
			self.profile_holds.push(hold);
		}
		if let Some(item) = item_id
			.and_then(|id| self.items.get_mut(id))
			.filter(|item| !item.status.is_terminal())
		{
			item.held_by_hold_ids.insert(hold_id);
			let id = item.item_id.clone();
			self.show_profile_wait(&id);
		}
		is_new
	}

	/// The open holds of the same profile and kind with a lower generation.
	pub(super) fn older_holds(&self, hold: &ProfileHoldRecord) -> Vec<uuid::Uuid> {
		self.profile_holds
			.iter()
			.filter(|old| {
				old.profile == hold.profile
					&& old.kind == hold.kind
					&& old.hold_generation < hold.hold_generation
			})
			.map(|old| old.hold_id)
			.collect()
	}

	/// `item_id` tried again and no longer waits for `hold_id`.
	pub(super) fn leave_older_hold(&mut self, item_id: &str, hold_id: uuid::Uuid) {
		if let Some(item) = self.items.get_mut(item_id) {
			item.held_by_hold_ids.remove(&hold_id);
		}
		self.show_profile_wait(item_id);
		self.drop_unused_hold(hold_id);
	}

	fn drop_unused_hold(&mut self, hold_id: uuid::Uuid) {
		let used = |id: &uuid::Uuid| self.items.values().any(|i| i.held_by_hold_ids.contains(id));
		self.profile_holds
			.retain(|hold| hold.hold_id != hold_id || used(&hold.hold_id));
	}

	/// The last item that waited for a hold ended, so nothing tells this queue how
	/// the hold is resolved. An item that tries the account joins the hold again.
	pub(super) fn drop_idle_holds(&mut self) {
		let used = |id: &uuid::Uuid| self.items.values().any(|i| i.held_by_hold_ids.contains(id));
		self.profile_holds.retain(|hold| used(&hold.hold_id));
	}

	/// Let `item_id` try the account while the hold stays open for the others.
	/// The item joins the same hold again if the account still refuses.
	pub fn try_profile_hold(
		&mut self,
		hold_id: uuid::Uuid,
		hold_generation: u64,
		item_id: &str,
	) -> bool {
		if self.stopped
			|| !self
				.profile_holds
				.iter()
				.any(|h| h.hold_id == hold_id && h.hold_generation == hold_generation)
		{
			return false;
		}
		if !self.items.get_mut(item_id).is_some_and(|item| {
			!item.status.is_terminal() && item.held_by_hold_ids.remove(&hold_id)
		}) {
			return false;
		}
		self.leave_wait(item_id);
		true
	}

	/// Resolve a profile hold fenced strictly on both `hold_id` and `hold_generation`.
	/// Stale or mismatched resolutions are no-ops (`applied == false`).
	pub fn resolve_profile_hold(
		&mut self,
		hold_id: uuid::Uuid,
		hold_generation: u64,
		resolution: &ProfileHoldResolution,
	) -> ProfileHoldReleaseEffect {
		let Some(idx) = self
			.profile_holds
			.iter()
			.position(|h| h.hold_id == hold_id && h.hold_generation == hold_generation)
		else {
			return ProfileHoldReleaseEffect::default();
		};
		// A trial names one item, so it goes through `try_profile_hold`.
		if matches!(resolution, ProfileHoldResolution::Trial { .. }) {
			return ProfileHoldReleaseEffect::default();
		}
		let mut effect = ProfileHoldReleaseEffect {
			applied: true,
			..ProfileHoldReleaseEffect::default()
		};
		let linked: Vec<String> = self
			.items
			.values()
			.filter(|item| !item.status.is_terminal() && item.held_by_hold_ids.contains(&hold_id))
			.map(|item| item.item_id.clone())
			.collect();
		if let ProfileHoldResolution::Expired { reason } = resolution {
			self.profile_holds[idx].expired = true;
			self.profile_holds[idx].reason.clone_from(reason);
			for id in &linked {
				self.show_profile_wait(id);
			}
			effect.expired_items = linked;
			return effect;
		}
		let resolved = self.profile_holds.remove(idx);
		self.record_resolved_hold(resolved);
		for id in linked {
			let Some(item) = self.items.get_mut(&id) else {
				continue;
			};
			match resolution {
				ProfileHoldResolution::Declined { reason } => {
					item.clear_waits();
					item.status = QueueItemStatus::Failed;
					item.error = Some(reason.clone());
					effect.failed_items.push(id);
				}
				_ => {
					item.held_by_hold_ids.remove(&hold_id);
					if self.leave_wait(&id) {
						effect.released_items.push(id);
					}
				}
			}
		}
		effect
	}

	pub fn resume_after_sign_in(&mut self) {
		self.sign_in_hold = None;
		self.release_legacy_waits();
	}

	pub fn resume_after_outage(&mut self) {
		self.outage_hold = None;
		self.release_legacy_waits();
	}

	/// The two legacy holds share one item status, so items wait until both are
	/// gone. A profile hold elsewhere in the queue keeps only its own items.
	fn release_legacy_waits(&mut self) {
		if self.sign_in_hold.is_some() || self.outage_hold.is_some() {
			return;
		}
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::WaitingOutage && item.held_by_hold_ids.is_empty() {
				item.status = QueueItemStatus::Pending;
				item.sign_in_scope = None;
				item.outage_scope = None;
			}
		}
	}

	/// Scoped ADR 0187 / ADR 0227 §6 release targeting one exact `(dependency_scope, item, attempt, generation)`.
	/// Leaves every other `WaitingOutage` item untouched.
	pub fn resume_after_outage_scoped(
		&mut self,
		dependency_scope: &str,
		item_id: &str,
		attempt: u32,
		generation: u64,
		continuation: OutageContinuation,
	) -> Result<(), &'static str> {
		let item = self.items.get_mut(item_id).ok_or("unknown_item")?;
		if item.status.is_terminal() {
			return Err("ended");
		}
		if item.status != QueueItemStatus::WaitingOutage || item.attempts != attempt {
			return Err("stale_holder");
		}
		let matches_scope = item.outage_scope.as_ref().is_some_and(|s| {
			s.dependency_scope == dependency_scope
				&& s.attempt == attempt
				&& s.generation == generation
		});
		if !matches_scope {
			return Err("stale_holder");
		}
		item.status = QueueItemStatus::Pending;
		item.outage_scope = None;
		item.outage_continuation = Some(continuation);
		let others_held_on_scope = self.items.values().any(|other| {
			other.status == QueueItemStatus::WaitingOutage
				&& other
					.outage_scope
					.as_ref()
					.is_some_and(|s| s.dependency_scope == dependency_scope)
		});
		if !others_held_on_scope
			&& self
				.outage_hold
				.as_ref()
				.is_some_and(|h| h.dependency_scope == dependency_scope)
		{
			self.outage_hold = None;
		}
		Ok(())
	}

	/// Close the queue: nothing new is enqueued or dispatched, and every
	/// unsettled item reads cancelled. A Flow stop, a Card stop and a cancelled
	/// Conductor Run all close queues this way (#1408, #1396). Returns the child
	/// Task IDs of the items that were under way, whose Runs the host cancels.
	/// A Breaker Hold's failed items stay failed: closing makes them final.
	pub fn close(&mut self, reason: &str) -> Vec<uuid::Uuid> {
		self.stopped = true;
		if let Some(gate) = &mut self.pilot_gate {
			gate.close();
		}
		let mut running_tasks = Vec::new();
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::Pending {
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
			} else if matches!(
				item.status,
				QueueItemStatus::Running
					| QueueItemStatus::WaitingSignIn
					| QueueItemStatus::WaitingApiKey
					| QueueItemStatus::WaitingOutage
					| QueueItemStatus::NeedsReconciliation
			) {
				if let Some(task_id) = item.child_task_id {
					running_tasks.push(task_id);
				}
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
				item.clear_waits();
			}
		}
		running_tasks
	}

	pub fn wave_complete(&self, wave: &str) -> bool {
		let mut seen = false;
		for item in self.items.values().filter(|i| i.wave == wave) {
			seen = true;
			if !item.status.is_terminal() || self.held(&item.item_id) {
				return false;
			}
		}
		seen
	}

	pub fn manifest(&self, wave: &str) -> AggregatedManifest {
		let mut completed = 0;
		let mut failed = 0;
		let mut fold_conflicts = 0;
		let mut cancelled = 0;
		let mut entries = Vec::new();
		for item in self.items.values().filter(|i| i.wave == wave) {
			match item.status {
				QueueItemStatus::Completed => completed += 1,
				QueueItemStatus::Failed => failed += 1,
				QueueItemStatus::FoldConflict => fold_conflicts += 1,
				QueueItemStatus::Cancelled => cancelled += 1,
				_ => {}
			}
			entries.push(item.to_manifest_entry());
		}
		AggregatedManifest {
			queue: self.queue.clone(),
			wave: wave.into(),
			total: entries.len(),
			completed,
			failed,
			fold_conflicts,
			cancelled,
			circuit_broken: self.circuit_breaker.hold.is_some(),
			circuit_breaker_reason: self.circuit_breaker.hold.as_ref().map(|hold| {
				format!(
					"Circuit breaker tripped after {} consecutive initial failures.",
					hold.failed_items.len()
				)
			}),
			items: entries,
		}
	}

	/// What holds an unstarted item besides the queue as a whole, for its Card.
	fn hold_reason(&self, item_id: &str, now: DateTime<Utc>) -> Option<&'static str> {
		if self.taint_held.contains(item_id) {
			return Some("Held by a Deliverable Taint on its input");
		}
		match self.pilot_admission(item_id, now)? {
			QueueAdmissionDecision::HoldWaitingForPilot { .. }
			| QueueAdmissionDecision::HoldForPilotRepair { .. }
			| QueueAdmissionDecision::HoldUnverifiable { .. } => {
				Some("Waiting for the pilot sample to be verified")
			}
			QueueAdmissionDecision::RequireIntervention { .. } => {
				Some("The Pilot Gate waits for a decision")
			}
			QueueAdmissionDecision::Admit(_)
			| QueueAdmissionDecision::QueueClosed
			| QueueAdmissionDecision::HeldByBreaker
			| QueueAdmissionDecision::HeldByTaint => None,
		}
	}

	pub fn summary(&self) -> WorkQueueSummary {
		let now = Utc::now();
		let mut pending = 0;
		let mut running = 0;
		let mut waiting_outage = 0;
		let mut completed = 0;
		let mut failed = 0;
		let mut fold_conflicts = 0;
		let mut cancelled = 0;
		let mut items = Vec::with_capacity(self.items.len());
		for item in self.items.values() {
			match item.status {
				QueueItemStatus::Pending => pending += 1,
				QueueItemStatus::Running => running += 1,
				QueueItemStatus::WaitingSignIn
				| QueueItemStatus::WaitingApiKey
				| QueueItemStatus::WaitingOutage
				| QueueItemStatus::NeedsReconciliation => waiting_outage += 1,
				QueueItemStatus::Completed => completed += 1,
				QueueItemStatus::Failed => failed += 1,
				QueueItemStatus::FoldConflict => fold_conflicts += 1,
				QueueItemStatus::Cancelled => cancelled += 1,
			}
			let mut entry = item.to_manifest_entry();
			if item.status == QueueItemStatus::Pending && entry.wait_reason.is_none() {
				entry.wait_reason = self.hold_reason(&item.item_id, now).map(Into::into);
			}
			items.push(entry);
		}
		WorkQueueSummary {
			capacity_waiting: false,
			queue: self.queue.clone(),
			current_wave: self.current_wave.clone(),
			total: self.items.len(),
			pending,
			running,
			waiting_outage,
			completed,
			failed,
			fold_conflicts,
			cancelled,
			current_concurrency: self.scaler.effective_limit(),
			max_concurrency: self.scaler.max_concurrency,
			circuit_broken: self.breaker_hold().is_some(),
			intervention_hold: (self.intervention_hold.held
				|| self.intervention_hold.consecutive_system_interventions > 0)
				.then(|| self.intervention_hold.clone()),
			breaker_hold: self.breaker_hold(),
			pilot: self
				.pilot_gate
				.as_ref()
				.filter(|_| !self.stopped)
				.and_then(PilotGate::view),
			sign_in_hold: self.sign_in_hold.clone(),
			outage_hold: self.outage_hold.clone(),
			profile_holds: self.profile_holds.clone(),
			evidence_gates_retired: false,
			items,
		}
	}
}

impl QueueItemRecord {
	/// Forget everything the item waited for, because it left the wait.
	pub(super) fn clear_waits(&mut self) {
		self.held_by_hold_ids.clear();
		self.unreconciled.clear();
		self.keeps_slot = false;
		self.slot_parked = false;
		self.resume_authorized = false;
		self.parked_intervention_id = None;
		self.parked_intervention_generation = None;
		self.parked_intervention_kind = None;
	}

	/// Whether the item occupies a slot: it runs, or it waits while one of its
	/// Participants still works.
	fn holds_slot(&self) -> bool {
		self.status == QueueItemStatus::Running || (self.keeps_slot && !self.status.is_terminal())
	}

	/// Whether the item waits for a profile hold or for a reconciliation.
	pub(super) fn parked(&self) -> bool {
		!self.status.is_terminal()
			&& (!self.held_by_hold_ids.is_empty() || !self.unreconciled.is_empty())
	}

	pub fn to_manifest_entry(&self) -> ManifestEntry {
		ManifestEntry {
			deliveries: Vec::new(),
			follow_ups: Vec::new(),
			wave_name: self.wave_name.clone(),
			attempts: self.attempts,
			wait_reason: if self.judgment_hold && !self.status.is_terminal() {
				Some("Judgment Hold".into())
			} else if self.awaiting_correction && !self.status.is_terminal() {
				Some("Waiting for a corrective Back Pass".into())
			} else if self.slot_parked && !self.status.is_terminal() {
				Some(if self.resume_authorized {
					"Resume authorized; awaiting Work Queue slot re-admission".into()
				} else {
					"Paused pending Intervention (slot returned)".into()
				})
			} else if self.parked_intervention_id.is_some() && !self.status.is_terminal() {
				Some("Paused pending Intervention (slot retained)".into())
			} else {
				match self.status {
					QueueItemStatus::WaitingSignIn => {
						Some("Waiting for external agent sign-in".into())
					}
					QueueItemStatus::WaitingApiKey => {
						Some("Waiting for external agent API key".into())
					}
					QueueItemStatus::WaitingOutage if !self.held_by_hold_ids.is_empty() => {
						Some("Waiting for external agent allowance outage".into())
					}
					_ => None,
				}
			},
			revision: None,
			participants: Vec::new(),
			history: Vec::new(),
			topology: None,
			item_id: self.item_id.clone(),
			wave: self.wave.clone(),
			status: self.status,
			output_dir: self.output_dir.clone(),
			child_task_id: self.child_task_id,
			summary: self.summary.clone(),
			error: self.error.clone(),
			acp: self.acp.clone(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settlement::{
		AttemptEnd, AttemptId, CheckFinding, DeliverableBinding, DeliverableId, GateOperator,
		GateOperatorKind, NonEmptyReason, PilotDelivery, PilotEndpoints, PilotGateConfig,
		PilotGateStatus, PilotInterventionReason, PilotVerificationOutcome, Sha256Digest,
		UnverifiableReason, VerificationAuthority,
	};
	use crate::topology::team::deadlock::WaitNode;

	fn spec(id: &str) -> QueueItemSpec {
		QueueItemSpec {
			item_id: id.into(),
			instruction: format!("Analyze {id}"),
			inputs: vec![crate::topology::QueueItemInputValue::Text(format!(
				"docs/{id}.pdf"
			))],
			completion_criteria: Some("Verified markdown report".into()),
			evidence_requirements: vec![],
		}
	}

	#[test]
	fn judgment_hold_never_redispatches_work_or_strands_a_healthy_sibling() {
		let mut queue = WorkQueueState::new("ocr", Some(1));
		let (wave, _) = queue
			.enqueue_wave("reader", None, vec![spec("a"), spec("b")])
			.unwrap();
		assert_eq!(queue.next_dispatch_batch(admit(t(0))), ["a"]);
		let item = queue.items.get_mut("a").unwrap();
		item.status = QueueItemStatus::Pending;
		item.judgment_hold = true;
		let mut restored: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&queue).unwrap()).unwrap();
		assert_eq!(restored.running_count(), 0);
		assert_eq!(restored.runnable_count(), 1);
		assert_eq!(restored.next_dispatch_batch(admit(t(1))), ["b"]);
		restored.record_success("b", Some("verified".into()), None);
		assert!(!restored.wave_complete(&wave));
		assert!(restored.next_dispatch_batch(admit(t(2))).is_empty());
		assert_eq!(restored.items["a"].attempts, 1);
		assert_eq!(
			restored.items["a"]
				.to_manifest_entry()
				.wait_reason
				.as_deref(),
			Some("Judgment Hold")
		);
	}

	#[test]
	fn corrective_wait_releases_its_slot_without_completing_the_wave() {
		let mut queue = WorkQueueState::new("review", Some(1));
		let (wave, _) = queue
			.enqueue_wave("reviewer", None, vec![spec("a"), spec("b")])
			.unwrap();
		assert_eq!(queue.next_dispatch_batch(admit(t(0))), ["a"]);
		let item = queue.items.get_mut("a").unwrap();
		item.status = QueueItemStatus::Pending;
		item.awaiting_correction = true;
		let mut restored: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&queue).unwrap()).unwrap();
		assert_eq!(restored.running_count(), 0);
		assert_eq!(restored.runnable_count(), 1);
		assert_eq!(restored.next_dispatch_batch(admit(t(1))), ["b"]);
		restored.record_success("b", Some("verified".into()), None);
		assert!(!restored.wave_complete(&wave));
		assert!(restored.next_dispatch_batch(admit(t(2))).is_empty());
		restored.items.get_mut("a").unwrap().awaiting_correction = false;
		assert_eq!(restored.next_dispatch_batch(admit(t(3))), ["a"]);
	}

	#[test]
	fn enqueued_items_remember_the_task_whose_layer_they_start_from() {
		// Arrange
		let mut q = WorkQueueState::new("issue-deep-dive", None);
		let (_, added) = q
			.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		let (_, sourced) = q.enqueue_wave("worker", None, vec![spec("c")]).unwrap();
		let hub = uuid::Uuid::new_v4();
		// Act
		q.set_source_task(&sourced, hub);
		// Assert
		assert_eq!(q.items["c"].source_task_id, Some(hub));
		assert!(added.iter().all(|id| q.items[id].source_task_id.is_none()));
		let saved = serde_json::to_value(&q).unwrap();
		let restored: WorkQueueState = serde_json::from_value(saved).unwrap();
		assert_eq!(restored.items["c"].source_task_id, Some(hub));
	}

	#[test]
	fn the_item_task_thread_assigns_the_item_output_folder() {
		let mut q = WorkQueueState::new("slide-sections", None);
		q.enqueue_wave("worker", None, vec![spec("ch-01")]).unwrap();
		assert_eq!(q.items["ch-01"].output_dir, "");
		let thread = uuid::Uuid::from_u128(7);
		q.bind_child_task("ch-01", uuid::Uuid::from_u128(1), Some(thread));
		assert_eq!(
			q.items["ch-01"].output_dir,
			format!("/work/threads/{thread}/queues/slide-sections/ch-01/")
		);
		let path = q.items["ch-01"]
			.output_dir
			.trim_start_matches("/work/")
			.to_owned()
			+ "ocr.md";
		assert!(
			crate::scratch::fold::FoldScope::new(thread, None, std::iter::empty()).includes(&path)
		);
		for bad in ["../escape", "a/b"] {
			assert!(
				q.enqueue_wave("worker", None, vec![spec(bad)]).is_err(),
				"{bad}"
			);
		}
		assert!(
			WorkQueueState::new("BadQueue", None)
				.enqueue_wave("worker", None, vec![spec("ch-01")])
				.is_err()
		);
	}

	fn t(secs: i64) -> DateTime<Utc> {
		DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
	}

	fn full(responses: u32) -> ScalingSignals {
		ScalingSignals {
			responses,
			congestion: None,
			window_full: true,
		}
	}

	fn congested(retry_after_until: Option<DateTime<Utc>>) -> ScalingSignals {
		ScalingSignals {
			responses: 0,
			congestion: Some(Congestion {
				kind: CongestionKind::Throttle,
				retry_after_until,
			}),
			window_full: true,
		}
	}

	fn admit(now: DateTime<Utc>) -> DispatchAdmission {
		DispatchAdmission {
			budget_refused: false,
			capacity_waiting: false,
			now,
		}
	}

	#[test]
	fn scaler_starts_at_four_and_clamps_to_the_cap() {
		assert_eq!(AimdScaler::from_limit(None).effective_limit(), 4);
		assert_eq!(AimdScaler::from_limit(Some(2)).effective_limit(), 2);
		assert_eq!(AimdScaler::from_limit(Some(100)).effective_limit(), 4);
		assert_eq!(AimdScaler::from_limit(None).ssthresh, None);
		let mut scaler = AimdScaler::from_limit(None);
		scaler.set_max_concurrency(Some(1));
		assert_eq!(scaler.effective_limit(), 1);
	}

	#[test]
	fn scaler_doubles_once_per_evaluation_however_many_responses_arrive() {
		let mut scaler = AimdScaler::from_limit(None);
		let change = scaler.evaluate(full(100), t(0));
		assert_eq!(
			change,
			ScalingChange::Increased {
				from: 4,
				to: 8,
				slow_start: true
			}
		);
		assert_eq!(scaler.current_limit, 8);
		// Excess responses are dropped, not carried into the next round.
		assert_eq!(scaler.responses_in_round, 0);
		scaler.evaluate(full(3), t(1));
		assert_eq!(scaler.current_limit, 8);
		scaler.evaluate(full(5), t(2));
		assert_eq!(scaler.current_limit, 16);
	}

	#[test]
	fn scaler_grows_by_one_after_the_first_congestion() {
		let mut scaler = AimdScaler::from_limit(None);
		scaler.evaluate(full(4), t(0));
		assert_eq!(scaler.current_limit, 8);
		let change = scaler.evaluate(congested(None), t(1));
		assert_eq!(
			change,
			ScalingChange::Decreased {
				from: 8,
				to: 4,
				kind: CongestionKind::Throttle
			}
		);
		assert_eq!(scaler.ssthresh, Some(4));
		scaler.evaluate(full(4), t(2));
		assert_eq!(scaler.current_limit, 5);
		scaler.evaluate(full(5), t(3));
		assert_eq!(scaler.current_limit, 6);
	}

	#[test]
	fn scaler_halves_once_per_holdoff_and_retry_after_extends_it() {
		let mut scaler = AimdScaler::from_limit(None);
		scaler.evaluate(full(4), t(0));
		scaler.evaluate(full(8), t(1));
		assert_eq!(scaler.current_limit, 16);
		scaler.evaluate(congested(None), t(2));
		assert_eq!(scaler.current_limit, 8);
		// Inside the 30 s holdoff a second signal does not halve again.
		assert_eq!(
			scaler.evaluate(congested(None), t(20)),
			ScalingChange::Unchanged
		);
		assert_eq!(scaler.current_limit, 8);
		scaler.evaluate(congested(None), t(33));
		assert_eq!(scaler.current_limit, 4);
		// Retry-After longer than 30 s stretches the holdoff.
		scaler.evaluate(congested(Some(t(33 + 90))), t(64));
		assert_eq!(scaler.current_limit, 2);
		assert_eq!(scaler.decrease_holdoff_until, Some(t(33 + 90)));
		scaler.evaluate(congested(None), t(100));
		assert_eq!(scaler.current_limit, 2);
		scaler.evaluate(congested(None), t(124));
		assert_eq!(scaler.current_limit, 1);
		scaler.evaluate(congested(None), t(200));
		assert_eq!(scaler.current_limit, 1);
	}

	#[test]
	fn dispatch_is_held_until_retry_after_even_inside_the_holdoff() {
		let mut q = WorkQueueState::new("q", None);
		// Four runnable items keep the start at 4, so one Throttle halves it to 2.
		q.enqueue_wave(
			"worker",
			None,
			vec![spec("a"), spec("b"), spec("c"), spec("d")],
		)
		.unwrap();
		q.evaluate(congested(Some(t(120))), t(0));
		assert!(q.next_dispatch_batch(admit(t(119))).is_empty());
		assert_eq!(q.next_dispatch_batch(admit(t(120))).len(), 2);
		// A second signal inside the holdoff still extends the dispatch hold.
		q.evaluate(congested(Some(t(300))), t(10));
		assert_eq!(q.scaler.dispatch_hold_until, Some(t(300)));
		assert_eq!(q.scaler.current_limit, 2);
	}

	#[test]
	fn scaler_does_not_grow_while_the_window_is_not_full() {
		let mut scaler = AimdScaler::from_limit(None);
		let quiet = ScalingSignals {
			responses: 50,
			congestion: None,
			window_full: false,
		};
		for i in 0..5 {
			assert_eq!(scaler.evaluate(quiet, t(i * 100)), ScalingChange::Unchanged);
		}
		assert_eq!(scaler.current_limit, 4);
		assert_eq!(scaler.responses_in_round, 0);
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave(
			"worker",
			None,
			(0..6).map(|i| spec(&format!("i{i}"))).collect(),
		)
		.unwrap();
		assert!(!q.window_full());
		q.next_dispatch_batch(admit(t(0)));
		assert!(q.window_full());
	}

	#[test]
	fn a_missed_evaluation_gap_is_not_a_quiet_round() {
		// Arrange: a round opened at t(0); passes failed until t(1260).
		let gap = chrono::Duration::seconds(15);
		let mut scaler = AimdScaler::from_limit(None);
		scaler.evaluate(full(0), t(0));
		// Act
		scaler.restart_round_after_gap(Some(t(5)), gap, t(1260));
		let change = scaler.evaluate(full(0), t(1260));
		// Assert
		assert_eq!(change, ScalingChange::Unchanged);
		assert_eq!(scaler.current_limit, 4);
		// An observed quiet round after the restart still grows.
		scaler.restart_round_after_gap(Some(t(1315)), gap, t(1320));
		scaler.evaluate(full(0), t(1320));
		assert_eq!(scaler.current_limit, 8);
	}

	#[test]
	fn a_short_gap_keeps_the_round_and_congestion_after_a_gap_still_halves() {
		// Arrange
		let gap = chrono::Duration::seconds(15);
		let mut scaler = AimdScaler::from_limit(None);
		scaler.evaluate(full(0), t(0));
		// Act / Assert: within the gap the round is kept and grows.
		scaler.restart_round_after_gap(Some(t(55)), gap, t(60));
		scaler.evaluate(full(0), t(60));
		assert_eq!(scaler.current_limit, 8);
		// Congestion after a long gap still halves.
		scaler.restart_round_after_gap(Some(t(60)), gap, t(1000));
		let change = scaler.evaluate(congested(None), t(1000));
		assert_eq!(
			change,
			ScalingChange::Decreased {
				from: 8,
				to: 4,
				kind: CongestionKind::Throttle
			}
		);
		assert_eq!(scaler.current_limit, 4);
	}

	#[test]
	fn a_quiet_full_round_completes_after_sixty_seconds() {
		let mut scaler = AimdScaler::from_limit(None);
		scaler.evaluate(full(1), t(0));
		assert_eq!(scaler.current_limit, 4);
		scaler.evaluate(full(0), t(59));
		assert_eq!(scaler.current_limit, 4);
		scaler.evaluate(full(0), t(60));
		assert_eq!(scaler.current_limit, 8);
	}

	#[test]
	fn growth_never_passes_the_persons_cap() {
		let mut scaler = AimdScaler::from_limit(Some(6));
		scaler.evaluate(full(4), t(0));
		assert_eq!(scaler.current_limit, 6);
		scaler.evaluate(full(6), t(1));
		assert_eq!(scaler.current_limit, 6);
	}

	#[test]
	fn capacity_wait_and_budget_refusal_block_dispatch() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		let mut admission = admit(t(0));
		admission.capacity_waiting = true;
		assert!(q.next_dispatch_batch(admission).is_empty());
		admission.capacity_waiting = false;
		admission.budget_refused = true;
		assert!(q.next_dispatch_batch(admission).is_empty());
		assert_eq!(q.next_dispatch_batch(admit(t(0))), vec!["a"]);
	}

	#[test]
	fn a_capacity_return_requeues_without_a_retry_or_a_circuit_break() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		let batch = q.next_dispatch_batch(admit(t(0)));
		assert_eq!(batch, vec!["a", "b"]);
		let child = uuid::Uuid::new_v4();
		q.bind_child_task("a", child, None);
		q.items.get_mut("a").unwrap().pass = Some(QueuePass {
			choice: Some(crate::topology::team::LoopChoice::Continue),
			content: "Revise".into(),
		});
		for returns in 1..=6 {
			q.record_capacity_return("a");
			assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
			assert_eq!(q.items["a"].error.as_deref(), Some("capacity"));
			assert_eq!(q.items["a"].child_task_id, None);
			assert_eq!(q.items["a"].attempts, 0);
			assert_eq!(q.items["a"].capacity_returns, returns);
			assert!(q.items["a"].pass.is_none());
			assert!(q.circuit_breaker.hold.is_none());
			// The next dispatch is a real attempt, and it gets a fresh Task.
			assert_eq!(q.next_dispatch_batch(admit(t(0))), vec!["a"]);
			assert_eq!(q.items["a"].attempts, 1);
		}
		assert_eq!(q.items["b"].status, QueueItemStatus::Running);
	}

	#[test]
	fn item_outcomes_leave_the_concurrency_limit_alone() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave(
			"worker",
			None,
			(0..4).map(|i| spec(&format!("i{i}"))).collect(),
		)
		.unwrap();
		let batch = q.next_dispatch_batch(admit(t(0)));
		assert_eq!(batch.len(), 4);
		q.record_success("i0", None, None);
		q.record_success("i1", None, None);
		q.record_transient_failure("i2", "429".into());
		assert_eq!(q.scaler.current_limit, 4);
		assert_eq!(q.items["i2"].status, QueueItemStatus::Pending);
		assert_eq!(q.circuit_breaker.successes, 2);
	}

	#[test]
	fn identical_wave_names_do_not_merge_submissions_after_restore() {
		let mut q = WorkQueueState::new("ocr", None);
		let entries = BTreeSet::from(["left".to_string(), "right".to_string()]);
		let name = Some("proof".to_string());
		let (first, _) = q
			.enqueue_entries(entries.clone(), name.clone(), vec![spec("p1")])
			.unwrap();
		let (second, _) = q
			.enqueue_entries(entries.clone(), name, vec![spec("p2")])
			.unwrap();
		let mut restored: WorkQueueState =
			serde_json::from_value(serde_json::to_value(q).unwrap()).unwrap();
		restored.next_dispatch_batch(admit(t(0)));
		restored.record_success("p2", Some("second page".into()), None);
		assert!(restored.wave_complete(&second));
		assert!(!restored.wave_complete(&first));
		assert_eq!(restored.items["p2"].entries, entries);
		let result = restored.manifest(&second);
		assert_eq!(result.total, 1);
		assert_eq!(result.items[0].item_id, "p2");
		assert_eq!(result.items[0].wave_name.as_deref(), Some("proof"));
	}

	#[test]
	fn duplicate_in_batch_does_not_consume_the_first_submission() {
		let mut q = WorkQueueState::new("ocr", None);
		assert!(
			q.enqueue_wave("reader", None, vec![spec("p1"), spec("p1")])
				.is_err()
		);
		assert_eq!(q.summary().total, 0);
		assert!(q.current_wave.is_none());
		q.enqueue_wave("reader", None, vec![spec("p1"), spec("p2")])
			.unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))).len(), 2);
	}

	#[test]
	fn multi_wave_best_effort_and_fold_conflict_preserve_siblings() {
		let mut q = WorkQueueState::new("issue-deep-dive", None);
		let (w1, _) = q
			.enqueue_wave(
				"worker",
				Some("wave-1".into()),
				vec![spec("issue-1"), spec("issue-2"), spec("issue-3")],
			)
			.unwrap();
		assert_eq!(
			q.items.values().next().unwrap().wave_name.as_deref(),
			Some("wave-1")
		);
		let batch = q.next_dispatch_batch(admit(t(0)));
		assert_eq!(batch, vec!["issue-1", "issue-2", "issue-3"]);
		q.record_success("issue-1", Some("ok".into()), None);
		q.record_logical_failure("issue-2", "corrupt pdf".into());
		let batch2 = q.next_dispatch_batch(admit(t(0)));
		assert!(batch2.is_empty());
		q.record_fold_conflict("issue-3", "shared path collision".into());
		assert!(q.wave_complete(&w1));
		let manifest = q.manifest(&w1);
		assert_eq!(manifest.completed, 1);
		assert_eq!(manifest.failed, 1);
		assert_eq!(manifest.fold_conflicts, 1);
		assert!(!manifest.circuit_broken);

		// Wave 2 enqueued by hub after reviewing Wave 1
		let (w2, _) = q
			.enqueue_wave("worker", Some("wave-2".into()), vec![spec("sku-deep-dive")])
			.unwrap();
		assert_ne!(w1, w2);
		assert!(!q.wave_complete(&w2));
	}

	/// An eight-item wave whose last five items fail as their own Tasks, which
	/// trips the breaker. `doc-01` to `doc-03` stay fresh and Pending.
	fn held_queue() -> WorkQueueState {
		let mut q = WorkQueueState::new("ingest-docs", None);
		let items = (1..=8).map(|i| spec(&format!("doc-{i:02}"))).collect();
		q.enqueue_wave("worker", None, items).unwrap();
		fail_last_five(&mut q, "bad schema");
		q
	}

	fn fail_last_five(q: &mut WorkQueueState, error: &str) {
		for i in 4..=8 {
			let id = format!("doc-{i:02}");
			q.items.get_mut(&id).unwrap().status = QueueItemStatus::Running;
			q.bind_child_task(&id, uuid::Uuid::from_u128(i), None);
			assert_eq!(q.record_logical_failure(&id, error.into()), i == 8, "{id}");
		}
	}

	#[test]
	fn initial_consecutive_failures_hold_the_queue_without_cancelling_it() {
		let mut q = held_queue();
		let wave = q.current_wave.clone().unwrap();
		let hold = q.breaker_hold().unwrap();
		assert_eq!(
			hold.failed_items,
			["doc-04", "doc-05", "doc-06", "doc-07", "doc-08"]
		);
		assert_eq!(hold.conductor_resumes_left, 2);
		assert!(!hold.person_required);
		assert_eq!(q.runnable_count(), 0);
		assert!(q.next_dispatch_batch(admit(t(0))).is_empty());
		assert_eq!(q.manifest(&wave).cancelled, 0);
		assert_eq!(q.items["doc-01"].status, QueueItemStatus::Pending);
		// The wave is not over while its failed items wait for a resume.
		for id in ["doc-01", "doc-02", "doc-03"] {
			q.items.get_mut(id).unwrap().status = QueueItemStatus::Cancelled;
		}
		assert!(!q.wave_complete(&wave));
		assert!(!q.record_logical_failure("doc-08", "replay".into()));
	}

	#[test]
	fn a_resume_retries_the_held_items_first_from_their_failed_tasks() {
		let mut q = held_queue();
		q.resume_breaker(BreakerResumer::Conductor).unwrap();
		assert!(q.breaker_hold().is_none());
		assert_eq!(q.circuit_breaker.conductor_resumes_left(), 1);
		let retried = &q.items["doc-06"];
		assert_eq!(retried.status, QueueItemStatus::Pending);
		assert_eq!(retried.retry_of, Some(uuid::Uuid::from_u128(6)));
		assert_eq!(retried.child_task_id, None);
		assert_eq!(retried.attempts, 0);
		q.scaler.set_max_concurrency(Some(2));
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["doc-04", "doc-05"]);
		assert_eq!(
			q.resume_breaker(BreakerResumer::Conductor),
			Err(ResumeRefusal::NotHeld)
		);
	}

	#[test]
	fn the_third_hold_waits_for_a_person() {
		let mut q = held_queue();
		for round in 1..=3 {
			if round > 1 {
				fail_last_five(&mut q, "again");
			}
			assert_eq!(q.circuit_breaker.trips, round);
			if round < 3 {
				q.resume_breaker(BreakerResumer::Conductor).unwrap();
			}
		}
		assert!(q.breaker_hold().unwrap().person_required);
		assert_eq!(
			q.resume_breaker(BreakerResumer::Conductor),
			Err(ResumeRefusal::PersonRequired)
		);
		q.resume_breaker(BreakerResumer::Person).unwrap();
		assert_eq!(q.runnable_count(), 8);
	}

	#[test]
	fn a_success_during_a_hold_resumes_it_without_a_conductor_resume() {
		let mut q = held_queue();
		q.items.get_mut("doc-01").unwrap().status = QueueItemStatus::Running;
		q.items.get_mut("doc-03").unwrap().status = QueueItemStatus::Running;
		assert!(!q.record_logical_failure("doc-03", "during the hold".into()));
		assert!(q.held("doc-03"));
		q.record_success("doc-01", None, None);
		assert!(q.breaker_hold().is_none());
		assert_eq!(q.circuit_breaker.conductor_resumes_left(), 2);
		assert_eq!(q.items["doc-03"].status, QueueItemStatus::Pending);
		assert_eq!(q.runnable_count(), 7);
	}

	fn fail(q: &mut WorkQueueState, id: &str) -> bool {
		q.items.get_mut(id).unwrap().status = QueueItemStatus::Running;
		q.record_logical_failure(id, "no output".into())
	}

	#[test]
	fn an_initial_failure_stays_open_until_the_queue_runs_dry() {
		let mut q = WorkQueueState::new("pages", None);
		let (first, _) = q
			.enqueue_wave(
				"reader",
				None,
				vec![spec("p-01"), spec("p-02"), spec("p-03")],
			)
			.unwrap();
		assert!(!fail(&mut q, "p-01"));
		// A hold may still retry it, so its wave waits.
		assert!(q.held("p-01"));
		assert!(!q.wave_complete(&first));
		fail(&mut q, "p-02");
		fail(&mut q, "p-03");
		assert!(q.held_items().is_empty());
		assert!(q.wave_complete(&first));
		// The failures of a queue that ran dry stay final: a later hold
		// holds only the new ones.
		q.enqueue_wave("reader", None, vec![spec("p-04"), spec("p-05")])
			.unwrap();
		assert!(!q.held("p-01"));
		assert!(!fail(&mut q, "p-04"));
		assert!(fail(&mut q, "p-05"));
		assert_eq!(q.breaker_hold().unwrap().failed_items, ["p-04", "p-05"]);
	}

	#[test]
	fn a_success_makes_earlier_initial_failures_final() {
		let mut q = WorkQueueState::new("pages", None);
		q.enqueue_wave(
			"reader",
			None,
			vec![spec("p-01"), spec("p-02"), spec("p-03")],
		)
		.unwrap();
		fail(&mut q, "p-01");
		q.items.get_mut("p-02").unwrap().status = QueueItemStatus::Running;
		q.record_success("p-02", None, None);
		assert!(!q.held("p-01"));
		assert_eq!(q.items["p-01"].status, QueueItemStatus::Failed);
		fail(&mut q, "p-03");
		assert!(q.held_items().is_empty());
	}

	#[test]
	fn closing_a_held_queue_makes_its_failures_final() {
		let mut q = held_queue();
		let wave = q.current_wave.clone().unwrap();
		q.close("Closed by a person");
		assert!(q.wave_complete(&wave));
		let manifest = q.manifest(&wave);
		assert_eq!((manifest.failed, manifest.cancelled), (5, 3));
		// The manifest still reports the hold; the queue no longer shows one.
		assert!(manifest.circuit_broken);
		let summary = q.summary();
		assert!(!summary.circuit_broken);
		assert!(summary.breaker_hold.is_none());
		assert_eq!(
			q.resume_breaker(BreakerResumer::Person),
			Err(ResumeRefusal::NotHeld)
		);
	}

	#[test]
	fn acp_sign_in_coalesces_and_allowance_parks_without_tripping_breaker() {
		let mut q = WorkQueueState::new("slide-sections", None);
		let items = (1..=6).map(|i| spec(&format!("ch-{i:02}"))).collect();
		q.enqueue_wave("worker", None, items).unwrap();
		let profile = AcpProfileKey {
			requester: "alice".into(),
			harness: "claude-code".into(),
		};
		// First sign-in emits prompt, second coalesces
		assert!(q.record_acp_sign_in_required("ch-01", profile.clone(), "req-1".into()));
		assert!(!q.record_acp_sign_in_required("ch-02", profile.clone(), "req-2".into()));
		assert_eq!(q.runnable_count(), 0);
		q.resume_after_sign_in();
		assert_eq!(q.runnable_count(), 6);

		// Allowance exhaustion parks via Shared Outage, never trips breaker, forbids metered fallback
		q.record_acp_allowance_exhausted(
			"ch-01",
			&profile,
			Some("2026-12-06T18:00:00Z".into()),
			"subscription window exhausted".into(),
		);
		assert!(q.circuit_breaker.hold.is_none());
		assert!(q.outage_hold.as_ref().unwrap().metered_fallback_forbidden);
		assert_eq!(q.runnable_count(), 0);
		q.resume_after_outage();
		assert_eq!(q.runnable_count(), 6);
	}

	#[test]
	fn a_retried_item_cannot_inherit_the_previous_childs_loop_decision() {
		let mut q = WorkQueueState::new("checks", None);
		q.enqueue_wave("review", None, vec![spec("draft")]).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["draft"]);
		let first = uuid::Uuid::new_v4();
		q.bind_child_task("draft", first, None);
		let pass = QueuePass {
			choice: Some(crate::topology::team::LoopChoice::Continue),
			content: "Revise".into(),
		};
		q.items.get_mut("draft").unwrap().pass = Some(pass.clone());
		q = serde_json::from_value(serde_json::to_value(q).unwrap()).unwrap();
		q.bind_child_task("draft", first, None);
		assert_eq!(q.items["draft"].pass, Some(pass));
		q.record_transient_failure("draft", "Disconnected".into());
		assert_eq!(q.next_dispatch_batch(admit(t(1))), ["draft"]);
		q.bind_child_task("draft", uuid::Uuid::new_v4(), None);
		assert!(q.items["draft"].pass.is_none());
	}

	#[test]
	fn close_cancels_pending_and_returns_running_child_tasks() {
		let mut q = WorkQueueState::new("slide-sections", None);
		q.enqueue_wave(
			"worker",
			None,
			vec![spec("ch-01"), spec("ch-02"), spec("ch-03")],
		)
		.unwrap();
		let batch = q.next_dispatch_batch(admit(t(0)));
		let t1 = uuid::Uuid::new_v4();
		let t2 = uuid::Uuid::new_v4();
		q.bind_child_task(&batch[0], t1, None);
		q.bind_child_task(&batch[1], t2, None);
		let running = q.close("User stopped flow");
		assert_eq!(running.len(), 2);
		assert!(running.contains(&t1) && running.contains(&t2));
		assert_eq!(q.manifest(q.current_wave.as_ref().unwrap()).cancelled, 3);
		// A closed queue dispatches and accepts nothing more.
		assert!(q.next_dispatch_batch(admit(t(0))).is_empty());
		assert_eq!(q.runnable_count(), 0);
		assert!(q.enqueue_wave("worker", None, vec![spec("ch-04")]).is_err());
	}
	#[test]
	fn the_start_is_lowered_to_the_runnable_count_of_the_first_wave() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		assert_eq!(q.scaler.effective_limit(), 2);
		q.enqueue_wave("worker", None, vec![spec("c"), spec("d"), spec("e")])
			.unwrap();
		assert_eq!(q.scaler.effective_limit(), 2, "only the start is lowered");
	}

	#[test]
	fn a_late_settlement_cannot_revive_a_cancelled_item() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		q.close("User stopped flow");
		q.record_success("a", Some("late".into()), None);
		q.record_transient_failure("b", "late".into());
		assert_eq!(q.manifest(q.current_wave.as_ref().unwrap()).cancelled, 2);
		assert_eq!(q.circuit_breaker.successes, 0);
		assert_eq!(q.runnable_count(), 0);
	}

	#[test]
	fn slot_parking_requires_all_four_invariants_and_gates_readmission() {
		let all_safe = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: true,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};
		for unsafe_case in [
			SlotParkingSafety {
				attempt_uniquely_identified: false,
				..all_safe
			},
			SlotParkingSafety {
				writer_fenced: false,
				..all_safe
			},
			SlotParkingSafety {
				side_effects_settled_or_fenced: false,
				..all_safe
			},
			SlotParkingSafety {
				cannot_double_count: false,
				..all_safe
			},
		] {
			let mut q = WorkQueueState::new("q", Some(1));
			q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
				.unwrap();
			assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a"]);
			let returned = q
				.park_for_intervention(
					"a",
					crate::intervention::Kind::ContextUnreducible,
					uuid::Uuid::new_v4(),
					1,
					"paused".into(),
					unsafe_case,
				)
				.unwrap();
			assert!(!returned);
			assert_eq!(q.running_count(), 1);
			assert!(!q.items["a"].slot_parked);
			assert!(q.next_dispatch_batch(admit(t(1))).is_empty());
		}

		// With all four invariants satisfied, slot returns without closing the wave;
		// sibling b occupies the slot, and a stays ineligible until Resume + Readmitted.
		let mut q = WorkQueueState::new("q", Some(1));
		let (wave, _) = q
			.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a"]);
		let id = uuid::Uuid::new_v4();
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::ContextUnreducible,
				id,
				1,
				"paused".into(),
				all_safe,
			)
			.unwrap()
		);
		assert_eq!(q.running_count(), 0);
		assert!(!q.wave_complete(&wave));
		assert!(q.is_ineligible_for_activation("a"));
		assert!(q.next_readmittable_item(admit(t(1))).is_none());
		assert_eq!(q.next_dispatch_batch(admit(t(1))), ["b"]);
		assert_eq!(q.running_count(), 1);

		// Resume authorization alone does NOT allocate a slot or bypass b occupying it.
		q.authorize_parked_resume("a", id, 1).unwrap();
		assert!(q.items["a"].resume_authorized);
		assert!(q.is_ineligible_for_activation("a"));
		assert!(q.next_readmittable_item(admit(t(2))).is_none());

		q.record_success("b", Some("done".into()), None);
		assert_eq!(q.next_readmittable_item(admit(t(3))).as_deref(), Some("a"));
		assert!(q.next_dispatch_batch(admit(t(3))).is_empty());
	}

	#[test]
	fn intervention_queue_hold_is_separate_from_failure_circuit_breaker() {
		let mut q = WorkQueueState::new("q", Some(4));
		let items = (1..=6).map(|i| spec(&format!("i{i}"))).collect();
		q.enqueue_wave("worker", None, items).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))).len(), 4);
		let safe = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: true,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};

		// Protected stops (human, safety, budget) never advance the system Intervention hold.
		for kind in [
			crate::intervention::Kind::ManualPause,
			crate::intervention::Kind::SafetyStop,
			crate::intervention::Kind::BudgetStop,
		] {
			q.intervention_hold.on_intervention(kind, "protected");
		}
		assert_eq!(q.intervention_hold.consecutive_system_interventions, 0);
		assert!(!q.intervention_hold.held);

		// 3 consecutive system Interventions hold new dispatches WITHOUT cancelling pending items.
		for idx in 1..=3 {
			let item_id = format!("i{idx}");
			assert!(
				q.park_for_intervention(
					&item_id,
					crate::intervention::Kind::ContextUnreducible,
					uuid::Uuid::new_v4(),
					1,
					"context unreducible".into(),
					safe,
				)
				.unwrap()
			);
		}
		assert!(q.intervention_hold.held);
		assert!(q.circuit_breaker.hold.is_none());
		assert_eq!(q.runnable_count(), 0);
		assert_eq!(q.items["i5"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["i6"].status, QueueItemStatus::Pending);

		// Progress resets streak when not held, and explicit clear lifts hold cleanly.
		q.clear_intervention_hold();
		assert!(!q.intervention_hold.held);
		assert_eq!(q.runnable_count(), 2);
		q.record_success("i4", Some("ok".into()), None);
		assert_eq!(q.intervention_hold.consecutive_system_interventions, 0);
	}

	#[test]
	fn sign_in_and_scoped_outage_holds_never_cross_reset_items() {
		let mut q = WorkQueueState::new("acp", Some(3));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b"), spec("c")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		let alice = AcpProfileKey {
			requester: "alice".into(),
			harness: "claude_code".into(),
		};
		let bob = AcpProfileKey {
			requester: "bob".into(),
			harness: "codex".into(),
		};
		let h_sign_in = uuid::Uuid::from_u128(501);
		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h_sign_in,
				profile: ext_profile("alice", crate::external_agent::Harness::ClaudeCode),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "sign-in needed".into(),
				resets_at: None,
				expired: false,
			},
			Some("a"),
		));
		q.record_acp_allowance_exhausted("b", &alice, None, "alice quota".into());
		let alice_gen = q.outage_hold.as_ref().unwrap().generation;
		q.record_acp_allowance_exhausted("c", &bob, None, "bob quota".into());
		let bob_gen = q.outage_hold.as_ref().unwrap().generation;
		assert_ne!(alice_gen, bob_gen);

		// Releasing sign-in only resets item a, leaving allowance-exhausted b and c intact.
		let sign_in_release = q.resolve_profile_hold(
			h_sign_in,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		);
		assert!(sign_in_release.applied);
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);
		assert_eq!(q.items["c"].status, QueueItemStatus::WaitingOutage);

		// Wrong scope/generation fails without resetting b or c.
		assert!(
			q.resume_after_outage_scoped(
				"acp:alice:claude_code",
				"b",
				1,
				bob_gen,
				OutageContinuation::Reset,
			)
			.is_err()
		);
		q.resume_after_outage_scoped(
			"acp:alice:claude_code",
			"b",
			1,
			alice_gen,
			OutageContinuation::Reset,
		)
		.unwrap();
		assert_eq!(q.items["b"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["c"].status, QueueItemStatus::WaitingOutage);
		assert!(q.outage_hold.is_some());
	}

	#[test]
	fn reopening_same_attempt_outage_while_sibling_held_mints_new_generation() {
		let mut q = WorkQueueState::new("q", Some(2));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		let alice = AcpProfileKey {
			requester: "alice".into(),
			harness: "claude_code".into(),
		};
		q.record_acp_allowance_exhausted("a", &alice, None, "quota".into());
		let a_gen_1 = q.items["a"].outage_scope.as_ref().unwrap().generation;
		q.record_acp_allowance_exhausted("b", &alice, None, "quota".into());
		let b_gen = q.items["b"].outage_scope.as_ref().unwrap().generation;
		assert_ne!(a_gen_1, b_gen);

		// Release A while B stays held on the same scope.
		q.resume_after_outage_scoped(
			"acp:alice:claude_code",
			"a",
			1,
			a_gen_1,
			OutageContinuation::NewTaskInput,
		)
		.unwrap();
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);
		assert!(q.outage_hold.is_some());

		// Re-open A on the same attempt while B retains the scope hold.
		q.record_acp_allowance_exhausted("a", &alice, None, "quota again".into());
		let a_gen_2 = q.items["a"].outage_scope.as_ref().unwrap().generation;
		assert!(a_gen_2 > a_gen_1);
		assert_ne!(a_gen_2, b_gen);

		// Delayed duplicate release from A's first outage must be rejected.
		assert_eq!(
			q.resume_after_outage_scoped(
				"acp:alice:claude_code",
				"a",
				1,
				a_gen_1,
				OutageContinuation::NewTaskInput,
			),
			Err("stale_holder")
		);
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingOutage);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);

		// Releasing A's fresh generation leaves B held and keeps outage_hold active.
		q.resume_after_outage_scoped(
			"acp:alice:claude_code",
			"a",
			1,
			a_gen_2,
			OutageContinuation::Reset,
		)
		.unwrap();
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);
		assert!(q.outage_hold.is_some());

		// Releasing B finally clears outage_hold.
		q.resume_after_outage_scoped(
			"acp:alice:claude_code",
			"b",
			1,
			b_gen,
			OutageContinuation::Reset,
		)
		.unwrap();
		assert!(q.outage_hold.is_none());
	}

	#[test]
	fn reopening_failed_parked_item_clears_parking_metadata() {
		let mut q = WorkQueueState::new("q", Some(1));
		q.circuit_breaker.threshold = 1;
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a"]);
		let id = uuid::Uuid::new_v4();
		let safe = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: true,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::ContextUnreducible,
				id,
				1,
				"paused".into(),
				safe,
			)
			.unwrap()
		);
		assert!(q.items["a"].slot_parked);
		assert!(!q.items["a"].resume_authorized);

		assert!(q.record_logical_failure("a", "boom".into()));
		assert!(!q.items["a"].slot_parked);
		assert!(!q.items["a"].resume_authorized);
		assert!(q.items["a"].parked_intervention_id.is_none());

		q.resume_breaker(BreakerResumer::Conductor).unwrap();
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert!(!q.items["a"].slot_parked);
		assert_eq!(q.next_runnable(|_| false, t(1)), Some("a"));
	}

	#[test]
	fn superseding_intervention_updates_already_parked_item_without_reallocating_slot() {
		let mut q = WorkQueueState::new("q", Some(1));
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a"]);
		let first_id = uuid::Uuid::new_v4();
		let second_id = uuid::Uuid::new_v4();
		let safe = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: true,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::ContextUnreducible,
				first_id,
				1,
				"first".into(),
				safe,
			)
			.unwrap()
		);
		assert!(q.items["a"].slot_parked);
		assert_eq!(q.running_count(), 0);

		let unsafe_safety = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: false,
			side_effects_settled_or_fenced: false,
			cannot_double_count: false,
		};
		// A superseding Intervention (e.g. Safety Stop) on the already-parked item
		// updates its identity without reallocating the slot or tripping resume.
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::SafetyStop,
				second_id,
				2,
				"safety stop".into(),
				unsafe_safety,
			)
			.unwrap()
		);
		assert!(q.items["a"].slot_parked);
		assert!(!q.items["a"].resume_authorized);
		assert_eq!(q.items["a"].parked_intervention_id, Some(second_id));
		assert_eq!(q.items["a"].parked_intervention_generation, Some(2));
		assert_eq!(q.running_count(), 0);

		// Old superseded Intervention cannot authorize resume; new one can.
		assert_eq!(
			q.authorize_parked_resume("a", first_id, 1),
			Err("stale_holder")
		);
		q.authorize_parked_resume("a", second_id, 2).unwrap();
		assert!(q.items["a"].resume_authorized);
		// Duplicate open of the same already-parked Intervention preserves resume_authorized.
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::SafetyStop,
				second_id,
				2,
				"safety stop".into(),
				unsafe_safety,
			)
			.unwrap()
		);
		assert!(q.items["a"].resume_authorized);
	}

	#[test]
	fn reevaluating_same_intervention_parks_once_safe_without_double_counting() {
		let mut q = WorkQueueState::new("q", Some(1));
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a"]);
		let id = uuid::Uuid::new_v4();
		let unsafe_safety = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: false,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};
		let safe_safety = SlotParkingSafety {
			attempt_uniquely_identified: true,
			writer_fenced: true,
			side_effects_settled_or_fenced: true,
			cannot_double_count: true,
		};
		assert!(
			!q.park_for_intervention(
				"a",
				crate::intervention::Kind::ContextUnreducible,
				id,
				1,
				"paused".into(),
				unsafe_safety,
			)
			.unwrap()
		);
		assert_eq!(q.intervention_hold.consecutive_system_interventions, 1);
		assert!(!q.items["a"].slot_parked);

		// Reevaluating the same Intervention once safe returns the slot without double-counting.
		assert!(
			q.park_for_intervention(
				"a",
				crate::intervention::Kind::ContextUnreducible,
				id,
				1,
				"paused".into(),
				safe_safety,
			)
			.unwrap()
		);
		assert_eq!(q.intervention_hold.consecutive_system_interventions, 1);
		assert!(q.items["a"].slot_parked);
		assert_eq!(q.running_count(), 0);
	}

	fn ext_profile(
		subject: &str,
		harness: crate::external_agent::Harness,
	) -> crate::external_agent::AcpProfileKey {
		crate::external_agent::AcpProfileKey::new("tenant-a", subject, harness).unwrap()
	}

	#[test]
	fn profile_holds_round_trip_in_json_and_isolate_profiles_and_kinds() {
		let mut q = WorkQueueState::new("q", Some(4));
		q.enqueue_wave(
			"worker",
			None,
			vec![spec("a"), spec("b"), spec("c"), spec("d")],
		)
		.unwrap();
		q.next_dispatch_batch(admit(t(0)));

		let alice_claude = ext_profile("alice", crate::external_agent::Harness::ClaudeCode);
		let bob_codex = ext_profile("bob", crate::external_agent::Harness::Codex);
		let h_sign_in = uuid::Uuid::from_u128(1);
		let h_outage = uuid::Uuid::from_u128(2);
		let h_bob = uuid::Uuid::from_u128(3);

		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h_sign_in,
				profile: alice_claude.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "Sign in required".into(),
				resets_at: None,
				expired: false,
			},
			Some("a"),
		));
		// Simultaneous AllowanceOutage hold on the SAME profile.
		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h_outage,
				profile: alice_claude,
				kind: ProfileHoldKind::AllowanceOutage,
				hold_generation: 1,
				credential_generation: 0,
				reason: "Quota exhausted".into(),
				resets_at: Some(t(3600)),
				expired: false,
			},
			Some("b"),
		));
		// Third hold on a distinct profile.
		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h_bob,
				profile: bob_codex,
				kind: ProfileHoldKind::ApiKey,
				hold_generation: 1,
				credential_generation: 0,
				reason: "API key missing".into(),
				resets_at: None,
				expired: false,
			},
			Some("c"),
		));
		// Healthy sibling remains Running.
		assert_eq!(q.items["d"].status, QueueItemStatus::Running);
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingSignIn);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);
		assert_eq!(q.items["c"].status, QueueItemStatus::WaitingApiKey);

		// Non-empty profile_holds serializes cleanly via serde_json::to_value.
		let value = serde_json::to_value(&q).unwrap();
		let mut restored: WorkQueueState = serde_json::from_value(value).unwrap();
		assert_eq!(restored.profile_holds.len(), 3);

		// Releasing SignIn releases ONLY item "a" and preserves both other holds.
		let effect = restored.resolve_profile_hold(
			h_sign_in,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		);
		assert!(effect.applied);
		assert_eq!(effect.released_items, vec!["a"]);
		assert_eq!(restored.items["a"].status, QueueItemStatus::Pending);
		assert!(restored.items["a"].held_by_hold_ids.is_empty());
		assert_eq!(restored.items["b"].status, QueueItemStatus::WaitingOutage);
		assert_eq!(
			restored.items["b"].held_by_hold_ids,
			BTreeSet::from([h_outage])
		);
		assert_eq!(restored.items["c"].status, QueueItemStatus::WaitingApiKey);
		assert_eq!(restored.items["d"].status, QueueItemStatus::Running);
		// The two remaining holds block only their own items.
		assert_eq!(restored.runnable_count(), 1);
		assert_eq!(
			restored.next_dispatch_item(admit(t(0))).as_deref(),
			Some("a")
		);
	}

	#[test]
	fn an_item_waits_for_every_hold_and_unrelated_items_keep_dispatching() {
		let mut q = WorkQueueState::new("q", Some(3));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), ["a", "b"]);
		let alice = ext_profile("alice", crate::external_agent::Harness::ClaudeCode);
		let bob = ext_profile("bob", crate::external_agent::Harness::Codex);
		let (h_alice, h_bob) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
		let hold = |hold_id, profile, kind| ProfileHoldRecord {
			hold_id,
			profile,
			kind,
			hold_generation: 1,
			credential_generation: 0,
			reason: format!("{kind:?}"),
			resets_at: None,
			expired: false,
		};
		// Two seats of item "a" are stopped by different profiles.
		assert!(q.open_profile_hold(
			hold(h_bob, bob, ProfileHoldKind::AllowanceOutage),
			Some("a")
		));
		assert!(q.open_profile_hold(hold(h_alice, alice, ProfileHoldKind::SignIn), Some("a")));
		assert_eq!(
			q.items["a"].held_by_hold_ids,
			BTreeSet::from([h_alice, h_bob])
		);
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingSignIn);

		// A new item starts although two holds are open.
		q.enqueue_wave("worker", None, vec![spec("c")]).unwrap();
		assert_eq!(q.next_dispatch_batch(admit(t(1))), ["c"]);

		let released = ProfileHoldResolution::Released {
			credential_generation: 1,
		};
		let first = q.resolve_profile_hold(h_alice, 1, &released);
		assert!(first.applied && first.released_items.is_empty());
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingOutage);
		let second = q.resolve_profile_hold(h_bob, 1, &released);
		assert_eq!(second.released_items, ["a"]);
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
	}

	#[test]
	fn a_resolved_generation_cannot_be_opened_again() {
		let mut q = WorkQueueState::new("q", Some(2));
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		q.next_dispatch_batch(admit(t(0)));
		let profile = ext_profile("alice", crate::external_agent::Harness::ClaudeCode);
		let open = |generation, kind| ProfileHoldRecord {
			hold_id: uuid::Uuid::from_u128(u128::from(generation)),
			profile: profile.clone(),
			kind,
			hold_generation: generation,
			credential_generation: 0,
			reason: "sign in".into(),
			resets_at: None,
			expired: false,
		};
		assert!(q.open_profile_hold(open(2, ProfileHoldKind::SignIn), Some("a")));
		q.resolve_profile_hold(
			uuid::Uuid::from_u128(2),
			2,
			&ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		);
		// The fence must survive a restart from the stored queue.
		let mut q: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&q).unwrap()).unwrap();
		for late in [1, 2] {
			assert!(!q.open_profile_hold(open(late, ProfileHoldKind::SignIn), Some("a")));
			assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		}
		// Each kind has its own generations, and a newer one still opens.
		assert!(q.open_profile_hold(open(1, ProfileHoldKind::AllowanceOutage), None));
		assert!(q.open_profile_hold(open(3, ProfileHoldKind::SignIn), Some("a")));
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingSignIn);
	}

	#[test]
	fn profile_hold_fences_stale_generations_and_handles_decline_and_expiry() {
		let mut q = WorkQueueState::new("q", Some(6));
		let items = (1..=6).map(|i| spec(&format!("i{i}"))).collect();
		q.enqueue_wave("worker", None, items).unwrap();
		q.next_dispatch_batch(admit(t(0)));

		let profile = ext_profile("alice", crate::external_agent::Harness::Codex);
		let h1 = uuid::Uuid::from_u128(11);
		let h2 = uuid::Uuid::from_u128(12);
		let h_conflicting = uuid::Uuid::from_u128(13);

		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h1,
				profile: profile.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "first".into(),
				resets_at: None,
				expired: false,
			},
			Some("i1"),
		));
		// Coalesced item joining H1 returns false and shares ownership.
		assert!(!q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h1,
				profile: profile.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "first".into(),
				resets_at: None,
				expired: false,
			},
			Some("i2"),
		));
		// Conflicting hold_id at same generation is rejected.
		assert!(!q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h_conflicting,
				profile: profile.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "conflict".into(),
				resets_at: None,
				expired: false,
			},
			Some("i3"),
		));
		// A newer generation opens next to H1, whose resolution is still on its way.
		assert!(q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h2,
				profile: profile.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 2,
				credential_generation: 0,
				reason: "second".into(),
				resets_at: None,
				expired: false,
			},
			Some("i3"),
		));
		// Stale generation open is ignored.
		assert!(!q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h1,
				profile: profile.clone(),
				kind: ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "stale".into(),
				resets_at: None,
				expired: false,
			},
			Some("i4"),
		));
		assert_eq!(q.items["i4"].status, QueueItemStatus::Running);

		// The late refusal of H1 ends the items that waited for H1, and only those.
		let late = q.resolve_profile_hold(
			h1,
			1,
			&ProfileHoldResolution::Declined {
				reason: "Requester declined the first sign-in".into(),
			},
		);
		assert!(late.applied);
		assert_eq!(late.failed_items, vec!["i1", "i2"]);
		assert_eq!(q.items["i3"].status, QueueItemStatus::WaitingSignIn);
		assert_eq!(q.profile_holds.len(), 1);
		assert_eq!(q.profile_holds[0].hold_id, h2);
		// Delivered twice, it changes nothing.
		let stale = q.resolve_profile_hold(
			h1,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		);
		assert!(!stale.applied);

		// Cross-profile hold_id reuse is rejected.
		assert!(!q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h2,
				profile,
				kind: ProfileHoldKind::AllowanceOutage,
				hold_generation: 1,
				credential_generation: 0,
				reason: "reuse".into(),
				resets_at: None,
				expired: false,
			},
			Some("i4"),
		));

		// Expiry preserves parked items in resumable state.
		let expired = q.resolve_profile_hold(
			h2,
			2,
			&ProfileHoldResolution::Expired {
				reason: "Sign-in expired after 1800s".into(),
			},
		);
		assert!(expired.applied);
		assert!(q.profile_holds[0].expired);
		assert_eq!(q.items["i3"].status, QueueItemStatus::WaitingSignIn);

		// Decline fails only held items without tripping the circuit breaker.
		q.circuit_breaker.threshold = 2;
		let declined = q.resolve_profile_hold(
			h2,
			2,
			&ProfileHoldResolution::Declined {
				reason: "Requester declined sign-in".into(),
			},
		);
		assert!(declined.applied);
		assert_eq!(declined.failed_items, vec!["i3"]);
		assert!(q.circuit_breaker.hold.is_none());
		assert_eq!(q.circuit_breaker.consecutive_logical_failures, 0);
		assert_eq!(q.items["i4"].status, QueueItemStatus::Running);
	}

	#[test]
	fn a_trial_lets_one_item_through_and_keeps_the_hold_for_the_others() {
		let mut q = WorkQueueState::new("q", Some(3));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b"), spec("c")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		let hold = |id: u128, kind| ProfileHoldRecord {
			hold_id: uuid::Uuid::from_u128(id),
			profile: ext_profile("alice", crate::external_agent::Harness::ClaudeCode),
			kind,
			hold_generation: 1,
			credential_generation: 1,
			reason: "held".into(),
			resets_at: None,
			expired: false,
		};
		let sign_in = hold(1, ProfileHoldKind::SignIn);
		let outage = hold(2, ProfileHoldKind::AllowanceOutage);
		q.open_profile_hold(sign_in.clone(), Some("a"));
		q.open_profile_hold(sign_in.clone(), Some("b"));
		q.open_profile_hold(outage.clone(), Some("b"));

		// Neither another generation, another hold nor an item outside it passes.
		assert!(!q.try_profile_hold(sign_in.hold_id, 2, "a"));
		assert!(!q.try_profile_hold(outage.hold_id, 1, "a"));
		assert!(!q.try_profile_hold(sign_in.hold_id, 1, "c"));
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingSignIn);

		// A trial for everyone would release the hold without an answer.
		let trial = ProfileHoldResolution::Trial {
			credential_generation: 1,
		};
		assert!(!q.resolve_profile_hold(sign_in.hold_id, 1, &trial).applied);

		assert!(q.try_profile_hold(sign_in.hold_id, 1, "a"));
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingSignIn);
		assert_eq!(q.profile_holds.len(), 2);
		// The same wake again finds nothing to do.
		assert!(!q.try_profile_hold(sign_in.hold_id, 1, "a"));

		// An item that also waits for another hold keeps waiting for that one.
		assert!(q.try_profile_hold(sign_in.hold_id, 1, "b"));
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);

		// The account refused again: the item joins the hold it came from.
		assert!(!q.open_profile_hold(sign_in.clone(), Some("a")));
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingSignIn);
		let released = q.resolve_profile_hold(
			sign_in.hold_id,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 2,
			},
		);
		assert_eq!(released.released_items, ["a"]);
	}

	#[test]
	fn one_legacy_resume_releases_every_item_no_other_hold_owns() {
		let mut q = WorkQueueState::new("q", Some(3));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b"), spec("c")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		let legacy = AcpProfileKey {
			requester: "alice".into(),
			harness: "claude_code".into(),
		};
		q.record_acp_sign_in_required("a", legacy.clone(), "req-1".into());
		q.record_acp_allowance_exhausted("b", &legacy, None, "outage".into());

		q.resume_after_sign_in();
		assert!(q.sign_in_hold.is_none());
		assert_eq!(q.items["a"].status, QueueItemStatus::WaitingOutage);
		assert_eq!(q.items["b"].status, QueueItemStatus::WaitingOutage);

		let h = uuid::Uuid::from_u128(99);
		q.open_profile_hold(
			ProfileHoldRecord {
				hold_id: h,
				profile: ext_profile("alice", crate::external_agent::Harness::ClaudeCode),
				kind: ProfileHoldKind::ApiKey,
				hold_generation: 1,
				credential_generation: 0,
				reason: "missing key".into(),
				resets_at: None,
				expired: false,
			},
			Some("c"),
		);
		// Legacy and typed holds are stored in the same queue.
		let mut q: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&q).unwrap()).unwrap();
		assert!(q.outage_hold.is_some() && q.profile_holds.len() == 1);
		q.resume_after_outage();
		assert!(q.outage_hold.is_none());
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["b"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["c"].status, QueueItemStatus::WaitingApiKey);
		assert_eq!(q.runnable_count(), 2);

		q.resolve_profile_hold(
			h,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		);
		assert_eq!(q.items["c"].status, QueueItemStatus::Pending);
	}

	fn breaker_hold() -> BreakerHold {
		BreakerHold {
			reason: "five failures".into(),
			failed_items: BTreeSet::new(),
		}
	}

	fn pilot_queue(q: &WorkQueueState) -> QueueId {
		QueueId::new("tenant", uuid::Uuid::from_u128(7), &q.queue).unwrap()
	}

	fn endpoints(tools: &str) -> PilotEndpoints {
		PilotEndpoints::new("worker", "collector", tools, "drive://out").unwrap()
	}

	/// Decide one input and apply its events, as the Journal does.
	fn pilot(q: &mut WorkQueueState, input: PilotGateInput, now: DateTime<Utc>) {
		let id = pilot_queue(q);
		let events = q.decide_pilot(&id, &input, now).unwrap();
		q.record_pilot(&id, &events).unwrap();
	}

	fn activate(q: &mut WorkQueueState, config: PilotGateConfig) {
		pilot(
			q,
			PilotGateInput::Activate {
				config,
				endpoints: endpoints("tools-v1"),
			},
			t(0),
		);
	}

	fn accept_wave(q: &mut WorkQueueState, ids: &[String], now: DateTime<Utc>) {
		let specs = ids.iter().map(|id| spec(id)).collect();
		let (wave, added) = q.enqueue_wave("worker", None, specs).unwrap();
		pilot(
			q,
			PilotGateInput::WaveAccepted {
				wave,
				items: added.len() as u32,
			},
			now,
		);
	}

	fn start_attempt(q: &mut WorkQueueState, id: &str, now: DateTime<Utc>) -> AttemptId {
		let attempt_id = AttemptId::new();
		pilot(
			q,
			PilotGateInput::AttemptStarted {
				item_id: id.into(),
				attempt_id,
			},
			now,
		);
		attempt_id
	}

	fn end_attempt(
		q: &mut WorkQueueState,
		id: &str,
		attempt_id: AttemptId,
		end: AttemptEnd,
		now: DateTime<Utc>,
	) {
		match &end {
			AttemptEnd::Succeeded => q.record_success(id, None, None),
			AttemptEnd::Failed { reason } => {
				q.record_logical_failure(id, reason.as_str().into());
			}
			AttemptEnd::Returned => q.record_transient_failure(id, "returned".into()),
		}
		pilot(
			q,
			PilotGateInput::AttemptEnded {
				item_id: id.into(),
				attempt_id,
				end,
			},
			now,
		);
	}

	fn conclude(q: &mut WorkQueueState, finding: CheckFinding, now: DateTime<Utc>) {
		pilot(q, PilotGateInput::StartCheck, now);
		let check = q
			.pilot_gate
			.as_ref()
			.and_then(PilotGate::pending_check)
			.cloned()
			.unwrap();
		pilot(
			q,
			PilotGateInput::ConcludeCheck {
				check: Box::new(check),
				finding,
			},
			now,
		);
	}

	fn operator(q: &mut WorkQueueState, exit: PilotExit, now: DateTime<Utc>) {
		let epoch = q.pilot_gate.as_ref().and_then(PilotGate::epoch).unwrap();
		pilot(
			q,
			PilotGateInput::Operator {
				epoch,
				operator: GateOperator {
					kind: GateOperatorKind::Conductor,
					subject: "conductor".into(),
					authority_current: true,
				},
				exit,
			},
			now,
		);
	}

	const WAITS_FOR_PILOT: Option<QueueAdmissionDecision> =
		Some(QueueAdmissionDecision::HoldWaitingForPilot {
			wake_conductor_on_pilot_end: true,
		});

	#[test]
	fn a_queue_without_gate_events_admits_what_the_queue_itself_admits() {
		let mut q = WorkQueueState::new("bulk-ocr", Some(4));
		let ids: Vec<_> = (1..=20).map(|i| format!("item-{i:02}")).collect();
		q.enqueue_wave("worker", None, ids.iter().map(|id| spec(id)).collect())
			.unwrap();
		assert_eq!(q.pilot_admission("item-02", t(0)), None);
		assert!(q.item_admitted("item-02", t(0)));
		assert!(
			!serde_json::to_string(&q).unwrap().contains("pilot_gate"),
			"older snapshots stay byte for byte what they were"
		);
		q.circuit_breaker.hold = Some(breaker_hold());
		assert!(!q.item_admitted("item-02", t(0)));
	}

	#[test]
	fn pilot_gate_948_items_admits_pilot_and_verifier_without_wave_manifest_deadlock() {
		let mut q = WorkQueueState::new("bulk-ocr", Some(4));
		activate(&mut q, PilotGateConfig::default());
		let ids: Vec<_> = (1..=948).map(|i| format!("item-{i:04}")).collect();
		accept_wave(&mut q, &ids, t(0));
		assert!(q.is_pilot_item("item-0001"));
		assert!(!q.is_pilot_item("item-0002"));

		// Only the pilot sample may dispatch while verification is pending.
		assert!(q.can_start(admit(t(0))));
		assert_eq!(
			q.next_dispatch_item(admit(t(0))).as_deref(),
			Some("item-0001")
		);
		let attempt_id = start_attempt(&mut q, "item-0001", t(0));
		assert_eq!(q.next_dispatch_item(admit(t(0))), None);
		assert!(!q.can_start(admit(t(0))));
		assert_eq!(q.pilot_admission("item-0002", t(0)), WAITS_FOR_PILOT);

		// A verifier consumer item passes the gate without occupying a blocked bulk slot.
		accept_wave(&mut q, &["verify-pilot-1".into()], t(0));
		pilot(
			&mut q,
			PilotGateInput::DesignateVerifier {
				item_id: "verify-pilot-1".into(),
			},
			t(0),
		);
		assert_eq!(
			q.next_dispatch_item(admit(t(1))).as_deref(),
			Some("verify-pilot-1")
		);
		assert_eq!(q.next_dispatch_item(admit(t(1))), None);

		// The consumer's proof of one Delivery releases the bulk items without
		// waiting for the 948-item wave manifest.
		end_attempt(&mut q, "item-0001", attempt_id, AttemptEnd::Succeeded, t(2));
		assert_eq!(q.next_dispatch_item(admit(t(2))), None);
		let digest = Sha256Digest::parse(&"a".repeat(64)).unwrap();
		pilot(
			&mut q,
			PilotGateInput::DeliveryRecorded(PilotDelivery {
				item_id: "item-0001".into(),
				attempt_id,
				deliverable_id: DeliverableId::new(),
				delivery_version: 0,
				digest: digest.clone(),
			}),
			t(2),
		);
		let places = crate::settlement::ReadPlaces {
			expected: Default::default(),
			observed: Default::default(),
			files: Sha256Digest::parse(&"4".repeat(64)).unwrap(),
			space_base: Some(crate::settlement::SpaceBaseRead {
				version: Sha256Digest::parse(&"5".repeat(64)).unwrap(),
				position: Some(7),
			}),
		};
		conclude(
			&mut q,
			CheckFinding::Read {
				observed: digest,
				authority: VerificationAuthority::IntendedConsumerRole {
					role: "collector".into(),
				},
				source: crate::settlement::ProofSource::Accepted {
					delivery: uuid::Uuid::nil(),
				},
				places: Some(places.clone()),
			},
			t(3),
		);
		let Some(PilotVerificationOutcome::Verified { receipt }) =
			q.pilot_gate.as_ref().and_then(PilotGate::verification)
		else {
			panic!("matching bytes verify the sample");
		};
		assert_eq!(
			q.pilot_gate
				.as_ref()
				.and_then(PilotGate::proved_by)
				.and_then(|(_, places)| places),
			Some(&places)
		);
		assert_eq!(
			q.next_dispatch_item(admit(t(3))).as_deref(),
			Some("item-0002")
		);

		let mut delivery = delivery::Delivery::legacy("collector".into(), None);
		assert!(
			delivery
				.bind_consumer_receipt("bulk-ocr", "item-0001", (*receipt).clone())
				.is_err(),
			"undelivered record must not accept a receipt"
		);
		delivery.destination = delivery::Destination::Queue {
			queue: "verify".into(),
			item: "verify-pilot-1".into(),
		};
		assert!(
			delivery
				.bind_consumer_receipt("bulk-ocr", "item-0002", (*receipt).clone())
				.is_err(),
			"a receipt proves only the item it was given for"
		);
		delivery.waiting_for_evidence = true;
		assert!(matches!(
			delivery
				.bind_consumer_receipt("bulk-ocr", "item-0001", *receipt)
				.unwrap(),
			DeliverableBinding::WorkQueueDelivery { .. }
		));
		assert!(
			delivery.waiting_for_evidence && !delivery.verified_at_acceptance,
			"a read proves the bytes, not the replies an acceptance waits for"
		);
		assert!(matches!(
			delivery.consumer_verified_binding(),
			Some(DeliverableBinding::ConsumerVerified { .. })
		));
	}

	#[test]
	fn small_waves_accumulate_past_threshold_and_config_changes_invalidate_clearance() {
		let mut q = WorkQueueState::new("small-waves", Some(10));
		activate(&mut q, PilotGateConfig::default());
		for (wave, now) in [("w1", t(0)), ("w2", t(1))] {
			let ids: Vec<_> = (1..=5).map(|i| format!("{wave}-{i}")).collect();
			accept_wave(&mut q, &ids, now);
			// The dynamic window starts at four, so one wave takes two batches.
			let mut done = 0;
			while done < ids.len() {
				let batch = q.next_dispatch_batch(admit(now));
				assert!(!batch.is_empty(), "a small wave starts without a pilot");
				for id in &batch {
					q.record_success(id, None, None);
				}
				done += batch.len();
			}
		}

		// The third small wave crosses the cumulative threshold: 10 -> 15.
		let wave3: Vec<_> = (1..=5).map(|i| format!("w3-{i}")).collect();
		accept_wave(&mut q, &wave3, t(2));
		assert!(q.is_pilot_item("w3-1"));
		assert_eq!(q.next_dispatch_batch(admit(t(2))), vec!["w3-1"]);

		// Nobody can read the sample, so the deadline asks for an operator.
		let attempt_id = start_attempt(&mut q, "w3-1", t(2));
		end_attempt(&mut q, "w3-1", attempt_id, AttemptEnd::Succeeded, t(2));
		conclude(
			&mut q,
			CheckFinding::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
			},
			t(2),
		);
		let late = q
			.pilot_gate
			.as_ref()
			.and_then(PilotGate::next_deadline)
			.unwrap();
		pilot(&mut q, PilotGateInput::QueueChanged, late);

		// A waiver holds for the current configuration only.
		operator(
			&mut q,
			PilotExit::Waive {
				reason: NonEmptyReason::parse("Operator approved pilot").unwrap(),
			},
			late,
		);
		assert_eq!(q.next_dispatch_item(admit(late)).as_deref(), Some("w3-2"));
		let expected_generation = q
			.pilot_gate
			.as_ref()
			.and_then(PilotGate::config_generation)
			.unwrap();
		pilot(
			&mut q,
			PilotGateInput::Reconfigure {
				expected_generation,
				config: PilotGateConfig::default(),
				endpoints: endpoints("tools-v2"),
			},
			late,
		);
		assert!(q.is_pilot_item("w3-3"), "a new configuration samples again");
		assert_eq!(q.pilot_admission("w3-4", late), WAITS_FOR_PILOT);
		assert_eq!(q.next_dispatch_batch(admit(late)), vec!["w3-3"]);
	}

	#[test]
	fn a_wave_behind_its_pilot_goes_on_until_somebody_has_to_decide() {
		let mut q = WorkQueueState::new("wave", Some(4));
		activate(
			&mut q,
			PilotGateConfig {
				bulk_threshold: 1,
				max_repair_attempts: 2,
				unverifiable_deadline_secs: 60,
			},
		);
		accept_wave(&mut q, &["a", "b", "c"].map(String::from), t(0));
		let doc = serde_json::from_value(serde_json::json!({
			"participants": [], "threads": [], "entry_points": [], "exit_points": [],
			"why_entry_exit": "Nobody takes the results"
		}))
		.unwrap();
		let outlook =
			|q: &WorkQueueState, now| QueueOutlook::new(None, &doc, q, &BTreeMap::new(), now);
		let item = |id: &str| WaitNode::queue_item("wave", id);
		// The sample starts. It alone lets others start.
		assert_eq!(
			outlook(&q, t(0)),
			QueueOutlook {
				starts: true,
				waiting: ["a", "b", "c"].map(item).to_vec(),
				..Default::default()
			}
		);
		let attempt_id = start_attempt(&mut q, "a", t(0));
		q.items.get_mut("a").unwrap().status = QueueItemStatus::Running;
		let rest = QueueOutlook {
			waiting: ["b", "c"].map(item).to_vec(),
			..Default::default()
		};
		assert_eq!(
			outlook(&q, t(0)),
			QueueOutlook {
				under_way: vec![item("a")],
				..rest.clone()
			}
		);
		// While it waits for a correction it has no slot, but still starts first.
		let mut parked = q.clone();
		let sample = parked.items.get_mut("a").unwrap();
		(sample.status, sample.awaiting_correction) = (QueueItemStatus::Pending, true);
		assert_eq!(
			outlook(&parked, t(0)),
			QueueOutlook {
				takes_more: true,
				waiting: ["a", "b", "c"].map(item).to_vec(),
				..Default::default()
			}
		);
		// The host checks a settled sample, and again while nobody can read it.
		end_attempt(&mut q, "a", attempt_id, AttemptEnd::Succeeded, t(0));
		let starts = QueueOutlook {
			starts: true,
			takes_more: true,
			..rest.clone()
		};
		assert_eq!(outlook(&q, t(0)), starts);
		conclude(
			&mut q,
			CheckFinding::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
			},
			t(0),
		);
		assert_eq!(outlook(&q, t(59)), starts);
		assert_eq!(
			outlook(&q, t(60)),
			QueueOutlook {
				held: vec![item("b")],
				..rest
			}
		);
	}

	#[test]
	fn unverifiable_and_repair_exhaustion_and_breaker_precedence_unify() {
		let mut q = WorkQueueState::new("intervene", Some(4));
		activate(
			&mut q,
			PilotGateConfig {
				bulk_threshold: 1,
				max_repair_attempts: 2,
				unverifiable_deadline_secs: 60,
			},
		);
		accept_wave(&mut q, &["a", "b", "c", "d"].map(String::from), t(0));
		assert_eq!(q.next_dispatch_batch(admit(t(0))), vec!["a"]);
		let attempt_id = start_attempt(&mut q, "a", t(0));
		end_attempt(&mut q, "a", attempt_id, AttemptEnd::Succeeded, t(0));
		conclude(
			&mut q,
			CheckFinding::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
			},
			t(0),
		);
		assert_eq!(
			q.pilot_admission("b", t(59)),
			Some(QueueAdmissionDecision::HoldUnverifiable {
				reason: UnverifiableReason::PermissionPending,
				deadline_at: t(60),
			})
		);
		let deadline = Some(QueueAdmissionDecision::RequireIntervention {
			reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
		});
		assert_eq!(q.pilot_admission("b", t(60)), deadline);
		pilot(&mut q, PilotGateInput::QueueChanged, t(60));
		assert_eq!(q.pilot_admission("b", t(61)), deadline);

		// A retry starts over; two failed samples use up its repair budget, and a
		// failed sample never holds the gate although its item is still held.
		operator(&mut q, PilotExit::Retry, t(61));
		for sample in ["b", "c"] {
			assert!(q.is_pilot_item(sample));
			assert_eq!(q.next_dispatch_batch(admit(t(61))), vec![sample]);
			let attempt_id = start_attempt(&mut q, sample, t(61));
			end_attempt(
				&mut q,
				sample,
				attempt_id,
				AttemptEnd::Failed {
					reason: NonEmptyReason::parse("digest mismatch").unwrap(),
				},
				t(61),
			);
		}
		assert_eq!(
			q.pilot_admission("d", t(61)),
			Some(QueueAdmissionDecision::RequireIntervention {
				reason: PilotInterventionReason::RepairBudgetExhausted,
			})
		);

		// A Breaker Hold comes before the gate, for the sample too.
		operator(&mut q, PilotExit::Retry, t(62));
		assert!(q.is_pilot_item("d"));
		q.circuit_breaker.hold = Some(breaker_hold());
		assert_eq!(
			q.pilot_admission("d", t(62)),
			Some(QueueAdmissionDecision::HeldByBreaker)
		);
		assert_eq!(q.next_dispatch_item(admit(t(62))), None);
	}

	/// While nothing has succeeded, no failure is final yet (ADR 0244), so a new
	/// round tries the failed samples again before any fresh item.
	#[test]
	fn a_pilot_retry_reopens_the_failures_that_are_not_final() {
		let mut q = WorkQueueState::new("q", Some(4));
		activate(
			&mut q,
			PilotGateConfig {
				bulk_threshold: 1,
				max_repair_attempts: 2,
				..PilotGateConfig::default()
			},
		);
		accept_wave(&mut q, &["a", "b", "c"].map(String::from), t(0));
		let view = |q: &WorkQueueState| q.pilot_gate.as_ref().and_then(PilotGate::view).unwrap();
		assert_eq!(view(&q).status, PilotGateStatus::Sampling);
		for sample in ["a", "b"] {
			assert_eq!(q.next_dispatch_batch(admit(t(0))), vec![sample]);
			let attempt_id = start_attempt(&mut q, sample, t(0));
			let reason = NonEmptyReason::parse("no result").unwrap();
			end_attempt(
				&mut q,
				sample,
				attempt_id,
				AttemptEnd::Failed { reason },
				t(0),
			);
		}
		let open = view(&q);
		assert_eq!(open.status, PilotGateStatus::Intervention);
		assert_eq!(
			open.intervention,
			Some(PilotInterventionReason::RepairBudgetExhausted)
		);
		assert_eq!(open.reason.as_deref(), Some("no result"));

		operator(&mut q, PilotExit::Retry, t(1));
		assert_eq!(q.items["a"].status, QueueItemStatus::Pending);
		assert_eq!(q.items["b"].status, QueueItemStatus::Pending);
		let retried = view(&q);
		assert_eq!(retried.status, PilotGateStatus::Sampling);
		assert_eq!(retried.repair_attempts_used, 0);
		assert!(retried.epoch > open.epoch);
		assert!(q.is_pilot_item("a"));
		assert_eq!(q.next_dispatch_batch(admit(t(1))), vec!["a"]);
	}

	/// A tainted item steps aside for the rest, whichever path asks.
	#[test]
	fn a_taint_holds_only_its_own_unstarted_item() {
		let mut q = WorkQueueState::new("q", Some(4));
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		q.taint_held = BTreeSet::from(["a".into()]);
		assert!(!q.item_admitted("a", t(0)));
		assert_eq!(q.next_runnable(|_| false, t(0)), Some("b"));
		assert_eq!(q.runnable_count(), 1);
		assert!(q.can_start(admit(t(0))));
		assert_eq!(
			q.summary().items[0].wait_reason.as_deref(),
			Some("Held by a Deliverable Taint on its input")
		);
		assert_eq!(q.next_dispatch_batch(admit(t(0))), vec!["b"]);
		assert!(!q.can_start(admit(t(0))), "only the held item is left");
		q.taint_held.clear();
		assert_eq!(q.next_dispatch_batch(admit(t(0))), vec!["a"]);
	}

	/// The sample cannot be an item that may not start.
	#[test]
	fn a_taint_on_the_waiting_sample_moves_the_gate_to_the_next_item() {
		let mut q = WorkQueueState::new("q", Some(4));
		activate(
			&mut q,
			PilotGateConfig {
				bulk_threshold: 1,
				..PilotGateConfig::default()
			},
		);
		accept_wave(&mut q, &["a", "b", "c"].map(String::from), t(0));
		assert!(q.is_pilot_item("a"));
		q.taint_held = BTreeSet::from(["a".into()]);
		pilot(&mut q, PilotGateInput::QueueChanged, t(1));
		assert!(q.is_pilot_item("b"));
		assert_eq!(q.next_dispatch_batch(admit(t(1))), vec!["b"]);
	}

	/// A correction whose reply is here takes a slot although nothing else waits.
	#[test]
	fn a_ready_correction_can_start() {
		let mut q = WorkQueueState::new("q", Some(4));
		q.enqueue_wave("worker", None, vec![spec("a")]).unwrap();
		q.items.get_mut("a").unwrap().awaiting_correction = true;
		assert!(!q.can_start(admit(t(0))));
		assert!(q.can_start_with_corrections(admit(t(0)), |id| id == "a"));
		assert_eq!(q.next_runnable(|id| id == "a", t(0)), Some("a"));
	}

	/// The state survives storage and a replay of the same events.
	#[test]
	fn a_recorded_gate_belongs_to_one_queue_and_replays_all_or_nothing() {
		let mut q = WorkQueueState::new("bulk-ocr", Some(4));
		activate(&mut q, PilotGateConfig::default());
		let stored: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&q).unwrap()).unwrap();
		assert_eq!(stored.pilot_gate, q.pilot_gate);

		let other = QueueId::new("tenant", uuid::Uuid::from_u128(8), "bulk-ocr").unwrap();
		let wave = PilotGateEvent::WaveAccepted {
			wave: "w".into(),
			items: 3,
		};
		assert!(q.record_pilot(&other, std::slice::from_ref(&wave)).is_err());
		// The second event has no sample to act on, so the first is undone too.
		let id = pilot_queue(&q);
		assert!(
			q.record_pilot(&id, &[wave, PilotGateEvent::SampleReturned])
				.is_err()
		);
		assert_eq!(q.pilot_gate, stored.pilot_gate);
	}

	/// A settlement that reaches the queue again, because its transaction was
	/// retried or a late duplicate arrived, counts once (#1845).
	#[test]
	fn a_repeated_settlement_counts_once() {
		let mut q = WorkQueueState::new("q", None);
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		q.next_dispatch_batch(admit(t(0)));
		q.record_success("a", Some("first".into()), None);
		q.record_success("a", Some("again".into()), None);
		assert!(!q.record_logical_failure("a", "late".into()));
		q.record_logical_failure("b", "could not".into());
		q.record_logical_failure("b", "could not".into());
		q.record_success("b", Some("late".into()), None);
		let manifest = q.manifest(q.current_wave.as_ref().unwrap());
		assert_eq!((manifest.completed, manifest.failed), (1, 1));
		assert_eq!(q.circuit_breaker.successes, 1);
		assert_eq!(q.circuit_breaker.consecutive_logical_failures, 1);
		assert_eq!(q.items["a"].summary.as_deref(), Some("first"));
		assert_eq!(q.items["b"].error.as_deref(), Some("could not"));
	}
}
