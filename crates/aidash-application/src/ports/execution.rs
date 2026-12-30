//! Durable operations required by the agent use case. Implementations retain
//! lease/revision fences, transaction-scoped authority, audit, and outbox writes.
use crate::{Result, ports::ModelProvider};
use aidash_domain::tool::outside::mcp::McpFailure;
use aidash_domain::{
	model::ModelConfig,
	provider::{
		ContentPart, ModelRequest, ModelResponse, ToolCall, ToolSpec,
		progress::{InferenceAttemptId, InferenceProgress, ProgressOutcome},
		usage::{UsageDispatch, UsageOutcome},
	},
	registry::{EntityRef, Entry},
	*,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ThreadEvent {
	pub thread_id: Option<Uuid>,
	pub completion_message_id: Option<Uuid>,
	pub generation: i64,
	pub task_id: Uuid,
	pub status: String,
	pub outcome: Option<aidash_domain::goal::TaskOutcome>,
	pub outcome_reason: Option<String>,
	/// A Duty event delivered to this Run, which booked it (#1011): its
	/// trigger and content, given to the model as data.
	pub duty_event: Option<serde_json::Value>,
}

impl ThreadEvent {
	pub fn ends_wait_for(&self, task: Uuid) -> bool {
		self.duty_event.is_none()
			&& self.task_id == task
			&& aidash_domain::WaitFilter::ENDING.contains(&self.status.as_str())
	}
}

/// The Thread task changes a waiting Run is told about.
#[derive(Debug, Clone, Default)]
pub struct WaitEvents {
	pub events: Vec<ThreadEvent>,
	pub next_cursor: i64,
	pub has_more: bool,
	pub upper_bound_gen: i64,
}

/// Validated projection of the registered agent configuration used by execution.
pub struct ExecutionAgent {
	/// `None` only for Script Runner, whose Run never reaches a model step.
	pub model: Option<EntityRef>,
	pub instructions: String,
	pub knowledge_digest: Option<String>,
	/// How many Reference files this version binds; the model is told only this.
	pub reference_files: usize,
	pub tools: Vec<EntityRef>,
	pub skills: Vec<EntityRef>,
	pub conversation_memory: bool,
	/// Opt-in Context Policy from the immutable Agent version.
	pub context_policy: Option<aidash_domain::context::policy::ContextPolicy>,
	/// The server supplies a fixed Run ceiling. Shared Tool Slots also bound each batch.
	pub tool_parallelism: usize,
	/// Pinned through the Run's Binding snapshot; `structured@4` when the
	/// definition names none.
	pub harness_contract: aidash_domain::harness_contract::HarnessContract,
	/// As pinned through the Run's Binding snapshot; `None` means enabled
	/// (ADR 0115).
	pub prompt_cache: Option<aidash_domain::projection::PromptCache>,
	/// As pinned through the Run's Binding snapshot; `None` means `auto`
	/// (ADR 0267).
	pub prompt_cache_ttl: Option<aidash_domain::projection::PromptCacheTtl>,
}

impl ExecutionAgent {
	/// The model a step that calls one uses.
	pub fn required_model(&self) -> Result<&EntityRef> {
		self.model
			.as_ref()
			.ok_or_else(|| crate::Error::Invalid("task_model_required".into()))
	}
}
/// One External service a Run's Scratch Space can use now (#738), as its
/// starting instructions describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalServiceLine {
	pub id: String,
	/// The address code in the Execution Pod calls, through its proxy.
	pub url: String,
	pub methods: Vec<String>,
	/// The registry entry's English description; empty when it has none.
	pub description: String,
}
pub struct InvocationOutcome {
	pub agent_refusal: bool,
	pub status: aidash_domain::invocation::InvocationState,
	pub result: Option<Value>,
	pub uncertain_reason: Option<String>,
	pub retrying: bool,
	/// Nothing was sent for this call before: it is new, was refused, or its only
	/// attempt was not delivered.
	pub unexecuted: bool,
}
/// Tenant-configured Goal judge models and cross-family policy (ADR 0270).
#[derive(Debug, Clone, Default)]
pub struct TenantGoalJudgeConfig {
	pub models: Vec<Entry>,
	pub require_distinct_judge_family: bool,
}

/// One call journaled by Tool Batch admission.
pub struct BatchInvocation<'a> {
	pub key: &'a str,
	pub name: &'a str,
	pub input: &'a Value,
}
/// The process's Tool Parallelism ceiling, shared by every worker in the process.
/// Each executing call of any Run holds one permit.
#[derive(Clone)]
pub struct ToolSlots {
	ceiling: usize,
	permits: Arc<tokio::sync::Semaphore>,
}
impl ToolSlots {
	pub fn new(ceiling: usize) -> Self {
		let ceiling = ceiling.max(1);
		Self {
			ceiling,
			permits: Arc::new(tokio::sync::Semaphore::new(ceiling)),
		}
	}
	pub fn ceiling(&self) -> usize {
		self.ceiling
	}
	/// Wait in FIFO order. A call never holds a permit while waiting for another.
	pub async fn acquire(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
		self.permits
			.clone()
			.acquire_owned()
			.await
			.map_err(|_| crate::Error::Conflict("tool slots closed".into()))
	}
}
pub struct HumanMediaBatch {
	pub references: Vec<(i64, aidash_domain::media::MediaReference)>,
	pub parts: Vec<ContentPart>,
	/// Stored images and audio that `parts` only refers to. Their first bytes
	/// are still to be checked: content that does not match its declared type
	/// stops the step, also for a model that is not shown it.
	pub withheld: Vec<aidash_domain::media::MediaHandle>,
	pub through_seq: Option<i64>,
	pub has_more: bool,
}
pub type Tools = BTreeMap<String, Arc<dyn ExecutionTool>>;
pub type ObservationFit<'a> = dyn Fn(usize, &Value) -> Result<bool> + Send + Sync + 'a;

/// What ended an in-flight inference before its response was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferenceInterruption {
	/// The Run's control became Cancelled.
	Cancelled,
	/// A Run input newer than the request's included input was accepted.
	Superseded,
}

/// Work Queue progress of one Task Plan Task. `done` counts every item that
/// ended; `completed`, `failed` and `cancelled` say how (#1902).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueueProgress {
	pub done: u32,
	#[serde(default)]
	pub completed: u32,
	#[serde(default)]
	pub failed: u32,
	#[serde(default)]
	pub cancelled: u32,
	pub running: u32,
	pub left: u32,
}

impl From<aidash_domain::settlement::QueueOutcomeCounts> for QueueProgress {
	fn from(counts: aidash_domain::settlement::QueueOutcomeCounts) -> Self {
		Self {
			done: counts.done,
			completed: counts.completed,
			failed: counts.failed,
			cancelled: counts.cancelled,
			running: counts.running,
			left: counts.left,
		}
	}
}

impl From<QueueProgress> for aidash_domain::settlement::QueueOutcomeCounts {
	fn from(progress: QueueProgress) -> Self {
		Self {
			done: progress.done,
			completed: progress.completed,
			failed: progress.failed,
			cancelled: progress.cancelled,
			running: progress.running,
			left: progress.left,
		}
	}
}

/// What one Task Plan Task is doing and for how long (#1418 decision 6).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanTaskActivity {
	pub task: String,
	/// `ready`, `running`, `stopping`, `stopped`, `finished` or `failed`.
	pub execution: String,
	pub started_at: Option<chrono::DateTime<chrono::Utc>>,
	pub started_seconds_ago: Option<i64>,
	pub last_change_at: Option<chrono::DateTime<chrono::Utc>>,
	pub last_change_seconds_ago: Option<i64>,
	pub queue: Option<QueueProgress>,
}

/// A Conductor's Task Plan as the wait logic and the wake results read it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlanActivity {
	pub now: chrono::DateTime<chrono::Utc>,
	/// Tasks the Conductor waits on: member Tasks of Running or Stopping plan Tasks,
	/// without Work Queue item Tasks.
	pub wait_tasks: Vec<Uuid>,
	/// Plan Tasks that are Ready with all dependencies met.
	pub not_started: Vec<String>,
	pub tasks: Vec<PlanTaskActivity>,
	/// Set by [`ExecutionHome::plan_wake`], which reads it with the activity.
	#[serde(flatten, skip_serializing_if = "Option::is_none")]
	pub settlement: Option<PlanSettlement>,
}

