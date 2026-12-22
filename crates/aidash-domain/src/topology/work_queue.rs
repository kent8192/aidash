//! Pure domain state machine for Work Queues, congestion-driven dynamic scaling,
//! the Breaker Hold, per-item Item Output Folders, and ACP External Agent
//! concurrency and Shared Outage contracts (ADR 0193, ADR 0244).
pub mod delivery;
pub mod execution;
pub mod resolver;

pub use resolver::{
	ItemActivity, ItemWaitResolver, ParticipantActivity, ParticipantWaitResolver,
	QueueAdmissionWait,
};

use super::{QueueItemInput, QueueItemSpec};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default initial concurrency for slow-start dynamic scaling.
pub const DEFAULT_INITIAL_CONCURRENCY: u32 = 4;
/// Default consecutive initial-failure threshold before a queue enters a Breaker Hold.
pub const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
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
	/// Whether the queue is in a Breaker Hold.
	pub circuit_broken: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub breaker_hold: Option<BreakerHoldView>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_hold: Option<SignInHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_hold: Option<SharedOutageHold>,
	pub items: Vec<ManifestEntry>,
}

/// Backward-compatible durable Pilot Gate state held on [`WorkQueueState`]
/// (ADR 0238 Section 4, #1846, #1849).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PilotGateState {
	#[serde(default)]
	pub config: crate::settlement::PilotGateConfig,
	#[serde(default = "default_config_generation")]
	pub config_generation: u64,
	/// Cumulative count of items submitted across all waves (never resets on
	/// new small waves so splitting cannot bypass `bulk_threshold`).
	#[serde(default)]
	pub cumulative_submitted_items: u32,
	#[serde(default)]
	pub pilot_items: BTreeSet<String>,
	#[serde(default)]
	pub pilot_verifier_items: BTreeSet<String>,
	#[serde(default)]
	pub producer: String,
	#[serde(default)]
	pub consumer: String,
	#[serde(default)]
	pub tools_fingerprint: String,
	#[serde(default)]
	pub destination: String,
	#[serde(default = "default_pilot_verification")]
	pub verification: crate::settlement::PilotVerificationOutcome,
}

fn default_config_generation() -> u64 {
	1
}

fn default_pilot_verification() -> crate::settlement::PilotVerificationOutcome {
	crate::settlement::PilotVerificationOutcome::PendingPilot
}

