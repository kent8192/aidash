//! Fail-closed boundaries for decision authority, physical requests and durable evidence.
use crate::Result;
use aidash_domain::decision::*;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

/// A Node-owned disclosure adapter constructs these views after source/provenance checks.
/// Unknown or forbidden events are absent and remain protected in the original history.
#[derive(Debug, Clone, Default)]
pub struct Disclosure {
	pub goal: Option<String>,
	pub conversation: BTreeMap<usize, String>,
	pub tool_inputs: BTreeMap<usize, Value>,
	pub sources: Vec<SourcePin>,
	pub source_expiry: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct Approval {
	pub restrictions: Restrictions,
	/// Full-state retention must already be explicitly authorized for this tenant/Node.
	pub state_retention: policy::StateRetention,
}

#[async_trait]
pub trait DecisionAuthority: Send + Sync {
	/// Checks exact catalog/configuration pins, decision.invoke and permitted disclosure.
	/// Called again before each physical dispatch, including Shadow and retries.
	async fn check(
		&self,
		boundary: &Boundary,
		decider: &DeciderPin,
		sources: &[SourcePin],
	) -> Result<Approval>;
}

/// The transport must send precisely these bytes, with no automatic retry/redirect.
#[derive(Debug, Clone)]
pub struct PreparedRequest {
	pub body: Vec<u8>,
	pub questions: Questions,
}
impl PreparedRequest {
	pub fn digest(&self) -> String {
		use sha2::{Digest, Sha256};
		format!("sha256:{:x}", Sha256::digest(&self.body))
	}
}

/// Safe dispatch categories; raw responses and transport errors never enter evidence.
/// A provider failure or invalid answers make the Route unavailable, so the next
/// Route is tried; a refusal fails closed (ADR 0066).
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
	/// Transport failure, timeout, 404, 429 or 5xx.
	#[error(transparent)]
	ProviderFailure(#[from] crate::Error),
	#[error("invalid decision answers")]
	InvalidAnswers,
	/// 400, 401, 402, 403 or 413: no other Route would be treated differently.
	#[error("decision provider refused the request with HTTP {0}")]
	Refused(u16),
}

#[async_trait]
pub trait DecisionProvider: Send + Sync {
	/// Opaque identity of this concrete adapter in the trusted Node Provider catalog.
	/// It must match the admitted implementation, independently of the protocol/config.
	fn implementation_id(&self) -> &str;
	fn configuration_digest(&self) -> Result<String>;
	/// Split only under factual constraints of the Route's external provider.
	/// All question IDs must occur exactly once; no state/candidate truncation is allowed.
	fn plan(
		&self,
		route: usize,
		state: &Value,
		questions: &Questions,
	) -> Result<Vec<PreparedRequest>>;
	/// Credential availability and request construction failures happen before
	/// reserving a physical call. The returned transport retains the exact request;
	/// dispatch obtains the short-lived call credential immediately before I/O, so a
	/// reservation wait never outlives it, and must not repeat request construction.
	/// Credentials never enter the planned body or error messages. `attempt` is the
	/// Decision Attempt the physical call will be reserved as, and is its call identity.
	async fn prepare(
		&self,
		outside: &mut crate::OutsideTx,
		route: usize,
		request: &PreparedRequest,
		attempt: Uuid,
	) -> Result<Box<dyn PreparedDispatch + '_>>;
}

/// A response's validated answers or safe failure, alongside independently known provider facts.
/// Even an invalid answer can have a known reported charge. Never invent metadata on an outage.
pub struct ReportedDispatch {
	pub result: std::result::Result<BTreeMap<String, Probability>, DispatchError>,
	pub provider_report: AttemptProviderReport,
}

/// A fully constructed transport consumed by one reserved physical attempt.
#[async_trait]
pub trait PreparedDispatch: Send {
	/// The portable engine uses this method. Legacy/custom transports explicitly report
	/// Unknown; concrete production providers override it to retain actual provider facts.
	async fn dispatch_reported(
		self: Box<Self>,
		outside: &mut crate::OutsideTx,
	) -> ReportedDispatch {
		ReportedDispatch {
			result: self.dispatch(outside).await,
			provider_report: AttemptProviderReport::Unknown,
		}
	}
	/// One physical HTTP attempt, with strict model/type/coverage/finite-probability checks.
	async fn dispatch(
		self: Box<Self>,
		outside: &mut crate::OutsideTx,
	) -> std::result::Result<BTreeMap<String, Probability>, DispatchError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRecord {
	pub attempt: Uuid,
	pub decision: Uuid,
	pub boundary: Boundary,
	pub decider: DeciderPin,
	pub binding_restrictions: Restrictions,
	/// The Decider Route the attempt asked; its decision identity commits to it.
	pub route: u32,
	pub request_digest: String,
	pub state_digest: String,
	pub questions: Vec<String>,
	/// Commits to the definitions of `questions`, which the request carried.
	pub question_digest: String,
	pub mode: Mode,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPermit {
	pub record: DispatchRecord,
	pub owner_receipts: BTreeMap<String, Uuid>,
}

/// Durable recovery data; pending reservations are returned as Uncertain.
#[derive(Debug, Clone)]
pub struct RecoveredAttempt {
	pub provider_report: AttemptProviderReport,
	pub permit: DispatchPermit,
	pub status: AttemptStatus,
	pub answers: Option<BTreeMap<String, Probability>>,
}
#[derive(Debug, Clone)]
pub enum Reservation {
	Fresh(DispatchPermit),
	Recovered(RecoveredAttempt),
}

#[async_trait]
pub trait DecisionJournal: Send + Sync {
	/// The persistence clock, also used to discard state that expired during dispatch.
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	/// Load every charged attempt for this stable decision under the current lease.
	/// Verify the current boundary's worker/run revision before returning; the saved
	/// records retain the original worker fence. An Applied/Shadow decision returns
	/// Conflict so the caller reloads the authoritative Run instead of overwriting
	/// its outcome/state. Rejected snapshots may be resumed with the same charges;
	/// earlier evidence snapshots must remain immutable in the journal.
	/// Source/invocation revocation must still allow this fenced recovery and rejection
	/// evidence persistence, without authorizing state disclosure or context application.
	/// Never infer that a pending attempt was not dispatched. Only durably Answered
	/// records may supply reusable answers.
	async fn recover(
		&self,
		outside: &mut crate::OutsideTx,
		decision: Uuid,
		boundary: &Boundary,
	) -> Result<Vec<RecoveredAttempt>>;
	/// Every owner atomically checks pinned/current allowances and durably charges all
	/// local generated ancestors. Waits for all remote owner receipts and commits the
	/// dispatch record before returning. Concurrent reservations must not overspend.
	/// A returned permit stays charged even if the worker dies before transport returns.
	/// Atomically deduplicate by stable decision/attempt identity. A previously
	/// charged attempt returns Recovered, never a fresh dispatch permission or charge.
	/// Reject changed immutable inputs/pins/Binding restrictions and overlapping
	/// question coverage from another plan. Current lease checks still apply.
	async fn reserve(
		&self,
		outside: &mut crate::OutsideTx,
		record: &DispatchRecord,
	) -> Result<Reservation>;
	/// Stores validated answers or safe failure/uncertainty without raw provider bodies.
	/// Persisted answered attempts are the only possible recovery source. NotDispatched
	/// records a charged reservation stopped by the post-reservation authority check;
	/// it must never become a fresh dispatch permission automatically.
	async fn finish_attempt(
		&self,
		outside: &mut crate::OutsideTx,
		permit: &DispatchPermit,
		answers: Option<&BTreeMap<String, Probability>>,
		status: AttemptStatus,
	) -> Result<()>;
	/// Atomically stores answers/status and actual provider facts. A journal that only
	/// implements the legacy finish method may accept Unknown, never silently discard
	/// a known report. Physical charges remain spent on any persistence failure.
	async fn finish_reported_attempt(
		&self,
		outside: &mut crate::OutsideTx,
		permit: &DispatchPermit,
		answers: Option<&BTreeMap<String, Probability>>,
		status: AttemptStatus,
		provider_report: &AttemptProviderReport,
	) -> Result<()> {
		provider_report.validate()?;
		if *provider_report != AttemptProviderReport::Unknown {
			return Err(crate::Error::Invalid(
				"decision journal cannot retain provider reports".into(),
			));
		}
		self.finish_attempt(outside, permit, answers, status).await
	}
	/// Records one approval decision (ADR 0077) after it replays: the evidence is
	/// valid, its Boundary names the current lease and the verdict follows from
	/// its answers. An approval decision changes no context and retains no state.
	/// Its identity commits to the approval, the Decider, the Route and the state,
	/// not to the worker, so judging again after a crash reproduces it: a
	/// decision whose identity is already recorded keeps the earlier record and
	/// succeeds. Revocation of the Decider must still allow recording a decision
	/// without a verdict. Recovery of a committed approval decision must keep
	/// returning its charged attempts, so judging again reuses their answers.
	async fn commit_approval(
		&self,
		outside: &mut crate::OutsideTx,
		evidence: &ApprovalEvidence,
	) -> Result<()>;
}

/// The Decider of one hook bound to one Run and the Node adapters that serve its
/// decisions during one step.
#[async_trait]
pub trait ApprovalRecovery: Send + Sync {
	async fn judge(
		&self,
		outside: &mut crate::OutsideTx,
		gate: &crate::decision::DecisionGate<'_>,
		judgement: &crate::decision::Judgement<'_>,
	) -> Result<crate::decision::Ruling>;
}

pub struct DecisionPorts<'a> {
	pub recovery: Option<Box<dyn ApprovalRecovery + 'a>>,
	pub decider: BoundDecider,
	pub definition: aidash_domain::registry::Entry,
	pub authority: Box<dyn DecisionAuthority + 'a>,
	pub journal: Box<dyn DecisionJournal + 'a>,
	pub provider: Box<dyn DecisionProvider + 'a>,
}
