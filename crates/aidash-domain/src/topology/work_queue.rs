//! Pure domain state machine for Work Queues, congestion-driven dynamic scaling,
//! circuit breaking, per-item output isolation, and ACP External Agent
//! concurrency and Shared Outage contracts (ADR 0193).
pub mod delivery;
pub mod execution;

use super::{QueueItemInput, QueueItemSpec};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default initial concurrency for slow-start dynamic scaling.
pub const DEFAULT_INITIAL_CONCURRENCY: u32 = 4;
/// Default consecutive initial-failure threshold before circuit-breaking a queue.
pub const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
/// Default consecutive system-Intervention threshold before holding new dispatches (ADR 0227 §6).
///
/// Distinct from [`DEFAULT_CIRCUIT_BREAKER_THRESHOLD`]: an Intervention hold pauses
/// dispatches without cancelling pending items, and ignores logical failures and
/// protected human, safety, or budget stops.
pub const DEFAULT_INTERVENTION_HOLD_THRESHOLD: u32 = 3;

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

/// Validate an item ID safe for independent `/work/queues/<queue>/<item_id>/` paths.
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

/// Host-assigned per-item output prefix inside a child Task's Task Layer.
pub fn item_output_dir(queue: &str, item_id: &str) -> Result<String, &'static str> {
	if !valid_queue_name(queue) {
		return Err("Invalid Work Queue name.");
	}
	if !valid_item_id(item_id) {
		return Err("Invalid Work Queue item_id.");
	}
	Ok(format!("/work/queues/{queue}/{item_id}/"))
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
				inputs: vec![value.clone()],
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
/// Trips only when zero items have succeeded and `threshold` consecutive logical failures occur.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CircuitBreaker {
	pub threshold: u32,
	pub consecutive_logical_failures: u32,
	pub successes: u32,
	pub tripped: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
}

impl Default for CircuitBreaker {
	fn default() -> Self {
		Self {
			threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
			consecutive_logical_failures: 0,
			successes: 0,
			tripped: false,
			reason: None,
		}
	}
}

impl CircuitBreaker {
	pub fn on_success(&mut self) {
		self.successes = self.successes.saturating_add(1);
		self.consecutive_logical_failures = 0;
	}