fn is_zero(count: &usize) -> bool {
	*count == 0
}

/// What has settled in the Conductor's work, under the names `task_plan_read`
/// gives it, with the same counts for the same Run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlanSettlement {
	#[serde(rename = "settlement_rollup")]
	pub rollup: aidash_domain::settlement::WorkRollupSnapshot,
	pub deliverables: aidash_domain::settlement::DeliverableCounts,
	/// The newest technical failures, at most [`PlanFailure::LIST_LIMIT`].
	#[serde(rename = "failed_tasks", skip_serializing_if = "Vec::is_empty")]
	pub failures: Vec<PlanFailure>,
	/// How many older ones that limit left out.
	#[serde(rename = "failed_tasks_omitted", skip_serializing_if = "is_zero")]
	pub failures_omitted: usize,
}

/// The technical failure that ended one Task of the Conductor's work.
///
/// The Conductor's Run may use the whole cause on its own Node (ADR 0253 Section
/// 2). The serialized form goes to the model, so it has the public code alone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlanFailure {
	pub task_id: Uuid,
	pub thread_id: Uuid,
	#[serde(flatten)]
	public: aidash_domain::settlement::PublicFailure,
	#[serde(skip)]
	cause: aidash_domain::settlement::FailureDisclosure,
	#[serde(skip)]
	retry_class: aidash_domain::settlement::RetryClass,
}

impl PlanFailure {
	pub const LIST_LIMIT: usize = 20;

	/// `retry_class` is the one of the whole settlement: a call that nobody
	/// recorded keeps a failure with a person that its cause alone would retry.
	pub fn new(
		task_id: Uuid,
		thread_id: Uuid,
		failure: &aidash_domain::settlement::BoundaryFailure,
		retry_class: aidash_domain::settlement::RetryClass,
	) -> Self {
		Self {
			task_id,
			thread_id,
			public: failure.disclose_external_or_model(),
			cause: failure.disclose_same_node_authorized(Some(thread_id), None, false),
			retry_class,
		}
	}

	/// Origin and code, for this Node only.
	pub fn cause(&self) -> &aidash_domain::settlement::FailureDisclosure {
		&self.cause
	}

	/// Who may retry the Task, as Reports and a Goal resume judge it. For this
	/// Node only.
	pub fn retry_class(&self) -> aidash_domain::settlement::RetryClass {
		self.retry_class
	}
}

/// What a gated wait asks the Card Writer to verify in the transaction that
/// saves it (ADR 0240 §6, §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitGate {
	/// A Conductor wait that leaves the Card's work to `tasks`, the Tasks it
	/// waits on (none: whatever its Task still waits on). The Card Writer maps
	/// them onto the Card-wide wait graph and evaluates the wait against the
	/// Card's Conductor Request ledger.
	ConductorAbandon {
		wait: aidash_domain::conductor_wait::AbandoningWait,
		tasks: Vec<Uuid>,
	},
	/// A Participant waits on the Conductor Request it opened.
	Participant {
		request: aidash_domain::conductor_request::ConductorRequestId,
	},
}

/// The outcome of a gated wait save.
#[derive(Debug)]
pub enum GatedSave {
	/// The wait was saved, with the gate the Card Writer chose.
	Saved,
	/// The Card Writer refused the wait. Nothing was saved.
	Denied(Box<aidash_domain::conductor_wait::ConductorWaitDenial>),
	/// The Participant need not wait: its reply already reached this Run or
	/// the request closed. Nothing was saved; `note` tells the model why.
	Resume { note: String },
}

/// Whether a Participant parked on its Conductor Request may resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConductorReplyGate {
	/// The reply was delivered to this Run and is in its readable inputs.
	Resume,
	/// Keep waiting: for the decision, or for its delivery when
	/// `pending_delivery`.
	Wait { pending_delivery: bool },
	/// The request closed without a reply for this Run; `note` says how.
	Closed { note: String },
}

/// Owned progress writer used by the display-only inference progress flusher
/// inside an isolated `TaskGroup` child (ADR 0234).
#[async_trait]
pub trait InferenceProgressWriter: Send + Sync {
	async fn append(&self, batch: &[InferenceProgress]) -> Result<()>;
}

#[async_trait]
pub trait ExecutionStore: Send + Sync {
	/// The revision of the Participant's currently delivered work.
	async fn held_work_revision(&self, _run: &Run) -> Result<Option<u64>> {
		Ok(None)
	}