impl Default for PilotGateState {
	fn default() -> Self {
		Self {
			config: crate::settlement::PilotGateConfig::default(),
			config_generation: default_config_generation(),
			cumulative_submitted_items: 0,
			pilot_items: BTreeSet::new(),
			pilot_verifier_items: BTreeSet::new(),
			producer: String::new(),
			consumer: String::new(),
			tools_fingerprint: String::new(),
			destination: String::new(),
			verification: default_pilot_verification(),
		}
	}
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
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_hold: Option<SignInHold>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_hold: Option<SharedOutageHold>,
	#[serde(default)]
	pub pilot_gate: PilotGateState,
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
			sign_in_hold: None,
			outage_hold: None,
			pilot_gate: PilotGateState::default(),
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
					attempts: 0,
					capacity_returns: 0,
					child_task_id: None,
					retry_of: None,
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
		// Failures of a queue that ran dry were final; new items must not
		// reopen them.
		if self.circuit_breaker.hold.is_none()
			&& self.items.values().all(|item| item.status.is_terminal())
		{
			self.circuit_breaker.unsettled.clear();
		}
		self.wave_counter = self.wave_counter.saturating_add(1);
		let added_count = u32::try_from(added.len()).unwrap_or(u32::MAX);
		self.pilot_gate.cumulative_submitted_items = self
			.pilot_gate
			.cumulative_submitted_items
			.saturating_add(added_count);
		if self.pilot_gate.pilot_items.is_empty()
			&& self.pilot_gate.cumulative_submitted_items > self.pilot_gate.config.bulk_threshold
			&& let Some(first_item) = added.first()
		{
			self.pilot_gate.pilot_items.insert(first_item.clone());
		}
		self.items.extend(batch);
		self.current_wave = Some(wave.clone());
		Ok((wave, added))
	}

	/// Return the dispatch role of `item_id` for unified admission evaluation.
	pub fn dispatch_role(&self, item_id: &str) -> crate::settlement::DispatchRole {
		if self.pilot_gate.pilot_verifier_items.contains(item_id) {
			crate::settlement::DispatchRole::PilotVerifierConsumer
		} else if self.pilot_gate.pilot_items.contains(item_id) {
			crate::settlement::DispatchRole::PilotSample
		} else {
			crate::settlement::DispatchRole::BulkItem
		}
	}

	pub fn is_pilot_item(&self, item_id: &str) -> bool {
		self.pilot_gate.pilot_items.contains(item_id)
	}

	pub fn designate_pilot_item(&mut self, item_id: impl Into<String>) {
		self.pilot_gate.pilot_items.insert(item_id.into());
	}

	pub fn designate_pilot_verifier_item(&mut self, item_id: impl Into<String>) {
		self.pilot_gate.pilot_verifier_items.insert(item_id.into());
	}

	/// Update the bound `(producer, consumer, tools_fingerprint, destination)`.
	/// Any change bumps `config_generation` and resets verification to `PendingPilot`.
	pub fn update_pilot_binding(
		&mut self,
		producer: impl Into<String>,
		consumer: impl Into<String>,
		tools_fingerprint: impl Into<String>,
		destination: impl Into<String>,
	) -> bool {
		let producer = producer.into();
		let consumer = consumer.into();
		let tools_fingerprint = tools_fingerprint.into();
		let destination = destination.into();
		if self.pilot_gate.producer == producer
			&& self.pilot_gate.consumer == consumer
			&& self.pilot_gate.tools_fingerprint == tools_fingerprint
			&& self.pilot_gate.destination == destination
		{
			return false;
		}
		self.pilot_gate.producer = producer;
		self.pilot_gate.consumer = consumer;
		self.pilot_gate.tools_fingerprint = tools_fingerprint;
		self.pilot_gate.destination = destination;
		self.pilot_gate.config_generation = self.pilot_gate.config_generation.saturating_add(1);
		self.pilot_gate.verification = crate::settlement::PilotVerificationOutcome::PendingPilot;
		true
	}

	/// Update Pilot Gate thresholds. Any change bumps `config_generation` and
	/// resets verification so existing waivers/receipts cannot bypass new rules.
	pub fn update_pilot_config(&mut self, config: crate::settlement::PilotGateConfig) -> bool {
		if self.pilot_gate.config == config {
			return false;
		}
		self.pilot_gate.config = config;
		self.pilot_gate.config_generation = self.pilot_gate.config_generation.saturating_add(1);
		self.pilot_gate.verification = crate::settlement::PilotVerificationOutcome::PendingPilot;
		true
	}

	pub fn record_pilot_verification(
		&mut self,
		outcome: crate::settlement::PilotVerificationOutcome,
	) {
		self.pilot_gate.verification = outcome;
	}

	pub fn waive_pilot_gate(
		&mut self,
		waived_by: impl Into<String>,
		reason: crate::settlement::NonEmptyReason,
	) {
		self.pilot_gate.verification =
			crate::settlement::PilotVerificationOutcome::ExplicitWaiver {
				config_generation: self.pilot_gate.config_generation,
				waived_by: waived_by.into(),
				reason,
			};
	}

	/// Single pure admission decision unifying Circuit Breaker / Breaker Hold,
	/// Pilot Gate, and Intervention escalation (ADR 0238 Section 4).
	pub fn evaluate_admission(
		&self,
		item_id: &str,
		role: crate::settlement::DispatchRole,
		now: DateTime<Utc>,
	) -> crate::settlement::QueueAdmissionDecision {
		let _ = item_id;
		let input = crate::settlement::QueueAdmissionInput {
			breaker_held: self.circuit_breaker.tripped,
			config: self.pilot_gate.config,
			cumulative_submitted_items: self.pilot_gate.cumulative_submitted_items,
			producer: self.pilot_gate.producer.clone(),
			consumer: self.pilot_gate.consumer.clone(),
			tools_fingerprint: self.pilot_gate.tools_fingerprint.clone(),
			destination: self.pilot_gate.destination.clone(),
			config_generation: self.pilot_gate.config_generation,
			verification: self.pilot_gate.verification.clone(),
			role,
		};
		crate::settlement::evaluate_queue_admission(&input, now)
	}

	pub fn item_admitted(&self, item_id: &str, now: DateTime<Utc>) -> bool {
		matches!(
			self.evaluate_admission(item_id, self.dispatch_role(item_id), now),
			crate::settlement::QueueAdmissionDecision::Admit(_)
		)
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
					&& !item.judgment_hold
					&& self.item_admitted(&item.item_id, now)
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
		if self.available_slots(admission) == 0 {
			return false;
		}
		if self
			.items
			.values()
			.any(|item| item.status == QueueItemStatus::Pending)
		{
			return self.items.values().any(|item| {
				item.status == QueueItemStatus::Pending
					&& !item.awaiting_correction
					&& self.item_admitted(&item.item_id, admission.now)
			});
		}
		true
	}

	pub(super) fn available_slots(&self, admission: DispatchAdmission) -> usize {
		self.dispatch_slots(admission).unwrap_or_default()
	}

	fn take_pending(&mut self, admission: DispatchAdmission, maximum: usize) -> Vec<String> {
		let slots = self.available_slots(admission);
		if slots == 0 {
			return Vec::new();
		}
		let eligible = self.items.values().filter(|item| {
			item.status == QueueItemStatus::Pending
				&& !item.awaiting_correction
				&& !item.judgment_hold
				&& self.item_admitted(&item.item_id, admission.now)
		});
		// Breaker Hold retries go first (#1849). The batch is returned in item
		// order, which is how the Journal compares it.
		let (retries, fresh): (Vec<_>, Vec<_>) = eligible.partition(|item| item.retry_of.is_some());
		let mut ids: Vec<String> = retries
			.into_iter()
			.chain(fresh)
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
		item.summary = summary;
		item.error = None;
		item.acp = acp;
		self.circuit_breaker.successes = self.circuit_breaker.successes.saturating_add(1);
		self.circuit_breaker.consecutive_logical_failures = 0;
		// The breaker can no longer trip, so earlier failures are final.
		self.circuit_breaker.unsettled.clear();
		self.reopen_held();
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
	/// unless the initial consecutive-failure circuit breaker trips, which holds
	/// dispatch: the Breaker Hold. Returns whether this failure started one.
	pub fn record_logical_failure(&mut self, item_id: &str, error: String) -> bool {
		match self.items.get_mut(item_id) {
			Some(item) if !item.status.is_terminal() => {
				item.status = QueueItemStatus::Failed;
				item.error = Some(error.clone());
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
				"Circuit breaker tripped after {} consecutive initial failures (last: {error}).",
				breaker.consecutive_logical_failures
			),
			failed_items: std::mem::take(&mut breaker.unsettled),
		});
		true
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
		self.circuit_breaker.consecutive_logical_failures = 0;
		for id in hold.failed_items {
			if let Some(item) = self.items.get_mut(&id)
				&& item.status == QueueItemStatus::Failed
			{
				item.status = QueueItemStatus::Pending;
				item.retry_of = item.child_task_id.take().or(item.retry_of);
				item.pass = None;
				item.attempts = 0;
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
			reason: hold.reason.clone(),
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
		if let Some(item) = self.items.get_mut(item_id) {
			item.status = QueueItemStatus::WaitingOutage;
			item.error = Some(reason.clone());
		}
		self.outage_hold = Some(SharedOutageHold {
			dependency_scope: format!("acp:{}:{}", profile.requester, profile.harness),
			reason,
			reset_at,
			metered_fallback_forbidden: true,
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
		self.sign_in_hold = None;
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::WaitingOutage {
				item.status = QueueItemStatus::Pending;
			}
		}
	}

	pub fn resume_after_outage(&mut self) {
		self.outage_hold = None;
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::WaitingOutage {
				item.status = QueueItemStatus::Pending;
			}
		}
	}

	/// Close the queue: nothing new is enqueued or dispatched, and every
	/// unsettled item reads cancelled. A Flow stop, a Card stop and a cancelled
	/// Conductor Run all close queues this way (#1408, #1396). Returns the child
	/// Task IDs of the items that were under way, whose Runs the host cancels.
	/// A Breaker Hold's failed items stay failed: closing makes them final.
	pub fn close(&mut self, reason: &str) -> Vec<uuid::Uuid> {
		self.stopped = true;
		let mut running_tasks = Vec::new();
		for item in self.items.values_mut() {
			if item.status == QueueItemStatus::Pending {
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
			} else if matches!(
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
			circuit_breaker_reason: self
				.circuit_breaker
				.hold
				.as_ref()
				.map(|hold| hold.reason.clone()),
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
			circuit_broken: self.breaker_hold().is_some(),
			breaker_hold: self.breaker_hold(),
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

	fn verified_receipt(
		deliverable_id: crate::settlement::DeliverableId,
		config_gen: u64,
		ch: char,
		at: DateTime<Utc>,
	) -> crate::settlement::ConsumerReceipt {
		let digest = crate::settlement::Sha256Digest::parse(&ch.to_string().repeat(64)).unwrap();
		crate::settlement::ConsumerReceipt::new(
			deliverable_id,
			"worker",
			"collector",
			"tools-v1",
			"drive://out",
			config_gen,
			digest,
			crate::settlement::VerificationAuthority::IntendedConsumerRole {
				role: "collector".into(),
			},
			at,
		)
		.unwrap()
	}

	#[test]
	fn pilot_gate_948_items_admits_pilot_and_verifier_without_wave_manifest_deadlock() {
		let mut q = WorkQueueState::new("bulk-ocr", Some(4));
		q.update_pilot_binding("worker", "collector", "tools-v1", "drive://out");
		let specs: Vec<_> = (1..=948).map(|i| spec(&format!("item-{i:04}"))).collect();
		q.enqueue_wave("worker", None, specs).unwrap();
		assert_eq!(q.pilot_gate.cumulative_submitted_items, 948);
		assert!(q.is_pilot_item("item-0001"));
		assert!(!q.is_pilot_item("item-0002"));

		// Only the pilot sample may dispatch while verification is pending.
		assert!(q.can_start(admit(t(0))));
		let first = q.next_dispatch_item(admit(t(0)));
		assert_eq!(first.as_deref(), Some("item-0001"));
		assert_eq!(q.next_dispatch_item(admit(t(0))), None);
		assert!(!q.can_start(admit(t(0))));
		assert_eq!(
			q.evaluate_admission("item-0002", crate::settlement::DispatchRole::BulkItem, t(0)),
			crate::settlement::QueueAdmissionDecision::HoldWaitingForPilot {
				wake_conductor_on_pilot_end: true,
			}
		);

		// A verifier consumer item passes the gate without occupying a blocked bulk slot.
		q.enqueue_wave("collector", None, vec![spec("verify-pilot-1")])
			.unwrap();
		q.designate_pilot_verifier_item("verify-pilot-1");
		assert_eq!(
			q.next_dispatch_item(admit(t(1))),
			Some("verify-pilot-1".into())
		);
		assert_eq!(q.next_dispatch_item(admit(t(1))), None);

		// Binding a ConsumerReceipt directly to one Delivery releases bulk items
		// once recorded, without waiting for the 948-item wave manifest.
		let mut delivery = delivery::Delivery::new("collector".into(), None);
		assert!(
			delivery
				.bind_consumer_receipt(
					"bulk-ocr",
					"item-0001",
					verified_receipt(
						crate::settlement::DeliverableId::new(),
						q.pilot_gate.config_generation,
						'a',
						t(2),
					),
				)
				.is_err(),
			"undelivered record must not accept a receipt"
		);
		delivery.destination = delivery::Destination::Queue {
			queue: "verify".into(),
			item: "verify-pilot-1".into(),
		};
		let receipt = verified_receipt(
			crate::settlement::DeliverableId::new(),
			q.pilot_gate.config_generation,
			'a',
			t(2),
		);
		let wq_binding = delivery
			.bind_consumer_receipt("bulk-ocr", "item-0001", receipt.clone())
			.unwrap();
		assert!(matches!(
			wq_binding,
			crate::settlement::DeliverableBinding::WorkQueueDelivery { .. }
		));
		assert!(matches!(
			delivery.consumer_verified_binding(),
			Some(crate::settlement::DeliverableBinding::ConsumerVerified { .. })
		));

		q.record_pilot_verification(crate::settlement::PilotVerificationOutcome::Verified {
			receipt,
		});
		assert_eq!(
			q.next_dispatch_item(admit(t(3))).as_deref(),
			Some("item-0002")
		);
	}

	#[test]
	fn small_waves_accumulate_past_threshold_and_config_changes_invalidate_clearance() {
		let mut q = WorkQueueState::new("small-waves", Some(10));
		q.update_pilot_binding("worker", "collector", "tools-v1", "drive://out");
		let wave1: Vec<_> = (1..=5).map(|i| spec(&format!("w1-{i}"))).collect();
		let wave2: Vec<_> = (1..=5).map(|i| spec(&format!("w2-{i}"))).collect();
		q.enqueue_wave("worker", None, wave1).unwrap();
		// AIMD starts at concurrency 4 even when the cap is 10; drain wave 1 completely
		// to prove all 5 items dispatch before the cumulative threshold (10) is crossed.
		let w1_first = q.next_dispatch_batch(admit(t(0)));
		assert_eq!(w1_first.len(), 4);
		for id in &w1_first {
			q.record_success(id, None, None);
		}
		let w1_rest = q.next_dispatch_batch(admit(t(0)));
		assert_eq!(w1_rest.len(), 1);
		for id in &w1_rest {
			q.record_success(id, None, None);
		}
		q.enqueue_wave("worker", None, wave2).unwrap();
		assert_eq!(q.pilot_gate.cumulative_submitted_items, 10);
		let w2_first = q.next_dispatch_batch(admit(t(1)));
		assert_eq!(w2_first.len(), 4);
		for id in &w2_first {
			q.record_success(id, None, None);
		}
		let w2_rest = q.next_dispatch_batch(admit(t(1)));
		assert_eq!(w2_rest.len(), 1);
		for id in &w2_rest {
			q.record_success(id, None, None);
		}

		// Third small wave (5 items) crosses cumulative threshold 10 -> 15.
		let wave3: Vec<_> = (1..=5).map(|i| spec(&format!("w3-{i}"))).collect();
		q.enqueue_wave("worker", None, wave3).unwrap();
		assert_eq!(q.pilot_gate.cumulative_submitted_items, 15);
		assert!(q.is_pilot_item("w3-1"));
		assert_eq!(q.next_dispatch_batch(admit(t(2))), vec!["w3-1"]);

		// Explicit waiver is bound to current config_generation; changing tools invalidates it.
		let gen_before = q.pilot_gate.config_generation;
		q.waive_pilot_gate(
			"conductor",
			crate::settlement::NonEmptyReason::parse("Operator approved pilot").unwrap(),
		);
		assert_eq!(q.next_dispatch_item(admit(t(3))).as_deref(), Some("w3-2"));
		assert!(q.update_pilot_binding("worker", "collector", "tools-v2", "drive://out"));
		assert!(q.pilot_gate.config_generation > gen_before);
		assert_eq!(
			q.evaluate_admission("w3-3", crate::settlement::DispatchRole::BulkItem, t(4)),
			crate::settlement::QueueAdmissionDecision::HoldWaitingForPilot {
				wake_conductor_on_pilot_end: true,
			}
		);
		assert_eq!(q.next_dispatch_item(admit(t(4))), None);
	}

	#[test]
	fn unverifiable_and_repair_exhaustion_and_breaker_precedence_unify() {
		let mut q = WorkQueueState::new("intervene", Some(4));
		let cfg = crate::settlement::PilotGateConfig {
			bulk_threshold: 1,
			max_repair_attempts: 2,
			unverifiable_deadline_secs: 60,
		};
		q.update_pilot_config(cfg);
		q.enqueue_wave("worker", None, vec![spec("a"), spec("b")])
			.unwrap();
		q.record_pilot_verification(crate::settlement::PilotVerificationOutcome::Unverifiable {
			attempts: 1,
			first_observed_at: t(0),
			reason: crate::settlement::UnverifiableReason::PermissionPending,
		});
		assert_eq!(
			q.evaluate_admission("b", crate::settlement::DispatchRole::BulkItem, t(59)),
			crate::settlement::QueueAdmissionDecision::HoldUnverifiable {
				reason: crate::settlement::UnverifiableReason::PermissionPending,
				deadline_at: t(60),
			}
		);
		assert_eq!(
			q.evaluate_admission("b", crate::settlement::DispatchRole::BulkItem, t(60)),
			crate::settlement::QueueAdmissionDecision::RequireIntervention {
				reason: crate::settlement::PilotInterventionReason::UnverifiableDeadlineExceeded,
			}
		);

		q.record_pilot_verification(
			crate::settlement::PilotVerificationOutcome::RepairableFailure {
				attempts: 2,
				reason: crate::settlement::NonEmptyReason::parse("digest mismatch").unwrap(),
			},
		);
		assert_eq!(
			q.evaluate_admission("b", crate::settlement::DispatchRole::BulkItem, t(61)),
			crate::settlement::QueueAdmissionDecision::RequireIntervention {
				reason: crate::settlement::PilotInterventionReason::RepairBudgetExhausted,
			}
		);

		// Breaker hold overrides even PilotSample / PilotVerifierConsumer.
		q.circuit_breaker.tripped = true;
		assert_eq!(
			q.evaluate_admission("a", crate::settlement::DispatchRole::PilotSample, t(62)),
			crate::settlement::QueueAdmissionDecision::HeldByBreaker
		);
		assert_eq!(q.next_dispatch_item(admit(t(62))), None);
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