	pub fn on_logical_failure(&mut self, error: &str) -> bool {
		self.consecutive_logical_failures = self.consecutive_logical_failures.saturating_add(1);
		if self.successes == 0 && self.consecutive_logical_failures >= self.threshold {
			self.tripped = true;
			self.reason = Some(format!(
				"Circuit breaker tripped after {} consecutive initial failures (last: {error}).",
				self.consecutive_logical_failures
			));
		}
		self.tripped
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

/// ACP External Agent profile concurrency contract (#1321's ACP delegation ADR + ADR 0193).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcpProfileKey {
	pub requester: String,
	pub harness: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcpProfileMode {
	/// Ephemeral read/copy snapshot of master `/profile` for concurrent ACP Pods.
	EphemeralSnapshot,
	/// Serialized write lock on master `/profile` reserved for sign-in or token refresh.
	MasterSerialized,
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
	pub circuit_broken: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention_hold: Option<InterventionHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_hold: Option<SignInHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_hold: Option<SharedOutageHold>,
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
			let output_dir = item_output_dir(&self.queue, &spec.item_id)
				.map_err(|e| format!("{e} ({:?})", spec.item_id))?;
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
					output_dir,
					status: QueueItemStatus::Pending,
					awaiting_correction: false,
					judgment_hold: false,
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
					pass: None,
					source_task_id: None,
					summary: None,
					error: None,
					acp: None,
				},
			);
		}
		if self.wave_counter == 0 {
			self.scaler.start_within(batch.len());
		}
		self.wave_counter = self.wave_counter.saturating_add(1);
		self.items.extend(batch);
		self.current_wave = Some(wave.clone());
		Ok((wave, added))
	}

	/// Number of items currently runnable (used for K8s HPA metric `aidash_work_queue_runnable_items`).
	pub fn runnable_count(&self) -> usize {
		self.runnable_count_with_corrections(|_| false)
	}

	/// Count a waiting item when its Back Pass reply has arrived. The caller
	/// owns the pending notices, which are separate from the queue state.
	pub fn runnable_count_with_corrections(&self, ready: impl Fn(&str) -> bool) -> usize {
		if self.stopped
			|| self.circuit_breaker.tripped
			|| self.intervention_hold.held
			|| self.sign_in_hold.is_some()
			|| self.outage_hold.is_some()
		{
			return 0;
		}
		self.items
			.values()
			.filter(|item| {
				item.status == QueueItemStatus::Pending
					&& (!item.awaiting_correction || ready(&item.item_id))
					&& (!item.slot_parked || item.resume_authorized)
					&& !item.judgment_hold
			})
			.count()
	}

	pub fn running_count(&self) -> usize {
		self.items
			.values()
			.filter(|item| item.status == QueueItemStatus::Running)
			.count()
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
		self.available_slots(admission) != 0
	}

	pub(super) fn available_slots(&self, admission: DispatchAdmission) -> usize {
		if self.stopped
			|| self.circuit_breaker.tripped
			|| self.intervention_hold.held
			|| self.sign_in_hold.is_some()
			|| self.outage_hold.is_some()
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

	/// Available slots ignoring `outage_hold` solely for re-admitting a specific item
	/// released via ADR 0187 `OutageContinuation::NewTaskInput` while siblings remain held.
	pub(super) fn available_slots_for_new_task_input(&self, admission: DispatchAdmission) -> usize {
		if self.stopped
			|| self.circuit_breaker.tripped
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
	/// re-admitted via `Readmitted` without bypassing slot concurrency limits.
	pub fn next_readmittable_item(&self, admission: DispatchAdmission) -> Option<String> {
		let candidate = self.items.values().find(|item| {
			item.status == QueueItemStatus::Pending
				&& !item.judgment_hold
				&& !item.awaiting_correction
				&& ((item.slot_parked && item.resume_authorized)
					|| (!item.slot_parked
						&& item.outage_continuation == Some(OutageContinuation::NewTaskInput)))
		})?;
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
			&& !self.circuit_breaker.tripped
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
		self.available_slots(admission) != 0
			|| (self.has_new_task_input_readmission()
				&& self.available_slots_for_new_task_input(admission) != 0)
	}

	fn take_pending(&mut self, admission: DispatchAdmission, maximum: usize) -> Vec<String> {
		let slots = self.available_slots(admission);
		if slots == 0 {
			return Vec::new();
		}
		let ids: Vec<String> = self
			.items
			.values()
			.filter(|item| {
				item.status == QueueItemStatus::Pending
					&& !item.awaiting_correction
					&& !item.slot_parked
					&& item.outage_continuation != Some(OutageContinuation::NewTaskInput)
					&& !item.judgment_hold
			})
			.take(slots.min(maximum))
			.map(|item| item.item_id.clone())
			.collect();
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

	pub fn bind_child_task(&mut self, item_id: &str, task_id: uuid::Uuid) {
		if let Some(item) = self.items.get_mut(item_id) {
			if item.child_task_id != Some(task_id) {
				item.pass = None;
			}
			item.child_task_id = Some(task_id);
		}
	}

	/// Record a confirmed success (Goal met). Only this resets the circuit breaker;
	/// item outcomes never change concurrency (decision 14, #1403).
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
		self.circuit_breaker.on_success();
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
		if item.status != QueueItemStatus::Running {
			return Err("stale_holder");
		}
		let same_intervention = item.parked_intervention_id == Some(intervention_id)
			&& item.parked_intervention_generation == Some(generation);
		if !same_intervention {
			self.intervention_hold.on_intervention(kind, &reason);
		}
		item.parked_intervention_id = Some(intervention_id);
		item.parked_intervention_generation = Some(generation);
		item.parked_intervention_kind = Some(kind);
		item.error = Some(reason);
		if safety.all_hold() {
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
		}
	}

	/// Record a logical item failure (e.g., corrupt file or unmet Goal). Does not halt siblings
	/// unless the initial consecutive-failure circuit breaker trips. Returns the
	/// IDs newly cancelled by this failure, which have no Task left to settle them.
	pub fn record_logical_failure(&mut self, item_id: &str, error: String) -> Vec<String> {
		match self.items.get_mut(item_id) {
			Some(item) if !item.status.is_terminal() => {
				item.status = QueueItemStatus::Failed;
				item.error = Some(error.clone());
			}
			_ => return Vec::new(),
		}
		if self.circuit_breaker.on_logical_failure(&error) {
			self.cancel_pending("Circuit breaker tripped.")
		} else {
			Vec::new()
		}
	}

	/// Record a Fold path conflict on one item without halting siblings.
	pub fn record_fold_conflict(&mut self, item_id: &str, conflict: String) {
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::FoldConflict;
			item.error = Some(conflict);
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
		let generation = match self.outage_hold.as_ref() {
			Some(existing) if existing.dependency_scope == scope => existing.generation,
			_ => {
				self.outage_generation = self.outage_generation.saturating_add(1);
				self.outage_generation
			}
		};
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::WaitingOutage;
			item.error = Some(reason.clone());
			item.sign_in_scope = None;
			item.outage_scope = Some(OutageHoldScope {
				dependency_scope: scope.clone(),
				attempt: item.attempts,
				generation,
			});
			item.outage_continuation = None;
		}
		self.outage_hold = Some(SharedOutageHold {
			dependency_scope: scope,
			reason,
			reset_at,
			metered_fallback_forbidden: true,
			generation,
		});
	}

	/// Record an ACP disconnect with unknown outcome: requires reconciliation before retry.
	pub fn record_acp_unknown_disconnect(&mut self, item_id: &str, detail: String) {
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::NeedsReconciliation;
			item.error = Some(detail);
		}
	}

	pub fn resume_after_sign_in(&mut self) {
		let released_profile = self.sign_in_hold.take().map(|h| h.profile);
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::WaitingOutage
				&& item.outage_scope.is_none()
				&& (item.sign_in_scope.is_none() || item.sign_in_scope == released_profile)
			{
				item.status = QueueItemStatus::Pending;
				item.sign_in_scope = None;
			}
		}
	}

	/// Releases only items matching the active `outage_hold`'s `(dependency_scope, generation)`.
	/// Never resets unrelated `WaitingOutage` items (sign-in holds or other outage scopes/generations).
	pub fn resume_after_outage(&mut self) {
		let released = self
			.outage_hold
			.take()
			.map(|hold| (hold.dependency_scope, hold.generation));
		if let Some((scope, generation)) = released {
			for item in self.items.values_mut() {
				if item.status == QueueItemStatus::WaitingOutage
					&& item
						.outage_scope
						.as_ref()
						.is_some_and(|s| s.dependency_scope == scope && s.generation == generation)
				{
					item.status = QueueItemStatus::Pending;
					item.outage_scope = None;
					item.outage_continuation = Some(OutageContinuation::Reset);
				}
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
				&& other.outage_scope.as_ref().is_some_and(|s| {
					s.dependency_scope == dependency_scope && s.generation == generation
				})
		});
		if !others_held_on_scope
			&& self.outage_hold.as_ref().is_some_and(|h| {
				h.dependency_scope == dependency_scope && h.generation == generation
			}) {
			self.outage_hold = None;
		}
		Ok(())
	}

	/// Close the queue: nothing new is enqueued or dispatched, and every
	/// unsettled item reads cancelled. A Flow stop, a Card stop and a cancelled
	/// Conductor Run all close queues this way (#1408, #1396). Returns the child
	/// Task IDs of the items that were under way, whose Runs the host cancels.
	pub fn close(&mut self, reason: &str) -> Vec<uuid::Uuid> {
		self.stopped = true;
		self.cancel_pending(reason);
		let mut running_tasks = Vec::new();
		for item in self.items.values_mut() {
			if matches!(
				item.status,
				QueueItemStatus::Running
					| QueueItemStatus::WaitingOutage
					| QueueItemStatus::NeedsReconciliation
			) {
				if let Some(task_id) = item.child_task_id {
					running_tasks.push(task_id);
				}
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
			}
		}
		running_tasks
	}

	fn cancel_pending(&mut self, reason: &str) -> Vec<String> {
		let mut cancelled = Vec::new();
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::Pending {
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
				cancelled.push(item.item_id.clone());
			}
		}
		cancelled
	}

	pub fn wave_complete(&self, wave: &str) -> bool {
		let mut seen = false;
		for item in self.items.values().filter(|i| i.wave == wave) {
			seen = true;
			if !item.status.is_terminal() {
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
			circuit_broken: self.circuit_breaker.tripped,
			circuit_breaker_reason: self.circuit_breaker.reason.clone(),
			items: entries,
		}
	}

	pub fn summary(&self) -> WorkQueueSummary {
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
				QueueItemStatus::WaitingOutage | QueueItemStatus::NeedsReconciliation => {
					waiting_outage += 1
				}
				QueueItemStatus::Completed => completed += 1,
				QueueItemStatus::Failed => failed += 1,
				QueueItemStatus::FoldConflict => fold_conflicts += 1,
				QueueItemStatus::Cancelled => cancelled += 1,
			}
			items.push(item.to_manifest_entry());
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
			circuit_broken: self.circuit_breaker.tripped,
			intervention_hold: (self.intervention_hold.held
				|| self.intervention_hold.consecutive_system_interventions > 0)
				.then(|| self.intervention_hold.clone()),
			sign_in_hold: self.sign_in_hold.clone(),
			outage_hold: self.outage_hold.clone(),
			items,
		}
	}
}