	/// The Task Plan activity of a Conductor Run; `None` when the Run is no
	/// Conductor with a Task Plan.
	async fn task_plan_activity(&self, _run: &Run) -> Result<Option<PlanActivity>> {
		Ok(None)
	}
	/// Thread task changes after the Run's durable cursor, in generation order.
	async fn wait_events(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		after: i64,
		filter: &WaitFilter,
	) -> Result<WaitEvents>;
	/// Number of locally created or delegated Tasks that remain unfinished.
	async fn unfinished_owned_tasks(&self, run: &Run) -> Result<u64>;
	/// Whether a Run waiting on a shared Outage may take its turn now.
	async fn outage_turn(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: Uuid,
		_outage_id: &str,
		_now: DateTime<Utc>,
	) -> Result<crate::ports::activation::OutageTurn> {
		Ok(crate::ports::activation::OutageTurn::Now)
	}
	/// Release the worker lease without changing the Run or emitting an event.
	async fn release_lease(&self, _run: Uuid, _token: Uuid) -> Result<()> {
		Ok(())
	}
	/// Save a wait the Card Writer verifies first, in the same transaction
	/// (ADR 0240 §6). A store without Conductor Requests saves it unchecked.
	/// The store may adjust the Participant gate it saves (`pending_delivery`).
	async fn save_gated_wait(
		&self,
		_outside: &mut crate::OutsideTx,
		run: &mut Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
		gate: WaitGate,
	) -> Result<GatedSave> {
		let _ = gate;
		self.save_run(run, token, event).await?;
		Ok(GatedSave::Saved)
	}
	/// Whether a Participant parked on `request` may resume (ADR 0240 §2).
	/// Answering `Resume` records that the reply reached the Run's inputs.
	async fn conductor_reply(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_request: aidash_domain::conductor_request::ConductorRequestId,
	) -> Result<ConductorReplyGate> {
		Ok(ConductorReplyGate::Resume)
	}
	/// Whether the Conductor may complete its Card now; `None` when it may.
	/// The Card Writer checks again when the completion commits.
	async fn conductor_completion_gate(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<Option<Box<aidash_domain::conductor_wait::ConductorWaitDenial>>> {
		Ok(None)
	}
	/// Commit a local Goal continuation and any Human Request under the Task
	/// edit lock and Run lease. Return None without changing either on an edit.
	async fn save_local_goal_progress(
		&self,
		_candidate: &Run,
		_token: Uuid,
		_revision: aidash_domain::goal::scope::GoalRevision,
		_prompt: Option<&str>,
	) -> Result<Option<Run>> {
		Err(crate::Error::Internal(
			"Local Goal progress storage is unavailable".into(),
		))
	}
	/// Saving `RunEventKind::ModelCompleted` also closes the Run's pending
	/// Inference Attempt as accepted, in the same transaction. When the
	/// stale-input check rejects the save, the pending attempt is closed as
	/// discarded instead.
	async fn save_run(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()>;
	/// How the shared outage ended that the Run waits for since a delegation used up
	/// its account's allowance, or `None` when something else woke the Run. Reading it
	/// changes nothing. Saving `execution.resumed` with the reason in the receipt ends
	/// the wait, so a worker that stops before that save is woken again.
	async fn external_agent_allowance_end(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_operation: Uuid,
	) -> Result<Option<ExternalAgentSeatHoldState>> {
		Ok(None)
	}
	/// Closing Extraction keeps a prefix only for Runs whose Requester opted in.
	async fn closing_prefix_enabled(&self, _run: &Run) -> Result<bool> {
		Ok(false)
	}
	/// Retain the prefix of an accepted response until its closing job settles.
	async fn retain_closing_prefix(
		&self,
		_run: &Run,
		_attempt: InferenceAttemptId,
		_request: aidash_domain::memory::closing::WireRequest,
	) -> Result<()> {
		Ok(())
	}
	/// Record a pending Inference Attempt and its `inference.started` marker under
	/// the lease. Attempts still pending for this Run belong to a lost lease and are
	/// first closed as interrupted with reason `lease_lost`.
	async fn start_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
	) -> Result<()>;
	/// Bind a main attempt to the exact inbox prefix the provider will see.
	async fn start_main_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		_included_input_seq: i64,
	) -> Result<()> {
		self.start_inference(run, token, attempt).await
	}
	/// Append one bounded batch of Inference Progress under the lease, allocating
	/// the Run's next `progress_seq` values in order.
	async fn append_inference_progress(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		batch: &[InferenceProgress],
	) -> Result<()>;
	/// Owned progress writer so the display-only flusher can run in an isolated
	/// `TaskGroup` child alongside inference (ADR 0234).
	fn progress_writer(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: InferenceAttemptId,
	) -> Option<Arc<dyn InferenceProgressWriter>> {
		None
	}
	/// Close a pending attempt without an Accepted Response and record its marker.
	/// Closing an attempt that already has an outcome changes nothing.
	async fn finish_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		outcome: ProgressOutcome,
	) -> Result<()>;
	/// Persist inference inputs without ending the worker's current lease. Return
	/// the updated Run revision so the response uses the same durable boundary.
	async fn observe_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
	}
	/// Persist a step that ran with Degraded context without ending the
	/// worker's lease, and emit `execution.semantic_degraded` (ADR 0059).
	async fn degrade_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SemanticDegraded,
		)
		.await
	}
	/// Keep the worker lease and adopt the saved revision before continuing judgment.
	async fn checkpoint_goal(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::GoalCheckpoint,
		)
		.await
	}
	/// Persist updated `MemoryRecall` hydration digests and authorization
	/// rewrite counter without ending the lease.
	async fn checkpoint_memory_recall(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::MemoryRecallPinned,
		)
		.await
	}
	/// Persist a thread's recovery before a later memory failure reloads the
	/// Run. Keep the current lease and adopt the saved Run revision.
	async fn recover_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SemanticRecovered,
		)
		.await
	}
	/// Persist `RecoveryState::public_skill_rendering` without ending the
	/// worker's lease, before a provider sees a Skill envelope without its pins,
	/// so a Worker that renders them pinned can no longer lease the Run.
	async fn pin_skill_rendering(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SkillRenderingPinned,
		)
		.await
	}
	/// Persist the plugin tools the Run just pinned without ending the worker's
	/// lease, so a recovered Run never lists its servers again (ADR 0073).
	async fn pin_plugin_tools(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::PluginToolsPinned,
		)
		.await
	}
	/// A known MCP wire outcome or input answer, retaining the current lease.
	async fn checkpoint_mcp(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.save_run(
			run,
			token,
			aidash_domain::run_state::RunEventKind::McpCheckpoint,
		)
		.await
	}
	/// Publish a sampling completion and finish its attempt atomically.
	async fn finish_sampling(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		result: &Value,
		attempt: InferenceAttemptId,
	) -> Result<Value> {
		let result = self.invocation_finish(run, token, key, result).await?;
		self.finish_inference(run, token, attempt, ProgressOutcome::Accepted)
			.await?;
		Ok(result)
	}
	async fn emit(
		&self,
		outside: &mut crate::OutsideTx,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Event>;
	/// The Duty script this Run executes instead of asking a model (#1011,
	/// ADR 0142). Only the Duty service records one, for a Task it started to
	/// run its Router or Watcher, so every other Run asks a model. A Task
	/// started for a script that went with its Duty answers `Gone`.
	async fn duty_script(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<aidash_domain::duties::scripts::TaskScript> {
		Ok(aidash_domain::duties::scripts::TaskScript::Model)
	}
	async fn run_inputs(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
	) -> Result<Vec<aidash_domain::run_input::RunInput>>;
	/// Establish the commit fence before Task completion if no newer input arrived.
	async fn begin_final_completion(&self, run: &Run, token: Uuid) -> Result<bool>;
	async fn human_request(
		&self,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest>;
	async fn human_request_by_id(&self, id: Uuid) -> Result<HumanRequest>;
	/// Recall a completed invocation under the current lease without creating or
	/// changing its journal. Verify its Run, name and exact input before reuse.
	async fn completed_invocation(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_token: Uuid,
		_key: &str,
		_name: &str,
		_input: &Value,
	) -> Result<Option<Value>> {
		Err(McpFailure::InferenceJournalUnavailable.error().into())
	}
	async fn invocation_start(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		name: &str,
		input: &Value,
		replay_safe: bool,
	) -> Result<InvocationOutcome>;
	/// Whether an earlier attempt of call `key` may have reached its effect, so that a
	/// refusal of this one cannot say that nothing ran (ADR 0258). Read before the
	/// attempt journals anything.
	async fn invocation_dispatched(&self, run: &Run, token: Uuid, key: &str) -> Result<bool>;
	/// A placement attempt stopped before dispatch. Preserve that proof for
	/// crash recovery without spending a Tool delivery retry.
	async fn invocation_unplaced(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_token: Uuid,
		_key: &str,
	) -> Result<()> {
		Err(crate::Error::Invalid(
			"placement journal unavailable".into(),
		))
	}
	/// Record an undelivered attempt under the lease. The operation stays pending
	/// until it succeeds or its Run stops.
	async fn invocation_not_delivered(&self, _run: &Run, _token: Uuid, _key: &str) -> Result<u32> {
		Err(crate::Error::Invalid(
			"tool delivery journal unavailable".into(),
		))
	}
	/// Record that an authority check refused a replay-safe call and paused the Run, under the
	/// worker lease. Only a `STARTED` row changes. Starting the key again reopens it.
	async fn invocation_refused(
		&self,
		_run: &Run,
		_token: Uuid,
		_key: &str,
		_refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		Ok(())
	}
	/// Record the calls that never dispatched when a batch paused during admission.
	async fn batch_admission_refused(
		&self,
		_run: &Run,
		_token: Uuid,
		_refused_key: &str,
		_undispatched: &[&str],
		_refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		Err(crate::Error::Invalid(
			"tool batch refusal journal unavailable".into(),
		))
	}
	/// Record an answer lost after sending, before releasing the worker lease.
	async fn invocation_answer_lost(&self, _run: &Run, _token: Uuid, _key: &str) -> Result<()> {
		Err(crate::Error::Invalid(
			"tool delivery journal unavailable".into(),
		))
	}
	/// Admit a Tool Batch atomically: persist the Run (whose ToolCall state
	/// records the batch end) and journal every call as STARTED under the
	/// worker lease and the stale-input check, before any call is dispatched.
	/// Batched calls are replay-safe; existing rows are returned unchanged.
	async fn invocation_start_batch(
		&self,
		run: &Run,
		token: Uuid,
		calls: &[BatchInvocation<'_>],
	) -> Result<Vec<InvocationOutcome>>;
	/// Records `output` and returns the result as stored, which the caller
	/// carries on.
	/// Atomically persists typed refusal state and removes only this attempt's STARTED row.
	async fn connection_refused(&self, run: &Run, token: Uuid, key: &str) -> Result<()> {
		let _ = (run, token, key);
		Err(crate::Error::Unavailable(
			"connection refusal checkpoint is unavailable".into(),
		))
	}
	async fn invocation_finish(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		output: &Value,
	) -> Result<Value> {
		self.finish_tool_result(run, token, key, output, false)
			.await
	}
	/// Atomically record the worker's refusal classification beside the tool result.
	async fn finish_tool_result(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		output: &Value,
		agent_refusal: bool,
	) -> Result<Value>;
	async fn acknowledge_journal_query(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn reconciliation_request(
		&self,
		run: &mut Run,
		token: Uuid,
		key: &str,
		prompt: &str,
	) -> Result<()>;
	/// Insert this Inference Attempt's Usage Record before provider I/O while the
	/// worker still holds the lease. Any of the Run's records still dispatched
	/// belong to a lost lease or crash and become unknown first.
	async fn record_usage_dispatch(
		&self,
		run: &Run,
		token: Uuid,
		dispatch: &UsageDispatch,
	) -> Result<()>;
	/// Best-effort diagnostic reads and writes use a different transaction
	/// from dispatch and settlement. A missing adapter cannot certify a hit.
	async fn previous_cache_request(
		&self,
		_run: &Run,
		_attempt: Uuid,
		_purpose: aidash_domain::provider::usage::UsagePurpose,
		_role: Option<aidash_domain::model_call::Purpose>,
	) -> Result<aidash_domain::provider::cache::Previous> {
		Ok(aidash_domain::provider::cache::Previous::Gap)
	}
	async fn record_cache_diagnostic(
		&self,
		_run: &Run,
		_attempt: Uuid,
		_diagnostic: &aidash_domain::provider::cache::Diagnostic,
	) -> Result<()> {
		Ok(())
	}
	/// Optional owned future for running diagnostic witness persistence in an
	/// isolated child task overlapping usage settlement (ADR 0234).
	fn cache_diagnostic_task(
		&self,
		_run: &Run,
		_attempt: Uuid,
		_diagnostic: &aidash_domain::provider::cache::Diagnostic,
	) -> Option<std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>> {
		None
	}
	/// Complete a dispatched Usage Record at most once. A record already marked
	/// unknown by a later dispatch stays unchanged.
	async fn complete_usage_record(
		&self,
		run: &Run,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<()>;
	/// Settle both the provider facts and the outcome of an auxiliary call.
	async fn complete_model_call(
		&self,
		run: &Run,
		attempt: Uuid,
		usage: &UsageOutcome,
		_outcome: aidash_domain::model_call::Outcome,
	) -> Result<()> {
		self.complete_usage_record(run, attempt, usage).await
	}
	async fn run_message_has_media(
		&self,
		outside: &mut crate::OutsideTx,
		messages: &[Uuid],
	) -> Result<bool>;
	/// Original Context Journal entries with `from <= seq <= through`, in order.
	async fn context_journal(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<aidash_domain::context::HistoryEntry>>;
	/// Journal every saved projection entry the Context Journal lacks, fenced
	/// by the lease and without saving the Run. A projection imported from a
	/// pre-journal Run is journaled whole here before any lossy compaction.
	async fn journal_context(&self, run: &Run, token: Uuid) -> Result<()>;
	/// Hook for memory extraction after an offloaded projection is saved. The
	/// ranges refer to originals in this Run's Context Journal.
	async fn results_offloaded(
		&self,
		_run: &Run,
		_ranges: &[crate::context::offload::JournalRange],
	) -> Result<()> {
		Ok(())
	}
	/// Record a Compaction Attempt before provider I/O, fenced by the lease.
	/// Unsettled earlier attempts of the Run become `abandoned` in the same
	/// transaction. A denied reservation returns the exhaustion diagnostics
	/// without creating a new attempt or dispatching a provider request.
	async fn begin_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: &aidash_domain::context::recovery::Attempt,
		allowance: aidash_domain::context::recovery::SummaryAllowance,
	) -> Result<()>;
	/// Settle an attempt that leaves the saved Context Projection unchanged.
	async fn settle_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: Uuid,
		settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()>;
	/// Save `run`, whose context carries the adopted projection, and mark the
	/// attempt adopted in one lease-fenced transaction. A `staged` Decider
	/// decision, whose pruning the summary completed, is recorded in the same
	/// transaction (ADR 0056). Returns `Conflict` when the attempt is no longer
	/// open or the journal lacks its source range.
	async fn adopt_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: Uuid,
		settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()>;
}
#[async_trait]
pub trait ExecutionCatalog: Send + Sync {
	async fn get_for_run(&self, run: &Run, id: &str, version: &str) -> Result<Entry>;
	fn skill_instructions(&self, entry: &Entry) -> Result<String>;
	fn content_digest(&self, content: &str) -> String;
}
/// Result of running serial Fold Verification and Completion Review gate
/// evaluation before completing a Task (ADR 0271).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreCompletionOutcome {
	/// Proceed immediately to `home.complete` (and commit Fold + Drive).
	Proceed,
	/// Fold Verification failed on attempt 1 or 2; all Task Layer files were
	/// preserved and rebased into a new Stint. Deliver `feedback` to the Run
	/// and continue in `Thinking`.
	Reconcile { feedback: String },
	/// Fold Verification failed on the 3rd consecutive attempt; all Task Layer
	/// files were preserved and an Intervention was opened on the Run.
	Escalated { detail: String },
	/// Root Task has `completion_review == true`; hold before committing Fold or
	/// Drive publications until an authorized person decides.
	CompletionReview { review_id: Uuid },
}

/// Current state of a Completion Review wait read by the Run wake handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionReviewDecisionState {
	/// Still awaiting an authorized person's decision (or blocked by concurrent
	/// Space Base conflict / verification failure). Keep the Run parked.
	Pending,
	/// Authorized person approved and concurrent Space Base recheck passed;
	/// proceed to complete the Task and commit Fold + Drive publications.
	Approved,
	/// Authorized person requested changes; all Task Layer files remain intact
	/// and `feedback` must be delivered to a follow-up Stint in `Thinking`.
	ChangesRequested { feedback: String },
}

/// The receiving Node's view of a handoff. The Goal comes from the admitted
/// grant and remains authoritative even when the sending Tenant is different.
#[derive(Clone)]
pub enum NodeHandoffOrigin {
	SameTenant,
	OtherTenant { goal: String },
}

#[async_trait]
pub trait ExecutionHome: Send + Sync {
	async fn human_request(
		&self,
		_outside: &mut crate::OutsideTx,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let _ = (run, kind, prompt, key);
		Err(crate::Error::Invalid(
			"Home human-request route is unavailable".into(),
		))
	}
	async fn human_request_by_id(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
	) -> Result<HumanRequest> {
		let _ = id;
		Err(crate::Error::Invalid(
			"Home human-request route is unavailable".into(),
		))
	}
	/// Answer a request on the Run's own behalf, such as one a newer input
	/// superseded. A request a person already answered is a conflict.
	async fn close_human_request(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		let _ = (id, response);
		Err(crate::Error::Invalid(
			"Home human-request route is unavailable".into(),
		))
	}

	fn local(&self) -> bool;
	fn has_local_authority(&self) -> bool;
	/// Homes without a verified Node handoff report no origin.
	async fn node_handoff_origin(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Option<NodeHandoffOrigin>> {
		Ok(None)
	}
	async fn task(&self, outside: &mut crate::OutsideTx) -> Result<Task>;
	/// Return the Goal text and its edit revision from one Home snapshot.
	/// Only a Home with immutable Goals can use the default.
	async fn task_for_judgment(
		&self,
		outside: &mut crate::OutsideTx,
	) -> Result<(Task, aidash_domain::goal::scope::GoalRevision)> {
		Ok((
			self.task(outside).await?,
			aidash_domain::goal::scope::GoalRevision::INITIAL,
		))
	}
	/// The Conductor's Task Plan with what has settled in it, both from one state
	/// of the plan and with the authority of its Run. Work it handed out without
	/// a Task Plan comes with an empty plan. `None` when it handed out nothing,
	/// or when the read took too long.
	async fn plan_wake(&self, _outside: &mut crate::OutsideTx) -> Result<Option<PlanActivity>> {
		Ok(None)
	}
	/// Reasons still needed before the Conductor can finish an adapted Playbook.
	async fn pending_playbook_omissions(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Vec<String>> {
		Ok(Vec::new())
	}
	async fn claim(
		&self,
		outside: &mut crate::OutsideTx,
		task: &Task,
		agent: &Entry,
	) -> Result<Task>;
	async fn transition(&self, outside: &mut crate::OutsideTx, next: TaskStatus) -> Result<Task>;
	/// Where `id`, a Task that must finish before this Run's Task, stands. Only
	/// the state: what that Task says reaches this Run as a Run Input or not at
	/// all (ADR 0221), so it is no read of the Run.
	async fn prerequisite_status(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
	) -> Result<TaskStatus>;
	async fn read_record(
		&self,
		outside: &mut crate::OutsideTx,
		kind: &str,
		id: &str,
	) -> Result<Value>;
	async fn read_record_chunk(
		&self,
		outside: &mut crate::OutsideTx,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value>;
	/// Read a Thread owned by a Subnode created by this Run.
	async fn read_subnode_record_chunk(
		&self,
		_outside: &mut crate::OutsideTx,
		_thread: Uuid,
		_kind: &str,
		_id: &str,
		_offset: usize,
		_maximum: usize,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// The Thread view the model's observe tool reads: every event.
	async fn observation(
		&self,
		outside: &mut crate::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value>;
	/// The Thread view a step pins as evidence: `observation` without the
	/// Run's own events, which its history already holds and every step
	/// renews (#942).
	async fn step_observation(
		&self,
		outside: &mut crate::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value>;
	async fn observation_fitted(
		&self,
		outside: &mut crate::OutsideTx,
		offset: usize,
		limit: usize,
		fits: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>>;
	async fn record_goal_verdict(
		&self,
		_outside: &mut crate::OutsideTx,
		verdict: &aidash_domain::goal::VerdictRecord,
		_revision: aidash_domain::goal::scope::GoalRevision,
	) -> Result<aidash_domain::goal::VerdictRecord> {
		Ok(verdict.clone())
	}
	/// The visible completion message from an Entry Point the Conductor started.
	async fn handoff_answer(
		&self,
		_outside: &mut crate::OutsideTx,
		_task: Uuid,
	) -> Result<Option<aidash_domain::deliverable::ReturnedWork>> {
		Ok(None)
	}
	async fn child_summary(
		&self,
		outside: &mut crate::OutsideTx,
		parent: Uuid,
	) -> Result<ChildTaskSummary>;
	/// Complete the Task, abandoning `abandon` in the same transaction: the
	/// Unassigned children the Run created that nobody has been given.
	async fn complete(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion>;
	/// Abandon those of `ids` that are still Unassigned Tasks of `parent`
	/// created by a Run of it, without completing the parent. Returns only
	/// the Task IDs changed by this operation.
	async fn abandon_unassigned(
		&self,
		outside: &mut crate::OutsideTx,
		parent: Uuid,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>>;
	/// Run serial Fold Verification (when configured) and evaluate the opt-in
	/// Completion Review gate before `complete` (ADR 0271).
	async fn prepare_completion(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_completion: &aidash_domain::deliverable::Completion,
	) -> Result<PreCompletionOutcome> {
		Ok(PreCompletionOutcome::Proceed)
	}
	/// Read the current decision state for a Run parked in
	/// `WaitingState::CompletionReview` (ADR 0271).
	async fn completion_review_status(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_review_id: Uuid,
	) -> Result<CompletionReviewDecisionState> {
		Ok(CompletionReviewDecisionState::Pending)
	}
	async fn report(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		kind: &str,
		data: Value,
	) -> Result<()>;
	async fn response_message(
		&self,
		outside: &mut crate::OutsideTx,
		token: Uuid,
		input_sequence: i64,
		key: &str,
		text: &str,
	) -> Result<()>;
}
/// What Aidash's own record of a call says after its outcome was lost (ADR 0258).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallRecord {
	/// The record cannot tell, so a person decides.
	Unknown,
	/// The record shows that the call committed nothing.
	NothingCommitted,
	/// The record holds the outcome: invoking the call again under the same key answers
	/// from it and changes nothing again.
	Committed,
}
#[async_trait]
pub trait ExecutionTool: Send + Sync {
	fn specification(&self) -> ToolSpec;
	fn contract(&self) -> aidash_domain::tool::ToolContract;
	/// The external address a call of a Tenant's HTTP or MCP tool reaches, when
	/// the Decider must see where arguments would be sent.
	fn external_target(&self) -> Option<String> {
		None
	}
	/// Declared OAuth scopes of this MCP definition; plugin servers have none.
	fn connection_scopes(&self) -> Vec<String> {
		Vec::new()
	}
	fn replay_safe(&self) -> bool;
	/// Check arguments against the bound declaration before a caller reads
	/// directly from Home to fit a result.
	fn validate_input(&self, _input: &Value) -> Result<()> {
		Ok(())
	}
	async fn invoke(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> Result<Value>;
	/// The result an Agent reads for one of this tool's receipts: a builtin with
	/// [`builtin_result`], a tool that leaves Aidash with [`AgentResult::from_transport`].
	/// There is no default, so a new tool cannot reach an Agent without saying how.
	///
	/// [`builtin_result`]: aidash_domain::tool::builtin_result
	/// [`AgentResult::from_transport`]: aidash_domain::agent_result::AgentResult::from_transport
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult;
	/// Look a call whose outcome was lost up in Aidash's record, by its invocation key.
	/// A tool without such a record cannot tell.
	async fn recorded(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_input: Value,
		_key: &str,
	) -> Result<CallRecord> {
		Ok(CallRecord::Unknown)
	}
	fn mcp_rounds(&self) -> bool {
		false
	}
	async fn mcp_round(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
		checkpoint: Option<&aidash_domain::agent_plugin::interaction::CallCheckpoint>,
		inputs: Option<Arc<dyn super::tools::PluginInputs>>,
	) -> Result<aidash_domain::agent_plugin::interaction::ToolRound> {
		let _ = (checkpoint, inputs);
		self.invoke(outside, run, input, key)
			.await
			.map(aidash_domain::agent_plugin::interaction::ToolRound::Complete)
	}
	/// Resource Claims and output bound derived by trusted provider code from
	/// validated arguments. `None` keeps the call on the sequential path.
	fn concurrent_call(
		&self,
		_input: &Value,
	) -> Option<aidash_domain::tool::concurrency::ConcurrentCall> {
		None
	}
	/// Dispatch-time checks that `invoke` performs before execution. A Tool Batch
	/// admits every call before dispatching any of them, while it holds the
	/// Run's authority scope, so checks never wait behind a sibling's execution.
	async fn admit(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		input: Value,
	) -> Result<Value> {
		Ok(input)
	}
	/// Execute an input returned by `admit`.
	async fn dispatch(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		admitted: Value,
		key: &str,
	) -> Result<Value> {
		self.invoke(outside, run, admitted, key).await
	}
}
#[async_trait]
pub trait InferenceReservation: Send {
	async fn settle(
		self: Box<Self>,
		outside: &mut crate::OutsideTx,
		response: &ModelResponse,
	) -> Result<()>;
	/// Release a reservation the provider never charged: its request never
	/// left this node, or the provider proved a Context Overflow before any
	/// usage. A local charge is refunded whole; a dispatch a remote Home
	/// already admitted settles with unknown usage, since only a preparing
	/// one can abort.
	async fn abort(self: Box<Self>, outside: &mut crate::OutsideTx) -> Result<()>;
}

/// First delivery must match the selection. Replay can omit a replaced Scratch version.
#[derive(Clone, Copy)]
pub enum MediaRequest<'a> {
	Selected(&'a [aidash_domain::media::ModelMedia]),
	Replay(&'a aidash_domain::media::ModelMedia),
}

impl<'a> MediaRequest<'a> {
	pub fn selections(self) -> &'a [aidash_domain::media::ModelMedia] {
		match self {
			Self::Selected(selections) => selections,
			Self::Replay(selection) => std::slice::from_ref(selection),
		}
	}
}

/// Hold kept across an admitted external call or Runner write while the step's
/// database transaction lease is released, so an Authority Change waits for it
/// without keeping any transaction open (ADR 0010, ADR 0121, ADR 0234).
#[async_trait]
pub trait InFlightHold: Send {
	async fn release(self: Box<Self>);
}

struct NoopInFlightHold;

#[async_trait]
impl InFlightHold for NoopInFlightHold {
	async fn release(self: Box<Self>) {}
}

#[async_trait]
pub trait ExecutionAuthority: Send + Sync {
	/// Resolve every legacy assignment against authorized evidence of the current
	/// item. No partial result or guess is safe for an isolated reader.
	async fn independent_page_origins(
		&self,
		_run: &Run,
	) -> Result<Option<Vec<(aidash_domain::media::MediaSourceRef, u32)>>> {
		Ok(None)
	}
	fn is_remote(&self) -> bool;
	/// The step's authority lease, for children that read or write under it
	/// (ADR 0010). Keep the value while such children start: it is what lets
	/// them start beside the lease, and it covers no other transaction.
	async fn share_lease(&self) -> crate::task_group::LentLease;
	async fn action(
		&self,
		outside: &mut crate::OutsideTx,
		action: &str,
		kind: &str,
		id: Uuid,
	) -> Result<()>;
	async fn inference(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	async fn tool(
		&self,
		outside: &mut crate::OutsideTx,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()>;
	async fn human_read(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<()>;
	/// Admit one exact call of a Tenant's HTTP or MCP tool, or open the Tool call
	/// approval the Run then waits for (ADR 0075). Asking again with the same
	/// request returns the same approval, and an approved one is consumed by the
	/// call it allows. `request.area` is for the implementation to fill from the
	/// Run's Working Area. A Run executing for another Node never asks here.
	async fn tool_call_approval(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		request: crate::ports::capabilities::approvals::ToolCallRequest,
	) -> Result<crate::ports::capabilities::approvals::ToolCallApproval>;
	async fn sampling_approval(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_request: crate::ports::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<crate::ports::capabilities::approvals::ToolCallApproval> {
		Ok(
			crate::ports::capabilities::approvals::ToolCallApproval::Refused(
				crate::ports::capabilities::approvals::Refusal::Blocked,
			),
		)
	}
	/// The Approval Mode that covers `run` now: the one of the person its
	/// delegation chain starts at. `None` when no person's mode covers it,
	/// such as a Run that arrived through Federation or Tenant maintenance, a
	/// Workbench test or an evaluation fixture (ADR 0076).
	async fn approval_mode(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>>;
	/// Effective mode for a refused connection, including current policy ceilings.
	async fn connection_mode(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		self.approval_mode(outside, run).await
	}
	/// Whether Auto is the Run's effective Approval Mode now: selected,
	/// permitted by policy, backed by an available Decider, and not suspended
	/// by its block limits. Defaults to false for an authority that does not
	/// know the person's settings.
	async fn auto_judging(&self, _outside: &mut crate::OutsideTx, _run: &Run) -> Result<bool> {
		Ok(false)
	}
	/// How many seconds the person whose delegation chain `run` starts at
	/// waits for an answer to the model's question before the Run continues
	/// without one (their Answer Deadline). `None` when they set none or when
	/// no person's settings cover the Run, as for [`Self::approval_mode`].
	async fn answer_deadline(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<Option<i64>>;
	/// The pending approval of `run` that the approval Decider is to judge, or
	/// `None` when it is not one: unknown, decided, expired, another Run's, or
	/// asked of a person (Manual, a rule that asks, Auto suspended).
	async fn approval_judgement(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		approval: Uuid,
	) -> Result<Option<crate::ports::capabilities::approvals::JudgeRequest>>;
	/// Record how the approval Decider settled `approval`, in the name of the
	/// person the Run's chain starts at: given, or refused with the reason the
	/// model receives. Only a pending judged approval settles; asking again with
	/// the same decision settles nothing more, and one a person decided
	/// meanwhile is left as they decided it. Returns whether the record was
	/// settled as asked; `false` means the settlement had no effect.
	async fn settle_judgement(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		approval: Uuid,
		settlement: crate::ports::capabilities::approvals::Settlement,
	) -> Result<bool>;
	async fn model_media(
		&self,
		outside: &mut crate::OutsideTx,
		request: MediaRequest<'_>,
	) -> Result<Vec<ContentPart>>;
	async fn human_message_media(
		&self,
		outside: &mut crate::OutsideTx,
		messages: &[(i64, Uuid)],
		model: &ModelConfig,
	) -> Result<HumanMediaBatch>;
	async fn admit_inference(
		&self,
		outside: &mut crate::OutsideTx,
		token: Uuid,
		request: &ModelRequest,
	) -> Result<Option<Box<dyn InferenceReservation>>>;
	/// Drain any in-flight authority recheck and release the active
	/// database transaction before external I/O or visibility waits.
	async fn release(&self) -> Result<()>;
	/// While released for inference, briefly acquire a fresh authority boundary,
	/// authorize inference again, and release it. Failure means the Run may no
	/// longer receive or publish provider output.
	async fn recheck_inference(&self) -> Result<()>;
	/// Build an owned `'static` future that polls authority while inference
	/// runs and resolves with the first refusal error, so authority rechecks
	/// run inside an isolated `TaskGroup` child (ADR 0234). `stop` ends only the
	/// wait between two checks: a check that has started still gives its answer.
	async fn watch_inference_refusal(
		&self,
		stop: tokio::sync::oneshot::Receiver<()>,
	) -> Result<
		std::pin::Pin<Box<dyn std::future::Future<Output = Option<crate::Error>> + Send + 'static>>,
	> {
		Ok(Box::pin(async move {
			let _ = stop.await;
			None
		}))
	}
	/// Register an admitted external call or Runner write before releasing the
	/// step's authority lease, so an Authority Change waits for it without
	/// keeping any database transaction open (ADR 0010, ADR 0121, ADR 0234).
	/// Returns `Ok(None)` when an Authority Change is already raised for this
	/// Tenant so the caller yields the lease and waits behind it before sending.
	async fn begin_in_flight_call(&self) -> Result<Option<Box<dyn InFlightHold>>> {
		Ok(Some(Box::new(NoopInFlightHold)))
	}
	async fn resume(&self, outside: &mut crate::OutsideTx) -> Result<()>;
}
#[async_trait]
pub trait ExecutionVisibility: Send {
	/// Pause visibility checks until the Epoch is resumed.
	async fn suspend(&mut self) -> Result<()>;
	async fn resume(&mut self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Resume visibility checks while an in-flight call hold is still active,
	/// skipping the Authority Change entrance wait because any waiting
	/// Authority Change is already serialized behind that hold (ADR 0121).
	async fn resume_in_flight(&mut self, outside: &mut crate::OutsideTx) -> Result<()> {
		self.resume(outside).await
	}
	/// Expected Visibility Epoch propagated into parent-correlated child tasks
	/// (Tool Batch, Decision Judge; ADR 0153, ADR 0234).
	fn expected_epoch(&self) -> Option<crate::task_group::ExpectedVisibilityEpoch> {
		None
	}
}
/// Thread retrieval progress survives a later native-memory failure. The
/// executor persists recovery of an earlier outage before propagating `result`.
#[derive(Debug)]
pub struct SemanticContextRead {
	pub selections: Vec<aidash_domain::context::source::SelectionEvidence>,
	pub contributions: Vec<aidash_domain::context::source::SourceContribution>,
	pub thread_retrieved: bool,
	pub result: Result<Option<Value>>,
}

pub struct PreparedSkillSource {
	pub identity: aidash_domain::exposure::CapabilityIdentity,
	pub digest: String,
	pub text: String,
	pub preview: String,
}
pub use super::context_source::{
	ContextSourceCache, ContextSourceFrame, ContextSourceHandle, ContextSourcePhase,
	ContextSourceTarget, PlannedContextSource,
};

/// References and transient data from the Run's one initial memory search.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StartMemory {
	#[serde(default)]
	pub sources: Vec<aidash_domain::memory::Evidence>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub documents: Vec<aidash_domain::memory::l0::DeliveredDocument>,
	pub content: Value,
}

pub struct ExternalAgentFindingsInput {
	pub saved: Option<crate::external_agent::findings::Findings>,
	pub evidence: Vec<crate::external_agent::findings::Evidence>,
}

/// Execution metadata returned for a direct External Agent seat attempt (ADR 0252).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalAgentSeatAttemptContext {
	/// True when this Task carries a post-delivery `CorrectionRequest`.
	pub has_correction_request: bool,
	/// True when this Task belongs to a Work Queue item.
	pub is_work_queue_item: bool,
	/// Work Queue item output prefix (e.g. `queues/<queue>/<item_id>`), when applicable.
	pub output_prefix: Option<String>,
	/// Isolation scope key (item or request id) guarding session continuation across items.
	pub continuation_scope: Option<String>,
	/// Whether cross-Pod session restore is verified for the active Runner mode.
	pub session_continuation_supported: bool,
}

/// Request to submit a host-driven ACP turn for a direct External Agent seat (ADR 0252).
#[derive(Debug, Clone)]
pub struct ExternalAgentSeatJobRequest {
	pub seat: aidash_domain::external_agent::ExternalAgentSnapshot,
	pub idempotency_key: String,
	pub prompt: String,
	pub continue_from_exchange: Option<Uuid>,
	pub input_messages: Vec<Uuid>,
	/// Optional Task Layer output prefix (e.g. `queues/<queue>/<item_id>`).
	pub output_prefix: Option<String>,
}

/// Observed state of a direct External Agent seat ACP Operation (ADR 0252).
#[derive(Debug, Clone)]
pub struct ExternalAgentSeatJobStatus {
	pub operation_id: Uuid,
	pub state: String,
	pub result: Value,
	pub profile: aidash_domain::external_agent::AcpProfileKey,
	pub credential_generation: u64,
	pub secret_scope: Option<aidash_domain::external_agent::SecretOwnerScope>,
}

/// What a seat holds in its team or Work Queue item. Nothing, outside a team.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalAgentSeatWork {
	/// The Asks that wait for this seat, by request ID.
	pub open_requests: std::collections::BTreeSet<String>,
	/// A hand-off, or an Ask without an ID.
	pub unkeyed: bool,
}

/// One answer of a direct External Agent seat, for one Ask or for the rest of its work.
#[derive(Debug, Clone)]
pub struct ExternalAgentSeatReturn {
	pub request_id: Option<String>,
	pub text: String,
	/// Files of this answer in the Run's Scratch Space.
	pub files: Vec<String>,
	/// The same key never delivers twice.
	pub idempotency_key: String,
}

/// What the team did with an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAgentSeatReturned {
	/// Delivered. The seat waits, because its team may ask it again.
	Waiting,
	/// Delivered, and the seat ends itself: it holds other work, or the team is done.
	Delivered,
	/// Nothing was waiting for this answer, or it has no route of this kind.
	Refused,
	/// The seat may not send for now.
	Held,
}

/// Result of registering a standalone External Agent seat profile hold or reconciliation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalAgentSeatHoldOutcome {
	/// The failure was stale against a newer credential generation and may safely retry.
	StaleGeneration,
	/// Subscribed to a Coordinator-owned hold: a sign-in, a missing API key or a
	/// shared allowance outage.
	ProfileHold {
		hold_id: Uuid,
		hold_generation: u64,
		hold: aidash_domain::external_agent::ProfileHoldKind,
	},
	/// Parked on an operation-scoped human reconciliation request.
	NeedsReconciliation { request_id: Uuid },
	/// Complete the Task carrying the typed signal (used for Work Queue items
	/// so PR 3 opens a non-destructive `ProfileHoldOpened` or item hold).
	CompleteWithSignal,
}

/// What became of the hold a seat's Run subscribed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalAgentSeatHoldState {
	/// Nobody resolved it yet, or its request expired and waits for a person.
	Open,
	Released,
	Declined {
		reason: String,
	},
}

/// Composition supplies concrete adapters without exposing their framework types.
/// A native authority owns its policy scope for the complete step, suspends only
/// around inference, and rechecks before provider output is accepted.
#[async_trait]
pub trait ExecutionEnvironment: Send + Sync {
	fn node_id(&self) -> &str;
	fn mcp_limits(&self) -> aidash_domain::agent_plugin::interaction::InteractionLimits {
		Default::default()
	}
	fn store(&self) -> &dyn ExecutionStore;
	fn catalog(&self) -> &dyn ExecutionCatalog;
	fn authority(&self) -> Option<&dyn ExecutionAuthority>;
	fn home(&self, run: &Run) -> Box<dyn ExecutionHome>;
	fn agent(&self, entry: &Entry) -> Result<ExecutionAgent>;
	/// One bounded data recall at Run start; explicit memory providers opt out.
	async fn run_start_memory(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_task: &Task,
	) -> Result<Option<StartMemory>> {
		Ok(None)
	}
	/// The External services of the Run's Scratch Space that are usable now,
	/// for its starting instructions. None when it has none.
	async fn external_services(&self, _run: &Run) -> Result<Vec<ExternalServiceLine>> {
		Ok(Vec::new())
	}
	/// Recheck and hydrate only the exact L0 index entries delivered at Run
	/// start, returning disabled status immediately if Memory Lookup was turned
	/// off before the next inference (ADR 0241/0242).
	async fn hydrate_start_l0(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<Value> {
		Ok(serde_json::json!({"status": "empty"}))
	}
	/// The process's Tool Parallelism ceiling. `None` keeps every call sequential.
	fn tool_slots(&self) -> Option<&ToolSlots> {
		None
	}
	/// Process-wide disk-backed worker spool (ADR 0246). Defaults to disabled
	/// so tests without a configured spool fall back cleanly to the Journal.
	fn worker_spool(&self) -> Arc<crate::worker_budget::WorkerSpool> {
		crate::worker_budget::WorkerSpool::disabled()
	}
	async fn collect_deliverable(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_completion: &mut aidash_domain::deliverable::Completion,
		_attachments: &[String],
	) -> Result<()> {
		Ok(())
	}
	async fn goal_evidence(
		&self,
		_outside: &mut crate::OutsideTx,
		run: &Run,
		_goal: Option<&str>,
		_attachments: &[String],
	) -> Result<aidash_domain::goal::evidence::Evidence> {
		Ok(aidash_domain::goal::evidence::Evidence {
			publishes: run.context.publish_failures.iter().rev().cloned().collect(),
			..Default::default()
		})
	}
	fn has_judgment_runner(&self) -> bool {
		false
	}
	async fn judgment_settings(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<aidash_domain::goal::investigation::Settings> {
		Ok(Default::default())
	}
	/// Implementations must check intrinsic tool authority and current
	/// disclosure permissions in the transaction reading the source records.
	async fn judge_journal(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_query: &investigation::Journal,
		_model: &aidash_domain::registry::EntityRef,
	) -> Result<Option<Vec<aidash_domain::context::HistoryEntry>>> {
		Ok(None)
	}
	async fn judge_check(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_suite: investigation::Suite,
		_operation: Uuid,
		_remaining_ms: u64,
	) -> Result<Option<(Value, u64)>> {
		Ok(None)
	}
	async fn recheck_judgment(
		&self,
		_outside: &mut crate::OutsideTx,
		run: &Run,
		_model: &aidash_domain::registry::EntityRef,
	) -> Result<()> {
		if run.context.revoked_summary_dependencies.is_some() {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		Ok(())
	}
	async fn judge_file(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_file: &investigation::File,
	) -> Result<Option<(Uuid, Value)>> {
		Ok(None)
	}
	async fn goal_judge_config(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<TenantGoalJudgeConfig> {
		Ok(TenantGoalJudgeConfig::default())
	}
	/// Current revision of the Run's pinned OpenRouter credential. Absence
	/// withholds strict delivery evidence without blocking inference.
	async fn delivery_credential(
		&self,
		_outside: &mut crate::OutsideTx,
		_model: &ModelConfig,
	) -> Option<(Uuid, i64)> {
		None
	}
	fn provider(&self, model: ModelConfig) -> Result<Arc<dyn ModelProvider>>;
	/// The approval Decider the Tenant chose for `run`, with the Agent Binding's
	/// narrowing of its thresholds, and the ports its decisions use under the
	/// current lease. `None` when Auto is not available to the Run, which then
	/// asks a person as in Manual.
	async fn approval_decider(
		&self,
		_run: &Run,
		_token: Uuid,
	) -> Result<Option<super::decision::DecisionPorts<'_>>> {
		Ok(None)
	}
	/// Recheck an accepted operation even when its poll tool is not model-visible.
	async fn poll_operation(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_operation: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"operation polling is unavailable".into(),
		))
	}
	/// Runs the Script tool call this Run was made for and returns its output
	/// (#1657 d9). A repeated step gets the same call's answer. The caller holds
	/// no authority transaction while it waits.
	async fn run_script_tool(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_invocation: Uuid,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Script tools are unavailable to this Run".into(),
		))
	}
	async fn deliverable_correction(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_task: &Task,
	) -> Result<Option<Value>> {
		Ok(None)
	}
	async fn external_agent_findings_input(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_target: deliverable::ExternalAgentFindingsRequest,
	) -> Result<Option<ExternalAgentFindingsInput>> {
		Ok(None)
	}
	async fn save_external_agent_findings(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_target: deliverable::ExternalAgentFindingsRequest,
		findings: crate::external_agent::findings::Findings,
	) -> Result<crate::external_agent::findings::Findings> {
		Ok(findings)
	}
	fn binding_resolver(&self) -> &dyn super::bindings::BindingResolver;
	/// Lists the remote servers of the Run's Agent Plugins and decides which tools the Run pins.
	/// The caller releases its authority transaction and pauses visibility checks
	/// during network I/O. `None` means the environment has no plugin support.
	async fn pin_plugin_tools(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		Ok(None)
	}
	/// Re-list only a formerly unconnected server after consent, preserving existing pins.
	async fn reconnect_plugin_tools(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_resource: &str,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		Ok(None)
	}
	/// Ends the Run's MCP sessions with its plugin servers. Their absence never fails a Run.
	async fn close_plugin_sessions(&self, _outside: &mut crate::OutsideTx, _run: Uuid) {}
	/// Compile the ordered lifecycle plan from this Run's admitted declarations.
	/// No unbound provider is collected simply because the host implements it.
	fn context_source_plan(&self, run: &Run) -> Result<Vec<PlannedContextSource>>;
	/// Read one planned handle under the current execution authority. The
	/// environment verifies that the handle still belongs to this exact plan.
	async fn context_source(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		source: &ContextSourceHandle,
		worker: Uuid,
		frame: ContextSourceFrame<'_>,
	) -> SemanticContextRead;
	async fn recheck_source_observation(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		content: &Value,
	) -> Result<()>;

	/// Direct Skills pinned for this Run, as deferred-exposure catalog input. Empty
	/// when Skills are off, nothing is pinned, or the Home has no local authority.
	async fn direct_skills(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>>;
	/// Exact SKILL.md text of one pinned direct Skill eligible for automatic
	/// resident context. `None` omits an OnDemand body before it is read. A digest
	/// other than the pinned one is `Conflict("CAPABILITY_CHANGED")`.
	async fn direct_skill_body(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>>;
	/// Current provider-owned revision of a planned revision-cache source.
	async fn source_revision(
		&self,
		outside: &mut crate::OutsideTx,
		source: &ContextSourceHandle,
		run: &Run,
	) -> Result<Option<i64>>;
	/// Cache Scope for a salted Projection Version: the Tenant whose provider
	/// cache the request may share and the current Cache Salt Key version. Fails
	/// with a typed error when the node has no Cache Salt Key; never unsalted.
	async fn cache_scope(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::projection::CacheScope>;
	/// Authority scope and source revisions of a Retrieval Key. Cheap
	/// reads only; a remote Run reports its admission values.
	async fn retrieval_scope(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::context::sources::RetrievalScope>;
	/// Provider-owned reusable key for the plan's budgeted phase. The Harness
	/// does not choose a native retrieval query or interpret adapter names.
	async fn source_retrieval_key(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		bindings: &str,
		frame: ContextSourceFrame<'_>,
	) -> Result<aidash_domain::context::sources::RetrievalKey>;
	async fn run_message_limit(&self, outside: &mut crate::OutsideTx, run: &Run) -> Result<usize>;
	/// The pages people asked this Run to read, recorded beside the inputs
	/// that carried them (ADR 0052). Empty when the Run has none.
	async fn url_intents(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<Vec<aidash_domain::research::intent::UrlIntent>> {
		Ok(vec![])
	}
	async fn deliver_run_messages(&self, outside: &mut crate::OutsideTx, run: &Run) -> Result<()>;
	async fn reconcile_run_messages(&self, outside: &mut crate::OutsideTx, run: &Run)
	-> Result<()>;
	async fn require_terminal_safe_delivery(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<()>;
	async fn transition_terminal_run_messages(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		status: TaskStatus,
	) -> Result<TaskStatus>;
	/// Capture caller-side task-local context (`fair_share`, `labels`,
	/// `auxiliary`) for isolated child tasks while leaving `distribution`,
	/// `ownership`, and exceptions unset (ADR 0234).
	fn capture_task_scope(&self) -> Arc<dyn worker::TaskScope> {
		Arc::from(worker::noop_task_scope())
	}
	/// Resolve when the Run is cancelled or an input newer than
	/// `included_input_seq` is accepted. Observation errors never resolve it.
	async fn wait_for_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> Result<InferenceInterruption>;
	/// Owned `'static` interruption watcher for isolated `TaskGroup` children
	/// (ADR 0234).
	fn watch_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<InferenceInterruption>> + Send + 'static>,
	>;
	/// Whether every source an adopted Execution Summary depends on is still
	/// readable by the Run under current authority.
	async fn summary_dependencies_current(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		dependencies: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool>;
	/// Inspect attempt metadata governing direct External Agent seat session
	/// continuation and Task Layer export paths (ADR 0252).
	async fn external_agent_seat_attempt_context(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_task: &Task,
	) -> Result<ExternalAgentSeatAttemptContext> {
		Ok(ExternalAgentSeatAttemptContext::default())
	}
	/// Read which Asks and other work wait for this seat now.
	async fn external_agent_seat_work(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
	) -> Result<ExternalAgentSeatWork> {
		Ok(ExternalAgentSeatWork::default())
	}
	/// Deliver one answer of a direct External Agent seat the way `work_return` does.
	async fn external_agent_seat_return(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_answer: ExternalAgentSeatReturn,
	) -> Result<ExternalAgentSeatReturned> {
		Ok(ExternalAgentSeatReturned::Refused)
	}
	/// Submit a direct External Agent seat ACP job using the Run's admitted
	/// `RunTarget::ExternalAgent` authority and ADR 0221 `Run Input`s.
	async fn submit_external_agent_seat_job(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_request: ExternalAgentSeatJobRequest,
	) -> Result<ExternalAgentSeatJobStatus> {
		Err(crate::Error::Invalid(
			"direct External Agent seat execution is unavailable".into(),
		))
	}
	/// Poll an admitted direct External Agent seat ACP job.
	async fn poll_external_agent_seat_job(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_operation_id: Uuid,
	) -> Result<ExternalAgentSeatJobStatus> {
		Err(crate::Error::Invalid(
			"direct External Agent seat polling is unavailable".into(),
		))
	}
	/// Read how the Run's own subscription to a profile hold was resolved. The
	/// answer stays the same until the Run saves its next state, so a worker that
	/// stops in between consumes it once.
	async fn external_agent_seat_hold(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_hold_id: Uuid,
		_hold_generation: u64,
	) -> Result<ExternalAgentSeatHoldState> {
		Err(crate::Error::Invalid(
			"direct External Agent seat holds are unavailable".into(),
		))
	}
	/// Whether the seat may go on after a person answered its reconciliation request.
	/// A Work Queue item gives its slot back while it waits, so the queue has to let
	/// it in again first. Asking again changes nothing.
	async fn external_agent_seat_reconciled(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_request_id: Uuid,
	) -> Result<bool> {
		Ok(true)
	}
	/// Record or park a typed [`aidash_domain::external_agent::ExternalAgentSignal`]
	/// raised by a direct External Agent seat turn (ADR 0252).
	async fn handle_external_agent_seat_signal(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &Run,
		_operation_id: Uuid,
		_signal: &aidash_domain::external_agent::ExternalAgentSignal,
		_needs_reconciliation: bool,
	) -> Result<ExternalAgentSeatHoldOutcome> {
		Ok(ExternalAgentSeatHoldOutcome::CompleteWithSignal)
	}
}

pub mod media;

pub mod cancellation;

pub mod completion;
pub mod investigation;

pub mod admission;

pub mod terminal;
pub mod worker;

pub mod headroom;