impl QueueItemRecord {
	pub fn to_manifest_entry(&self) -> ManifestEntry {
		ManifestEntry {
			deliveries: Vec::new(),
			wave_name: self.wave_name.clone(),
			attempts: self.attempts,
			wait_reason: if self.judgment_hold && !self.status.is_terminal() {
				Some("Judgment Hold".into())
			} else if self.slot_parked && !self.status.is_terminal() {
				Some(if self.resume_authorized {
					"Resume authorized; awaiting Work Queue slot re-admission".into()
				} else {
					"Paused pending Intervention (slot returned)".into()
				})
			} else if self.parked_intervention_id.is_some() && !self.status.is_terminal() {
				Some("Paused pending Intervention (slot retained)".into())
			} else {
				(self.awaiting_correction && !self.status.is_terminal())
					.then(|| "Waiting for a corrective Back Pass".into())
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

	fn spec(id: &str) -> QueueItemSpec {
		QueueItemSpec {
			item_id: id.into(),
			instruction: format!("Analyze {id}"),
			inputs: vec![format!("docs/{id}.pdf")],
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
	fn output_dir_sanitizes_and_rejects_traversal() {
		assert_eq!(
			item_output_dir("slide-sections", "ch-01").unwrap(),
			"/work/queues/slide-sections/ch-01/"
		);
		assert!(item_output_dir("BadQueue", "ch-01").is_err());
		assert!(item_output_dir("slide-sections", "../escape").is_err());
		assert!(item_output_dir("slide-sections", "a/b").is_err());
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
		q.bind_child_task("a", child);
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
			assert!(!q.circuit_breaker.tripped);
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

	#[test]
	fn initial_consecutive_failures_trip_circuit_breaker() {
		let mut q = WorkQueueState::new("ingest-docs", None);
		let items = (1..=8).map(|i| spec(&format!("doc-{i:02}"))).collect();
		q.enqueue_wave("worker", None, items).unwrap();
		for i in 1..=5 {
			let id = format!("doc-{i:02}");
			q.items.get_mut(&id).unwrap().status = QueueItemStatus::Running;
			let cancelled = q.record_logical_failure(&id, "bad schema".into());
			if i == 5 {
				assert_eq!(cancelled, ["doc-06", "doc-07", "doc-08"]);
			} else {
				assert!(cancelled.is_empty());
			}
		}
		assert!(q.circuit_breaker.tripped);
		assert_eq!(q.runnable_count(), 0);
		assert_eq!(q.manifest(q.current_wave.as_ref().unwrap()).cancelled, 3);
		assert!(
			q.record_logical_failure("doc-05", "replay".into())
				.is_empty()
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
		assert!(!q.circuit_breaker.tripped);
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
		q.bind_child_task("draft", first);
		let pass = QueuePass {
			choice: Some(crate::topology::team::LoopChoice::Continue),
			content: "Revise".into(),
		};
		q.items.get_mut("draft").unwrap().pass = Some(pass.clone());
		q = serde_json::from_value(serde_json::to_value(q).unwrap()).unwrap();
		q.bind_child_task("draft", first);
		assert_eq!(q.items["draft"].pass, Some(pass));
		q.record_transient_failure("draft", "Disconnected".into());
		assert_eq!(q.next_dispatch_batch(admit(t(1))), ["draft"]);
		q.bind_child_task("draft", uuid::Uuid::new_v4());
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
		q.bind_child_task(&batch[0], t1);
		q.bind_child_task(&batch[1], t2);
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
		assert!(!q.circuit_breaker.tripped);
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
		q.record_acp_sign_in_required("a", alice.clone(), "req-a".into());
		q.record_acp_allowance_exhausted("b", &alice, None, "alice quota".into());
		let alice_gen = q.outage_hold.as_ref().unwrap().generation;
		q.record_acp_allowance_exhausted("c", &bob, None, "bob quota".into());
		let bob_gen = q.outage_hold.as_ref().unwrap().generation;
		assert_ne!(alice_gen, bob_gen);

		// Releasing sign-in only resets item a, leaving allowance-exhausted b and c intact.
		q.resume_after_sign_in();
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
}
