//! Native execution repository preserves caller-owned transactions and lease fences.
use crate::apps::execution::models::{
	Event as EventRecord, HumanRequest as HumanRequestRecord, InferenceUsage,
	Invocation as InvocationRecord, Run as RunRecord, RunInput as InputRecord, event_records,
};
use crate::apps::execution::repositories::settlement::terminal::{
	self as terminal_port, Attempt, Ending,
};
use crate::apps::execution::services::human_interaction;
use crate::apps::federation::remote::models::RemoteRunMessageFence;
use crate::apps::workspaces::models::Publisher;
use crate::apps::workspaces::models::{
	Message as MessageRecord, Task as TaskRecord, Thread as ThreadRecord,
};
use crate::apps::workspaces::serializers::tasks::TaskPage;
use crate::apps::workspaces::services::snapshots;
use crate::authorization::execution::conductor::settlement;
use crate::database::leased_settlement::{self, DEFAULT_POLICY, SettlementPolicy};
use crate::database::native::Pool;
use crate::{
	Error, Result,
	domain::*,
	registry::{Entry, Search},
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::invocation::{InvocationEvent, InvocationState};
use aidash_domain::{
	ControlSource,
	agent_result::{AgentReply, AgentResult},
	context::recovery::Failure as ContextFailure,
	run_state::{ContextRetryIntervention, ContextRetryResolver},
	settlement::SettlementRecord,
	tool::AdmissionPause,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::OnConflict;
use reinhardt::query::SimpleExpr;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use serde_json::{Value, json};
use std::{future::Future, ops::ControlFlow};
use uuid::Uuid;

// Keep the model response budget for all completed steps. The first write
// uses its ordinary deadline. Only retries share the short settlement window.
const STEP_SAVE_POLICY: SettlementPolicy = SettlementPolicy {
	retry: crate::database::retry::Bounded {
		max_attempts: 8,
		first: std::time::Duration::from_millis(25),
		cap: std::time::Duration::from_millis(250),
		budget: std::time::Duration::from_secs(5),
	},
	..DEFAULT_POLICY
};

/// The Store as one Run's executor sees it: every transaction opens in the
/// Run's Tenant scope, learned from its authority when the step began.
#[derive(Clone)]
pub struct RunStore {
	pub store: Store,
	pub scope: TenancyScope,
	pub(crate) offloaded:
		std::sync::Arc<std::sync::Mutex<Vec<aidash_application::context::offload::JournalRange>>>,
	/// A Journal Query answer was saved, so its Runner receipt can be sent.
	pub(crate) receipt_due: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// The Run revision of the step's last checkpoint, 0 before the first.
	pub(crate) checkpointed: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

pub(crate) struct ThreadInsert<'a> {
	pub card_thread_id: Option<Uuid>,
	pub id: Uuid,
	pub tenant: &'a str,
	pub node: &'a aidash_domain::nodes::NodeName,
	pub title: &'a str,
	pub scratch_space_id: Uuid,
	pub created_by: &'a str,
	pub completion_review: Option<bool>,
}

pub(crate) enum RunSave {
	Standalone(aidash_domain::run_state::RunEventKind),
	ExecutorStep(aidash_domain::run_state::RunEventKind),
	LocalGoal {
		revision: aidash_domain::goal::scope::GoalRevision,
		prompt: Option<String>,
	},
}

pub(crate) enum DutyTaskStart {
	Automatic(Uuid),
	Manual(Uuid),
}

/// `context -> 'role_prompt'`: the seat prompt a parked Run pinned, if any.
fn pinned_role_prompt() -> SimpleExpr {
	crate::apps::execution::models::context_journal::json_field(Expr::col("context"), "role_prompt")
}

/// Only standalone database operations with no external effects use this
/// budget. A worker step or a Queue activation has its own retry owner.
/// The attempt has already released its transaction before jitter starts.
async fn retry_publication<T, F>(attempt: impl Fn() -> F + Send) -> Result<T>
where
	F: Future<Output = Result<T>> + Send,
{
	let mut publication = PublicationRetry::default();
	loop {
		if let ControlFlow::Break(result) = publication.settle(attempt().await).await {
			return result;
		}
	}
}

/// The attempts of [`retry_publication`], for a caller whose attempt borrows the
/// root of its task: only one of them may hold it at a time.
#[derive(Default)]
struct PublicationRetry {
	yielded: usize,
}

impl PublicationRetry {
	/// The outcome of an attempt, or a pause before the next one when it gave way
	/// to another publication.
	async fn settle<T>(&mut self, result: Result<T>) -> ControlFlow<Result<T>> {
		let pause = [8_u64, 16].get(self.yielded).copied();
		let Some(base_ms) = pause.filter(|_| result.as_ref().is_err_and(event_records::yielded))
		else {
			return ControlFlow::Break(result);
		};
		self.yielded += 1;
		let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) % base_ms;
		tokio::time::sleep(std::time::Duration::from_millis(base_ms + jitter)).await;
		ControlFlow::Continue(())
	}
}

#[derive(Clone)]
pub struct Store {
	pub(crate) cells: std::sync::Arc<crate::database::cells::Cells>,
	pub provider_key_material_reader:
		Option<std::sync::Arc<dyn aidash_application::provider_access::KeyMaterialReader>>,
	pub capability_issuer:
		Option<std::sync::Arc<dyn aidash_application::provider_access::TokenIssuer>>,
	pub provider_credentials:
		Option<std::sync::Arc<aidash_application::provider_credentials::Service>>,
	/// Per-person MCP OAuth grants (ADR 0100).
	pub oauth_connections: Option<std::sync::Arc<aidash_application::oauth_connections::Service>>,
	/// Per-person Saved Site Sign-ins of the Agent Browser (ADR 0164). Also
	/// the `SiteSignins` port the browser tool group takes.
	pub site_signins: Option<std::sync::Arc<aidash_application::site_signins::Service>>,
	/// Self-hosted service backed by the PostgreSQL Secret Store.
	pub plan_connections: Option<std::sync::Arc<aidash_application::plan_connections::Service>>,
	/// Transactional encrypted storage for Duty webhook signing keys.
	pub duty_webhook_secrets:
		Option<std::sync::Arc<crate::apps::identity::repositories::secret_store::PostgresStore>>,
	pub managed_webhook_secrets:
		Option<std::sync::Arc<dyn aidash_application::duties::ManagedWebhookSecrets>>,
	/// Present wherever the Secret Store holds Tenant Secrets: a self-hosted
	/// PostgreSQL Store reads them locally, and a Secret Manager Store routes
	/// through its Tenant Secret broker (ADR 0051, ADR 0095).
	pub tenant_secrets: Option<std::sync::Arc<aidash_application::tenant_secrets::Service>>,
	pub capabilities: crate::capabilities::Runtime,
	pub pool: Pool,
	pub control_pool: Pool,
	/// Shared maintenance capacity in a long-running server or worker process.
	pub(crate) process_recovery_pool: Option<Pool>,
	/// Restoration claims survive external retirement without consuming the
	/// control connections retirement itself needs. Shared across Store clones.
	pub restoration_pool: Pool,
	/// Scratch saves keep upload ownership until publication.
	pub(crate) scratch_upload_slots: std::sync::Arc<tokio::sync::Semaphore>,
	pub deployment: aidash_domain::nodes::DeploymentId,
	pub offering: aidash_domain::offering::Offering,
	pub(crate) standalone_gateway: bool,
	pub semantic_client: reqwest::Client,
	/// Model and embedding clients: `semantic_client` for Provider Catalog
	/// endpoints and permitted private origins, a public-only one for every
	/// other Keyless endpoint (ADR 0036).
	pub provider_clients: aidash_integrations::keyless::Clients,
	/// Tenant HTTP and MCP tool clients, owned by this runtime like `provider_clients`.
	pub tool_clients: aidash_integrations::tools::ToolClients,
	/// Keyless provider access with this Deployment's permitted private origins.
	pub keyless: aidash_application::provider_access::KeylessAccess,
	/// The MCP sessions of Runs with their Agent Plugins' remote servers, shared by every
	/// clone of this Store and connecting under the same Keyless rule as `tool_clients`.
	pub plugin_sessions: std::sync::Arc<aidash_integrations::plugin_sessions::McpPluginSessions>,
	/// The stdio MCP sessions of Runs in their Execution Pods (ADR 0073), shared like
	/// `plugin_sessions`.
	pub stdio_sessions: std::sync::Arc<aidash_application::plugin_stdio::StdioSessions>,
	/// The live Agent Browsers of this process's Runs (ADR 0163).
	pub browser_sessions: std::sync::Arc<aidash_application::browser::BrowserSessions>,
	/// The Run Credentials this process issued, reused across a Run's Pod calls (#1822).
	pub run_credentials:
		std::sync::Arc<crate::apps::execution::repositories::scope_egress::RunCredentials>,
	/// The Deployment Key and the switch Federation requests to other
	/// Deployments are signed and gated by, for callers that hold a Store and
	/// no Federation runtime (ADR 0064).
	pub egress: aidash_integrations::federation::Egress,
	pub(crate) egress_prices: aidash_domain::egress::price::EgressPrices,
	pub data_protection_floor: aidash_domain::data_protection::Floor,
	/// The Deployment's ceilings on Tenants' Test Limits from
	/// `[workbench_test_limits]` (#361).
	pub test_limit_ceilings: aidash_domain::registry::workbench::sandbox::TestLimitCeilings,
	/// How often each replica looks for Duties whose time trigger is due,
	/// from `[duties]`.
	pub duty_poll: std::time::Duration,
	/// The build's Tier limits, which may lower a Tenant's Schedule total.
	pub schedule_tier: std::sync::Arc<dyn aidash_application::ports::nodes::TierLimits>,
	/// The Deployment's ceilings on Live preview lifetimes from
	/// `[preview_limits]` (ADR 0070).
	pub preview_limits: aidash_domain::preview::live::Limits,
	/// The Deployment-wide capacity values of `[deployment]` (#1168).
	pub capacity: aidash_domain::capacity::DeploymentCapacity,
	/// The preview domain this Deployment serves; `None` offers no Previews.
	pub preview_domain: Option<String>,
	/// The only Pod port the Preview NetworkPolicy admits.
	pub preview_pod_port: Option<u16>,
	pub(crate) recovery_cursors: std::sync::Arc<run_state::RecoveryCursors>,
	/// Surviving `DrainSupervisor` slots keyed by Run plus the worker-level
	/// slot, shared across Store clones (ADR 0234, #1967).
	pub run_drains: std::sync::Arc<aidash_application::task_group::RunDrains>,
	/// Tenants found for Runs, Threads, tasks and grants, shared by every
	/// clone of this Store.
	pub(crate) tenancies: std::sync::Arc<tenancies::Tenancies>,
	/// The process Tool Parallelism ceiling, shared by every clone of this Store.
	pub tool_slots: aidash_application::ports::execution::ToolSlots,
	/// Step Admission against this Store's Work pool (ADR 0153), shared by
	/// every clone of this Store.
	pub step_admission: std::sync::Arc<crate::database::admission::StepAdmission>,
	/// This node's Cache Salt Keys (ADR 0016); `None` prevents Run admission.
	pub cache_salt: Option<aidash_integrations::inference::CacheSaltKeys>,
	/// Where Execution Pod time and storage samples go. The build installs it;
	/// Community's reports nowhere.
	pub usage: std::sync::Arc<dyn aidash_application::usage::UsageEvents>,
	/// Decides whether new work may begin. The build installs it; Community's
	/// admits everything.
	pub admission: std::sync::Arc<dyn aidash_application::usage::Admission>,
	/// What a running server binds so that a caller holding only this Store
	/// reaches the other Nodes of its Deployment (#751). Empty in a process
	/// that never built a `Federation`. Shared by every clone of this Store.
	pub(crate) http_services: std::sync::Weak<reinhardt::SingletonScope>,
	pub(crate) in_process: std::sync::Arc<std::sync::OnceLock<crate::federation::InProcess>>,
	pub(crate) grant_peer_cache:
		std::sync::Arc<aidash_application::authorization::source::grants::GrantPeerCache>,
	/// Nodes that did not answer a list read, so the next list does not wait on
	/// them again (#770). Shared by every clone of this Store.
	pub(crate) silent_nodes:
		std::sync::Arc<crate::apps::federation::remote::services::wire::SilentNodes>,
	pub(crate) role_prompts: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// Phase-2 rollout gate for the Conductor Request contract (ADR 0240 §8):
	/// admitting Conductor Requests, Conductor Questions and their Journal
	/// shapes. Defaults to `false` (phase 1 reader-first rollout).
	pub(crate) conductor_requests: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// Phase-2 rollout gate for image-hold recovery migrations (ADR 0238 §6):
	/// admitting `ItemMigrated` transitions out of an image-mismatch
	/// `JudgmentHold`. Defaults to `false` (phase 1 reader-first rollout).
	pub(crate) image_hold_recovery: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// Phase-2 rollout gate for Journal outer-edge transitions (ADR 0227 §6):
	/// emitting `InterventionParked`, `InterventionResumeAuthorized`,
	/// `InterventionHoldCleared`, and scoped `HoldReleased` fields. Defaults to
	/// `false` (phase 1 reader-first rollout).
	pub(crate) journal_outer_edges: std::sync::Arc<std::sync::atomic::AtomicBool>,
	pub(crate) journal_cache: std::sync::Arc<crate::cache::JournalCache>,
}

/// Scratch Space uploads running at once.
const SCRATCH_UPLOADS: usize = 4;
/// Data connections of the Work pool a derived runtime opens for its worker,
/// before the extra connections of a Tool Batch. Step Admission decides how
/// many steps share it (ADR 0153).
const WORKER_POOL_CONNECTIONS: usize = 8;
const MAX_TOOL_PARALLELISM: usize = 4;

/// A derived runtime's Work pool: room for several steps and for the batched
/// calls of one Tool Batch.
fn worker_pool_connections(tool_parallelism: usize) -> usize {
	WORKER_POOL_CONNECTIONS + tool_parallelism.max(1) - 1
}

/// The process Tool Parallelism ceiling from `AIDASH_TOOL_PARALLELISM`; a pool
/// of `pool_connections` must hold at least one step at that ceiling.
pub(crate) fn tool_parallelism(value: Option<&str>, pool_connections: usize) -> Result<usize> {
	let ceiling = match value {
		Some(value) => value
			.parse::<usize>()
			.ok()
			.filter(|value| (1..=MAX_TOOL_PARALLELISM).contains(value))
			.ok_or_else(|| Error::Invalid("invalid AIDASH_TOOL_PARALLELISM".into()))?,
		None => 1,
	};
	if ceiling > 1 && crate::database::admission::step_weight(ceiling) > pool_connections {
		return Err(Error::Invalid(
			"AIDASH_TOOL_PARALLELISM needs more connections for one step than the database pool has"
				.into(),
		));
	}
	Ok(ceiling)
}

/// Sessions that connect under the Deployment's Keyless rule, as `keyless` and `clients` say.
pub(crate) fn plugin_sessions(
	keyless: &aidash_application::provider_access::KeylessAccess,
	clients: &aidash_integrations::tools::ToolClients,
) -> std::sync::Arc<aidash_integrations::plugin_sessions::McpPluginSessions> {
	std::sync::Arc::new(
		aidash_integrations::plugin_sessions::McpPluginSessions::new(
			keyless.clone(),
			clients.clone(),
		),
	)
}

pub use crate::apps::execution::serializers::run_inputs::RunInput;

/// Why [`Store::complete_from_worker`] returned without an ended Task.
#[derive(Debug)]
pub(crate) enum Settling {
	/// Left to the Card Writer of this Card.
	Card(Uuid),
	Failed(Error),
}

/// Who may save a Run: the worker holding its lease, or the Card Writer
/// ending a Settle Wait or converting a parked member to a Human wait.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RunFence {
	Worker(Uuid),
	Settle(Uuid),
	/// Revision read under the Run lock while parked without a worker.
	TeamWait(i64),
}

/// High-rank tail of `Store::claim_in`, deferred until after
/// `bindings::claimed` finishes memory admission (2650..2730) so lock
/// acquisition stays strictly ordered before `semantic_indexes` (2740) and
/// `run_inbox_heads` (3500).
pub(crate) struct ClaimFinalization {
	run_id: Uuid,
	binding_snapshot: aidash_domain::registry::bindings::BindingSnapshot,
	plan_admission: crate::apps::identity::repositories::provider_credentials::PlanAdmission,
	preloaded_embedding: Option<
		crate::apps::identity::repositories::provider_credentials::PreloadedEmbeddingProviders,
	>,
}

/// How a Run's message is attributed. `run` is the Run that published it on
/// this Node, recorded on the message itself; `tracked` also records it for
/// Run output visibility, which only scoped execution authority needs.
#[derive(Clone, Copy, Default)]
pub(crate) struct Publication {
	pub run: Option<Uuid>,
	pub tracked: bool,
}

impl Publication {
	/// Published by `run` on this Node.
	pub(crate) fn by(run: Uuid, tracked: bool) -> Self {
		Self {
			run: Some(run),
			tracked,
		}
	}
	fn tracked_run(self) -> Option<Uuid> {
		self.run.filter(|_| self.tracked)
	}
}

/// Home-owned routing data for one remote post, including any staged files.
#[derive(Clone, Copy)]
pub(crate) struct RemotePost<'a> {
	pub task: Uuid,
	pub attachments: &'a [Uuid],
}

pub(crate) struct RunResponseMessage<'a> {
	pub run: &'a Run,
	pub worker: uuid::Uuid,
	pub included_input_seq: i64,
	pub sender: &'a str,
	pub content: &'a str,
	pub key: &'a str,
}

pub(crate) struct RunMessageDelivery<'a> {
	pub thread: uuid::Uuid,
	pub task_id: uuid::Uuid,
	pub run_id: uuid::Uuid,
	pub sender: &'a str,
	pub content: &'a str,
	pub input_key: &'a str,
	pub message_key: &'a str,
}

pub(crate) struct FencedRunMessageOutput<'a> {
	pub thread: uuid::Uuid,
	pub task_id: uuid::Uuid,
	pub run_id: uuid::Uuid,
	pub included_input_seq: i64,
	pub sender: &'a str,
	pub content: &'a str,
	pub key: &'a str,
}

impl Store {
	pub(crate) async fn ensure_run_response_current(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		worker: Uuid,
		included_input_seq: i64,
	) -> Result<()> {
		self.pool
			.scoped_with(outside, scope, async |tx| {
				RunRecord::ensure_response_current(tx.as_mut(), run_id, worker, included_input_seq)
					.await
			})
			.await
	}
	pub(crate) async fn response_message_in_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		request: RunResponseMessage<'_>,
	) -> Result<()> {
		let RunResponseMessage {
			run,
			worker,
			included_input_seq,
			sender,
			content,
			key,
		} = request;
		self.pool
			.scoped_with(outside, scope, async |tx| {
				// The Run, its Subnode, then its inbox (ADR 0256). An ended Subnode
				// refuses as Forbidden ahead of a lost lease.
				RunRecord::hold_worker_lease(tx.as_mut(), run.id, worker).await?;
				super::subnodes::require_writable(tx.as_mut(), run.thread_id).await?;
				RunRecord::ensure_response_current(tx.as_mut(), run.id, worker, included_input_seq)
					.await?;
				RunRecord::worker_context(tx.as_mut()).await?;
				nonempty(content, "message")?;
				let audience =
					Self::resolve_run_audience(tx.as_mut(), Some(run.id), run.thread_id).await?;
				MessageRecord::publish_message(
					tx.as_mut(),
					crate::apps::workspaces::models::NewMessage {
						thread: run.thread_id,
						sender,
						content,
						key: Some(key),
						publisher: Publisher::Run(run.id),
						cause: None,
					},
					audience,
				)
				.await?;
				Ok(())
			})
			.await
	}

	pub(crate) async fn run_tenant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<aidash_domain::tenancy::TenantName> {
		self.run_tenancy(outside, run)
			.await?
			.tenant_name()
			.cloned()
			.ok_or(Error::Internal("a Run has no Tenant scope".into()))
	}

	/// The scope of a Run that a caller names only by id: the Tenant its row
	/// records, found across Tenants.
	pub(crate) async fn run_tenancy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<TenancyScope> {
		let lookup = TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		self.run_tenancy_in(self.pool.in_scope_with(outside, &lookup), run)
			.await
	}

	/// Like [`Self::run_tenancy`], for a caller that holds no transaction.
	pub(crate) async fn run_tenancy_with(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<TenancyScope> {
		let lookup = TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		self.run_tenancy_in(self.pool.in_scope_with(outside, &lookup), run)
			.await
	}

	async fn run_tenancy_in(
		&self,
		lookup: crate::database::native::InScope<'_>,
		run: Uuid,
	) -> Result<TenancyScope> {
		if let Some(tenant) = self.tenancies.run(run) {
			return Ok(tenant.into());
		}
		let tenant: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(lookup)
		.await?;
		let tenant = aidash_domain::tenancy::TenantName::new(
			tenant.ok_or_else(|| Error::NotFound("run".into()))?,
		)?;
		self.tenancies.remember_run(run, tenant.clone());
		Ok(tenant.into())
	}

	/// The Tenant that owns a local thread.
	pub(crate) async fn thread_tenant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<String> {
		if let Some(tenant) = self.tenancies.thread(thread) {
			return Ok(tenant.into_inner());
		}
		let scope = &TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		let tenant: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("threads"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(self.pool.in_scope_with(outside, scope))
		.await?;
		let tenant = tenant.ok_or_else(|| Error::NotFound("thread".into()))?;
		self.tenancies.remember_thread(
			thread,
			aidash_domain::tenancy::TenantName::new(tenant.clone())?,
		);
		Ok(tenant)
	}

	/// The scope of a Thread that a caller names only by id: its Tenant.
	pub(crate) async fn thread_tenancy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<TenancyScope> {
		Ok(TenancyScope::tenant(
			&self.thread_tenant(outside, thread).await?,
		)?)
	}

	/// The scope of a cross-node generation or semantic operation, found from
	/// the local record it names: this node's execution grant or admission of
	/// the Run, or the remote grant this node issued.
	pub(crate) async fn remote_tenancy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admission: Uuid,
		grant: Uuid,
	) -> Result<TenancyScope> {
		if let Some(tenant) = self.tenancies.run(admission) {
			return Ok(tenant.into());
		}
		if let Some(tenant) = self.tenancies.grant(grant) {
			return Ok(tenant.into());
		}
		let lookup = TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		let tenant: Option<(&str, String)> = self
			.pool
			.scoped_with(outside, &lookup, async |tx| {
				for (table, column, id) in [
					("authorization_execution", "run_id", admission),
					("authorization_remote_admissions", "id", admission),
					("authorization_remote_grants", "id", grant),
				] {
					let tenant = crate::database::native::query_scalar::<String>(
						&Query::select()
							.column(Alias::new("tenant"))
							.from(Alias::new(table))
							.and_where(Expr::col(Alias::new(column)).eq(Expr::value(id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **tx)
					.await?;
					if let Some(tenant) = tenant {
						return Ok(Some((table, tenant)));
					}
				}
				Ok(None)
			})
			.await?;
		match tenant {
			Some((table, tenant)) => {
				let tenant = aidash_domain::tenancy::TenantName::new(tenant)?;
				if table == "authorization_remote_grants" {
					self.tenancies.remember_grant(grant, tenant.clone());
				} else {
					self.tenancies.remember_run(admission, tenant.clone());
				}
				Ok(tenant.into())
			}
			None => Err(Error::NotFound("remote Run".into())),
		}
	}

	/// The Node that acts for the operation `remote_tenancy` found: the Node a
	/// remote Run executes at, the Node a remote grant was issued from, or the
	/// Node of a local Run.
	/// The Node a cross-Node operation of this admission and grant is sent from.
	/// In one Deployment the Home's grant and the receiver's Run live in the same
	/// database, so a row naming `peer` itself is the other end of the exchange
	/// and not the sender (#751).
	pub(crate) async fn remote_node(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		admission: Uuid,
		grant: Uuid,
		peer: Option<&aidash_domain::nodes::NodeName>,
	) -> Result<aidash_domain::nodes::NodeName> {
		let name: Option<String> = self
			.pool
			.scoped_with(outside, scope, async |tx| {
				for (table, column, id) in [
					("task_executions", "id", admission),
					("authorization_remote_admissions", "id", admission),
					("authorization_remote_grants", "id", grant),
				] {
					let node = crate::database::native::query_scalar::<String>(
						&Query::select()
							.column(Alias::new("node"))
							.from(Alias::new(table))
							.and_where(Expr::col(Alias::new(column)).eq(Expr::value(id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **tx)
					.await?;
					if node
						.as_deref()
						.is_some_and(|node| peer.is_none_or(|peer| peer.as_str() != node))
					{
						return Ok(node);
					}
				}
				Ok(None)
			})
			.await?;
		Ok(aidash_domain::nodes::NodeName::parse(
			&name.ok_or_else(|| Error::NotFound("remote Run".into()))?,
		)?)
	}

	/// Run admission requires a supported rendering and this Node's Cache Salt Key.
	pub(crate) fn require_run_projection(
		&self,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	) -> Result<()> {
		let agent = crate::registry::AgentConfig::from_snapshot(snapshot)?;
		aidash_domain::registry::execution_exposure(agent.exposure)
			.map_err(Error::ExposureRetired)?;
		aidash_domain::registry::execution_contract(
			agent.projection_version,
			agent.harness_contract,
		)
		.map_err(Error::ProjectionRetired)?;
		if self.cache_salt.is_none() {
			return Err(Error::Invalid(
				"this node has no Cache Salt Key for Native Runs".into(),
			));
		}
		Ok(())
	}

	/// The view of one Run's executor, in the Run's Tenant scope.
	pub fn for_run(&self, scope: TenancyScope) -> RunStore {
		RunStore {
			store: self.clone(),
			scope,
			offloaded: Default::default(),
			receipt_due: Default::default(),
			checkpointed: Default::default(),
		}
	}

	pub async fn from_pool(
		pool: sqlx::PgPool,
		deployment: aidash_domain::nodes::DeploymentId,
	) -> Result<Self> {
		Self::from_pool_inner(pool, deployment, true).await
	}

	/// Open a `Store` for ledger-initializing commands (`init`,
	/// `init-if-missing`) before any revocation ledger exists so startup does
	/// not emit a false `memory_recovery_closed` alert.
	pub(crate) async fn from_pool_without_recovery_verify(
		pool: sqlx::PgPool,
		deployment: aidash_domain::nodes::DeploymentId,
	) -> Result<Self> {
		Self::from_pool_inner(pool, deployment, false).await
	}

	async fn from_pool_inner(
		pool: sqlx::PgPool,
		deployment: aidash_domain::nodes::DeploymentId,
		verify_recovery: bool,
	) -> Result<Self> {
		let (control_pool, restoration_pool) = {
			let control = pool
				.options()
				.clone()
				.max_connections(16)
				.connect_with(pool.connect_options().as_ref().clone())
				.await?;
			let lazy = |max| {
				pool.options()
					.clone()
					.max_connections(max)
					.min_connections(0)
					.idle_timeout(std::time::Duration::from_secs(10))
					.connect_lazy_with(pool.connect_options().as_ref().clone())
			};
			(control, lazy(4))
		};
		Self::from_pools(
			pool.into(),
			control_pool.into(),
			restoration_pool.into(),
			None,
			deployment,
			verify_recovery,
		)
		.await
	}

	pub(crate) async fn from_process_pools(
		pools: crate::database::runtime::ProcessPools,
		deployment: aidash_domain::nodes::DeploymentId,
	) -> Result<Self> {
		Self::from_pools(
			pools.work.clone(),
			pools.control,
			pools.work,
			Some(pools.recovery),
			deployment,
			true,
		)
		.await
	}

	pub async fn from_gateway_pool(
		pool: Pool,
		deployment: aidash_domain::nodes::DeploymentId,
	) -> Result<Self> {
		let mut store =
			Self::from_pools(pool.clone(), pool.clone(), pool, None, deployment, true).await?;
		// Standalone gateways share one pool across all handles, including
		// derived runtimes. They do not run the execution worker.
		store.process_recovery_pool = Some(store.pool.clone());
		store.standalone_gateway = true;
		// A gateway serves untrusted traffic, and its role may not read the
		// placement of a Node (#2829).
		Ok(store.with_journal_cache(std::sync::Arc::new(crate::cache::JournalCache::off())))
	}

	async fn from_pools(
		pool: Pool,
		control_pool: Pool,
		restoration_pool: Pool,
		process_recovery_pool: Option<Pool>,
		deployment: aidash_domain::nodes::DeploymentId,
		verify_recovery: bool,
	) -> Result<Self> {
		let ceiling = tool_parallelism(
			std::env::var("AIDASH_TOOL_PARALLELISM").ok().as_deref(),
			pool.usage().max as usize,
		)?;
		let tool_slots = aidash_application::ports::execution::ToolSlots::new(ceiling);
		let working_memory = aidash_application::worker_budget::WorkingMemoryBudget::from_env()?;
		let worker_spool = aidash_application::worker_budget::WorkerSpool::from_env()?;
		let step_admission =
			std::sync::Arc::new(crate::database::admission::StepAdmission::with_budgets(
				pool.usage().max as usize,
				ceiling,
				working_memory,
				worker_spool,
			));
		let memory_recovery: Option<
			std::sync::Arc<dyn aidash_application::ports::memory::MemoryRecovery>,
		> = if let Some(object_recovery) =
			crate::semantic::repositories::recovery::object_store::ObjectStorageRecovery::from_env(
				deployment.to_string(),
			)? {
			Some(std::sync::Arc::new(object_recovery))
		} else {
			std::env::var_os("AIDASH_MEMORY_RECOVERY_DIR")
				.map(|directory| {
					crate::semantic::repositories::recovery::FileRecovery::from_env(
						directory.into(),
						deployment.to_string(),
					)
				})
				.transpose()?
				.map(|recovery| {
					std::sync::Arc::new(recovery)
						as std::sync::Arc<dyn aidash_application::ports::memory::MemoryRecovery>
				})
		};
		if verify_recovery && let Some(recovery) = &memory_recovery {
			let _ = recovery.verify().await;
		}
		let provider_clients = crate::semantic::backend::clients()?;
		let tool_clients = aidash_integrations::tools::ToolClients::new()?;
		// One access, shared by the sessions and by everything that reads `keyless`, so that
		// an origin permitted later reaches both.
		let keyless = aidash_application::provider_access::KeylessAccess::default();
		let journal_cache = pool.journal_cache().clone();
		Ok(Self {
			cells: Default::default(),
			pool,
			control_pool,
			process_recovery_pool,
			restoration_pool,
			scratch_upload_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(SCRATCH_UPLOADS)),
			deployment,
			offering: aidash_domain::offering::Offering::SelfHosted,
			standalone_gateway: false,
			semantic_client: provider_clients.direct.clone(),
			provider_clients,
			plugin_sessions: plugin_sessions(&keyless, &tool_clients),
			stdio_sessions: Default::default(),
			browser_sessions: Default::default(),
			run_credentials: Default::default(),
			tool_clients,
			keyless,
			egress: Default::default(),
			data_protection_floor: aidash_domain::data_protection::Floor::default(),
			test_limit_ceilings: Default::default(),
			duty_poll: std::time::Duration::from_secs(15),
			schedule_tier: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview_limits: aidash_domain::preview::live::Limits::default(),
			capacity: Default::default(),
			egress_prices: Default::default(),
			preview_domain: None,
			preview_pod_port: None,
			recovery_cursors: Default::default(),
			run_drains: Default::default(),
			tenancies: Default::default(),
			tool_slots,
			step_admission: step_admission.clone(),
			cache_salt: None,
			usage: std::sync::Arc::new(aidash_application::usage::NoUsage),
			admission: std::sync::Arc::new(aidash_application::usage::AlwaysAdmit),
			provider_credentials: None,
			oauth_connections: None,
			site_signins: None,
			plan_connections: None,
			tenant_secrets: None,
			duty_webhook_secrets: None,
			managed_webhook_secrets: None,
			provider_key_material_reader: None,
			capability_issuer: None,
			capabilities: crate::capabilities::Runtime::from_env()?
				.with_worker_spool(step_admission.spool().clone()),
			http_services: Default::default(),
			in_process: Default::default(),
			grant_peer_cache: Default::default(),
			silent_nodes: Default::default(),
			role_prompts: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
				role_prompts_enabled(),
			)),
			conductor_requests: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
			image_hold_recovery: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
			journal_outer_edges: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
			journal_cache,
		}
		.with_memory_recovery(memory_recovery))
	}

	/// Attach the deployment issuer and Tenant Bindings to every authority pool.
	pub fn with_dashboard_policy(
		mut self,
		policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Self {
		self.pool = self.pool.with_dashboard_policy(policy.clone());
		self.control_pool = self.control_pool.with_dashboard_policy(policy.clone());
		self.process_recovery_pool = self
			.process_recovery_pool
			.map(|pool| pool.with_dashboard_policy(policy));
		self
	}
	/// Attach this node's Cache Salt Keys for salted Run creation and inference.
	pub fn with_cache_salt(
		mut self,
		keys: Option<aidash_integrations::inference::CacheSaltKeys>,
	) -> Self {
		self.cache_salt = keys;
		self
	}

	/// Attach the shared cross-request Subnode Journal and Binding snapshot cache.
	pub fn with_journal_cache(mut self, cache: std::sync::Arc<crate::cache::JournalCache>) -> Self {
		self.pool = self.pool.with_journal_cache(cache.clone());
		self.control_pool = self.control_pool.with_journal_cache(cache.clone());
		self.restoration_pool = self.restoration_pool.with_journal_cache(cache.clone());
		self.process_recovery_pool = self
			.process_recovery_pool
			.map(|pool| pool.with_journal_cache(cache.clone()));
		self.journal_cache = cache;
		self
	}

	/// Return the shared cross-request Subnode Journal and Binding snapshot cache.
	pub fn journal_cache(&self) -> &std::sync::Arc<crate::cache::JournalCache> {
		&self.journal_cache
	}
	pub(crate) fn plan_service(
		&self,
	) -> std::result::Result<
		&std::sync::Arc<aidash_application::plan_connections::Service>,
		aidash_domain::plan_connections::Unavailable,
	> {
		use aidash_domain::plan_connections::Unavailable;
		let service = self
			.plan_connections
			.as_ref()
			.ok_or(Unavailable::NeedsPostgresSecretStore)?;
		if self.data_protection_floor.forbid_plan_connections {
			return Err(Unavailable::ForbiddenByDeployment);
		}
		Ok(service)
	}
	/// Minimum Data Protection Level applied to every current Tenant policy.
	pub fn with_data_protection_floor(
		mut self,
		floor: aidash_domain::data_protection::Floor,
	) -> Self {
		self.data_protection_floor = floor;
		self
	}
	pub(crate) fn server_attaches_secrets(&self) -> bool {
		self.standalone_gateway && self.offering == aidash_domain::offering::Offering::SelfHosted
	}
	pub fn with_offering(mut self, offering: aidash_domain::offering::Offering) -> Self {
		self.offering = offering;
		self
	}

	pub fn with_directory(mut self, cells: impl IntoIterator<Item = (String, String)>) -> Self {
		self.cells = std::sync::Arc::new(crate::database::cells::Cells::new(cells));
		self
	}
	pub fn with_capacity(mut self, capacity: aidash_domain::capacity::DeploymentCapacity) -> Self {
		self.capacity = capacity;
		self.capabilities = self.capabilities.with_capacity(capacity);
		self
	}

	pub fn with_preview_limits(mut self, limits: aidash_domain::preview::live::Limits) -> Self {
		self.preview_limits = limits;
		self
	}

	/// Enable role prompts for this store. Tests and the release acceptance
	/// run switch it on without reading the deployment environment.
	pub fn set_role_prompts(&self, enabled: bool) {
		self.role_prompts
			.store(enabled, std::sync::atomic::Ordering::Relaxed);
	}

	/// Configure the ADR 0240 phase-2 Conductor Request switch from `[deployment]`.
	pub fn with_conductor_requests(mut self, enabled: bool) -> Self {
		self.conductor_requests = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(enabled));
		self
	}

	/// Toggle the ADR 0240 phase-2 Conductor Request switch across clones of this Store.
	pub fn set_conductor_requests(&self, enabled: bool) {
		self.conductor_requests
			.store(enabled, std::sync::atomic::Ordering::Relaxed);
	}

	/// Whether new Conductor Requests are admitted (ADR 0240 §8). Readers always
	/// accept the new Journal shapes; a Card whose Conductor binding lacks
	/// `request_reply` stays on the legacy contract either way.
	pub fn conductor_requests_enabled(&self) -> bool {
		self.conductor_requests
			.load(std::sync::atomic::Ordering::Relaxed)
	}

	/// Configure the ADR 0238 §6 phase-2 image-hold recovery switch from `[deployment]`.
	pub fn with_image_hold_recovery(mut self, enabled: bool) -> Self {
		self.image_hold_recovery = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(enabled));
		self
	}

	/// Toggle the ADR 0238 §6 phase-2 image-hold recovery switch across clones of this Store.
	pub fn set_image_hold_recovery(&self, enabled: bool) {
		self.image_hold_recovery
			.store(enabled, std::sync::atomic::Ordering::Relaxed);
	}

	/// Whether held-item image-recovery migrations are admitted (ADR 0238 §6).
	/// Readers always accept replaying them during phase 1.
	pub fn image_hold_recovery_enabled(&self) -> bool {
		self.image_hold_recovery
			.load(std::sync::atomic::Ordering::Relaxed)
	}

	/// Configure the ADR 0227 §6 phase-2 Journal outer-edge switch from `[deployment]`.
	pub fn with_journal_outer_edges(mut self, enabled: bool) -> Self {
		self.journal_outer_edges = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(enabled));
		self
	}

	/// Toggle the ADR 0227 §6 phase-2 Journal outer-edge switch across clones of this Store.
	pub fn set_journal_outer_edges(&self, enabled: bool) {
		self.journal_outer_edges
			.store(enabled, std::sync::atomic::Ordering::Relaxed);
	}

	/// Whether Journal outer-edge event shapes are emitted (ADR 0227 §6).
	/// Readers always accept replaying them during phase 1.
	pub fn journal_outer_edges_enabled(&self) -> bool {
		self.journal_outer_edges
			.load(std::sync::atomic::Ordering::Relaxed)
	}

	pub fn with_preview(mut self, domain: Option<String>, pod_port: Option<u16>) -> Self {
		self.preview_domain = domain;
		self.preview_pod_port = pod_port;
		self
	}

	pub fn with_duties(mut self, poll: std::time::Duration) -> Self {
		self.duty_poll = poll;
		self
	}
	pub fn with_test_limit_ceilings(
		mut self,
		ceilings: aidash_domain::registry::workbench::sandbox::TestLimitCeilings,
	) -> Self {
		self.test_limit_ceilings = ceilings;
		self
	}
	pub fn with_egress(mut self, egress: aidash_integrations::federation::Egress) -> Self {
		self.egress = egress;
		self
	}
	pub fn with_keyless_origins(
		mut self,
		origins: aidash_domain::keyless::PermittedOrigins,
	) -> Self {
		self.keyless = aidash_application::provider_access::KeylessAccess::permitting(origins);
		self.plugin_sessions = plugin_sessions(&self.keyless, &self.tool_clients);
		self
	}
	pub fn with_hosted_model_origins(
		mut self,
		origins: aidash_domain::keyless::PermittedOrigins,
	) -> Self {
		self.keyless = self.keyless.with_deployment_hosted(origins);
		self.plugin_sessions = plugin_sessions(&self.keyless, &self.tool_clients);
		self
	}
	pub(crate) fn with_memory_recovery(
		mut self,
		recovery: Option<std::sync::Arc<dyn aidash_application::ports::memory::MemoryRecovery>>,
	) -> Self {
		self.pool = self.pool.with_memory_recovery(recovery.clone());
		self.control_pool = self.control_pool.with_memory_recovery(recovery.clone());
		self.process_recovery_pool = self
			.process_recovery_pool
			.map(|pool| pool.with_memory_recovery(recovery));
		self
	}

	/// Production runtimes share the fixed Work and Control pools. Embedded
	/// fixtures can still open a separately closable handle to simulate restarts.
	pub async fn isolated_pool(&self) -> Result<Self> {
		if self.process_recovery_pool.is_some() {
			return Ok(self.clone());
		}
		let mut store = self.worker_pool().await?;
		store.control_pool = self
			.control_pool
			.options()
			.clone()
			.max_connections(4)
			.idle_timeout(std::time::Duration::from_secs(10))
			.connect_with(self.control_pool.connect_options().as_ref().clone())
			.await?
			.into();
		store.control_pool = store
			.control_pool
			.with_memory_recovery(self.control_pool.memory_recovery())
			.with_dashboard_policy(self.control_pool.dashboard_policy());
		Ok(store)
	}

	/// Reuse the process Work and Control pools in a runtime worker.
	pub async fn worker_pool(&self) -> Result<Self> {
		if self.process_recovery_pool.is_some() {
			return Ok(self.clone());
		}
		let pool = self
			.pool
			.options()
			.clone()
			.max_connections(worker_pool_connections(self.tool_slots.ceiling()) as u32)
			.idle_timeout(std::time::Duration::from_secs(10))
			.connect_with(self.pool.connect_options().as_ref().clone())
			.await?;
		Ok(Self {
			cells: self.cells.clone(),
			pool: Pool::from(pool)
				.with_memory_recovery(self.pool.memory_recovery())
				.with_dashboard_policy(self.pool.dashboard_policy())
				.with_journal_cache(self.journal_cache.clone()),
			control_pool: self.control_pool.clone(),
			process_recovery_pool: None,
			restoration_pool: self.restoration_pool.clone(),
			scratch_upload_slots: self.scratch_upload_slots.clone(),
			deployment: self.deployment.clone(),
			offering: self.offering,
			standalone_gateway: self.standalone_gateway,
			semantic_client: self.semantic_client.clone(),
			provider_clients: self.provider_clients.clone(),
			tool_clients: self.tool_clients.clone(),
			keyless: self.keyless.clone(),
			plugin_sessions: self.plugin_sessions.clone(),
			stdio_sessions: self.stdio_sessions.clone(),
			browser_sessions: self.browser_sessions.clone(),
			run_credentials: self.run_credentials.clone(),
			egress: self.egress.clone(),
			egress_prices: self.egress_prices,
			data_protection_floor: self.data_protection_floor,
			test_limit_ceilings: self.test_limit_ceilings,
			duty_poll: self.duty_poll,
			schedule_tier: self.schedule_tier.clone(),
			preview_limits: self.preview_limits.clone(),
			capacity: self.capacity,
			preview_domain: self.preview_domain.clone(),
			preview_pod_port: self.preview_pod_port,
			recovery_cursors: self.recovery_cursors.clone(),
			run_drains: self.run_drains.clone(),
			tenancies: self.tenancies.clone(),
			tool_slots: self.tool_slots.clone(),
			step_admission: std::sync::Arc::new(
				crate::database::admission::StepAdmission::with_all_budgets(
					worker_pool_connections(self.tool_slots.ceiling()),
					self.tool_slots.ceiling(),
					self.step_admission.memory().clone(),
					self.step_admission.http_memory().clone(),
					self.step_admission.spool().clone(),
				),
			),
			cache_salt: self.cache_salt.clone(),
			usage: self.usage.clone(),
			admission: self.admission.clone(),
			provider_credentials: self.provider_credentials.clone(),
			oauth_connections: self.oauth_connections.clone(),
			site_signins: self.site_signins.clone(),
			plan_connections: self.plan_connections.clone(),
			tenant_secrets: self.tenant_secrets.clone(),
			duty_webhook_secrets: self.duty_webhook_secrets.clone(),
			managed_webhook_secrets: self.managed_webhook_secrets.clone(),
			provider_key_material_reader: self.provider_key_material_reader.clone(),
			capability_issuer: self.capability_issuer.clone(),
			capabilities: self.capabilities.clone(),
			http_services: self.http_services.clone(),
			in_process: self.in_process.clone(),
			grant_peer_cache: self.grant_peer_cache.clone(),
			silent_nodes: self.silent_nodes.clone(),
			role_prompts: self.role_prompts.clone(),
			conductor_requests: self.conductor_requests.clone(),
			image_hold_recovery: self.image_hold_recovery.clone(),
			journal_outer_edges: self.journal_outer_edges.clone(),
			journal_cache: self.journal_cache.clone(),
		})
	}

	/// Use independent Recovery capacity for maintenance data operations.
	/// Control operations and Visibility Epoch reads still use the process Control pool.
	pub async fn recovery_pool(&self) -> Result<Self> {
		if let Some(pool) = &self.process_recovery_pool {
			return Ok(Self {
				pool: pool.clone(),
				..self.clone()
			});
		}
		let pool = self
			.pool
			.options()
			.clone()
			.max_connections(4)
			.idle_timeout(std::time::Duration::from_secs(10))
			.connect_with(self.pool.connect_options().as_ref().clone())
			.await?;
		let control_pool: Pool = self
			.control_pool
			.options()
			.clone()
			.max_connections(4)
			.idle_timeout(std::time::Duration::from_secs(10))
			.connect_with(self.control_pool.connect_options().as_ref().clone())
			.await?
			.into();
		Ok(Self {
			cells: self.cells.clone(),
			pool: Pool::from(pool)
				.with_memory_recovery(self.pool.memory_recovery())
				.with_dashboard_policy(self.pool.dashboard_policy())
				.with_journal_cache(self.journal_cache.clone()),
			process_recovery_pool: None,
			restoration_pool: self.restoration_pool.clone(),
			scratch_upload_slots: self.scratch_upload_slots.clone(),
			control_pool: control_pool
				.with_memory_recovery(self.control_pool.memory_recovery())
				.with_dashboard_policy(self.control_pool.dashboard_policy()),
			deployment: self.deployment.clone(),
			offering: self.offering,
			standalone_gateway: self.standalone_gateway,
			semantic_client: self.semantic_client.clone(),
			provider_clients: self.provider_clients.clone(),
			tool_clients: self.tool_clients.clone(),
			keyless: self.keyless.clone(),
			plugin_sessions: self.plugin_sessions.clone(),
			stdio_sessions: self.stdio_sessions.clone(),
			browser_sessions: self.browser_sessions.clone(),
			run_credentials: self.run_credentials.clone(),
			egress: self.egress.clone(),
			egress_prices: self.egress_prices,
			data_protection_floor: self.data_protection_floor,
			test_limit_ceilings: self.test_limit_ceilings,
			duty_poll: self.duty_poll,
			schedule_tier: self.schedule_tier.clone(),
			preview_limits: self.preview_limits.clone(),
			capacity: self.capacity,
			preview_domain: self.preview_domain.clone(),
			preview_pod_port: self.preview_pod_port,
			recovery_cursors: self.recovery_cursors.clone(),
			run_drains: self.run_drains.clone(),
			tenancies: self.tenancies.clone(),
			tool_slots: self.tool_slots.clone(),
			step_admission: self.step_admission.clone(),
			cache_salt: self.cache_salt.clone(),
			usage: self.usage.clone(),
			admission: self.admission.clone(),
			provider_credentials: self.provider_credentials.clone(),
			oauth_connections: self.oauth_connections.clone(),
			site_signins: self.site_signins.clone(),
			plan_connections: self.plan_connections.clone(),
			tenant_secrets: self.tenant_secrets.clone(),
			duty_webhook_secrets: self.duty_webhook_secrets.clone(),
			managed_webhook_secrets: self.managed_webhook_secrets.clone(),
			provider_key_material_reader: self.provider_key_material_reader.clone(),
			capability_issuer: self.capability_issuer.clone(),
			capabilities: self.capabilities.clone(),
			http_services: self.http_services.clone(),
			in_process: self.in_process.clone(),
			grant_peer_cache: self.grant_peer_cache.clone(),
			silent_nodes: self.silent_nodes.clone(),
			role_prompts: self.role_prompts.clone(),
			conductor_requests: self.conductor_requests.clone(),
			image_hold_recovery: self.image_hold_recovery.clone(),
			journal_outer_edges: self.journal_outer_edges.clone(),
			journal_cache: self.journal_cache.clone(),
		})
	}
	/// The UUID is stable before publication. Read its cursor after commit.
	pub async fn event(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Uuid> {
		self.event_in_executor(&mut **tx, thread, kind, data).await
	}
	/// The Thread an event of `run` belongs to: none for a Run executing here for another
	/// Home, whose Thread this Node does not hold and no event row can name (ADR 0139).
	pub(crate) fn event_thread(&self, run: Option<&Run>, thread: Uuid) -> Option<Uuid> {
		match run {
			Some(run) if !run.is_local(self.deployment.as_str()) => None,
			_ => Some(thread),
		}
	}
	pub(crate) async fn event_in_executor(
		&self,
		tx: &mut dyn TransactionExecutor,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Uuid> {
		event_records::record(tx, thread, kind, data, None).await
	}
	/// An event of the Run `run`; see [`event_records::append_run`].
	pub(crate) async fn run_event(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: Uuid,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<()> {
		event_records::append_run(&mut **tx, run, thread, kind, data).await
	}
	pub async fn emit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Event> {
		use reinhardt::core::exception::{
			DatabaseError, DatabaseErrorKind, Error as FrameworkError,
		};
		let id = Uuid::new_v4();
		let mut publication = PublicationRetry::default();
		let result = loop {
			let attempt = self
				.pool
				.atomic_with(outside, scope, async |tx| {
					event_records::record_id(tx, id, thread, kind, data.clone(), None).await
				})
				.await;
			if let ControlFlow::Break(result) = publication.settle(attempt).await {
				break result;
			}
		};
		match result {
			Ok(_) => self
				.committed_event(outside, scope, id)
				.await
				.map_err(|cause| {
					Error::from(FrameworkError::from(
						DatabaseError::new(
							DatabaseErrorKind::Transaction,
							format!("committed event {id} could not be read"),
						)
						.with_code("event_committed")
						.with_source(cause),
					))
				}),
			// The event is its own receipt. An unavailable or missing receipt
			// never authorizes a second insert.
			Err(cause) if cause.has_database_code("08007") => self
				.committed_event(outside, scope, id)
				.await
				.or(Err(cause)),
			Err(cause) => Err(cause),
		}
	}
	/// Resolve a writer receipt under the reader's current Tenant scope.
	pub async fn committed_event(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<Event> {
		use reinhardt::db::orm::Model;
		self.pool
			.atomic_with(outside, scope, async |tx| {
				Ok(EventRecord::objects()
					.filter(EventRecord::field_id().eq(id))
					.get_with_db(tx)
					.await?
					.into())
			})
			.await
	}
	pub async fn create_thread(
		&self,
		scope: &TenancyScope,
		owner: &str,
		title: &str,
	) -> Result<Thread> {
		let tenant = scope
			.tenant_name()
			.ok_or(Error::Internal(
				"a Thread is created without a Tenant scope".into(),
			))?
			.as_str();
		nonempty(title, "title")?;
		retry_publication(|| async {
			let store = self.clone();
			let scope = scope.clone();
			let tenant = tenant.to_owned();
			let owner = owner.to_owned();
			let title = title.to_owned();
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							let node: String = crate::database::native::query_scalar(
								&Query::select()
									.column(Alias::new("name"))
									.from(Alias::new("nodes"))
									.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
									.and_where(Expr::col("is_default"))
									.to_string(PostgresQueryBuilder),
							)
							.scalar_one(&mut **tx)
							.await?;
							let node = aidash_domain::nodes::NodeName::parse(&node)?;
							let scratch_space_id =
								crate::apps::workspaces::repositories::scratch::default_space_id(
									&mut **tx,
									&tenant,
									node.as_str(),
								)
								.await?;
							let thread = store
								.create_thread_in(
									tx,
									ThreadInsert {
										card_thread_id: None,
										id: Uuid::new_v4(),
										tenant: &tenant,
										node: &node,
										title: &title,
										scratch_space_id,
										created_by: &owner,
										completion_review: None,
									},
								)
								.await?;
							store
								.record_thread_tenant_in(tx, thread.id, &tenant, &owner)
								.await?;
							Ok(thread)
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value
		})
		.await
	}
	pub(crate) async fn record_thread_tenant_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		tenant: &str,
		owner: &str,
	) -> Result<()> {
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("authorization_threads"))
				.columns([
					Alias::new("thread_id"),
					Alias::new("tenant"),
					Alias::new("owner_subject"),
				])
				.values_panic([Expr::value(thread), Expr::value(tenant), Expr::value(owner)])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(())
	}
	pub(crate) async fn create_thread_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		input: ThreadInsert<'_>,
	) -> Result<Thread> {
		let ThreadInsert {
			card_thread_id,
			id,
			tenant,
			node,
			title,
			scratch_space_id,
			created_by,
			completion_review,
		} = input;
		nonempty(title, "title")?;
		let w_row = crate::database::lock_order::execute_fresh_row_returning_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			crate::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns([
						Alias::new("id"),
						Alias::new("node"),
						Alias::new("title"),
						Alias::new("tenant"),
						Alias::new("scratch_space_id"),
						Alias::new("created_by"),
						Alias::new("card_thread_id"),
						Alias::new("completion_review"),
					])
					.from_subquery(
						Query::select()
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(id).into()],
							))
							.expr(Expr::value(node.as_str().to_owned()))
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(title.to_owned()).into()],
							))
							.expr(Expr::value(tenant.to_owned()))
							.expr(Expr::value(scratch_space_id))
							.expr(Expr::value(created_by.to_owned()))
							.expr(Expr::value(card_thread_id))
							.expr(Expr::value(completion_review))
							.to_owned(),
					)
					.returning_all();
			},
		)
		.await?
		.ok_or_else(|| Error::Conflict("thread creation returned no row".into()))?;
		let w: Thread = crate::database::Record::decode(&w_row)?;
		self.event(tx, Some(w.id), "thread.created", json!(w))
			.await?;
		Ok(w)
	}
	pub async fn threads(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
	) -> Result<Vec<Thread>> {
		Ok(self
			.pool
			.atomic_with(outside, scope, async |tx| {
				ThreadRecord::newest_first(tx).await
			})
			.await?
			.into_iter()
			.map(Into::into)
			.collect())
	}
	pub async fn thread(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<Thread> {
		Ok(self
			.pool
			.atomic_with(outside, scope, async |tx| ThreadRecord::read(tx, id).await)
			.await?
			.into())
	}
	pub async fn update_title(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		title: &str,
	) -> Result<Thread> {
		let store = self.clone();
		let scope = scope.clone();
		let title = title.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store.update_thread_in(tx, id, revision, &title, None).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub(crate) async fn update_thread_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		revision: i64,
		title: &str,
		completion_review: Option<Option<bool>>,
	) -> Result<Thread> {
		nonempty(title, "title")?;
		let w_row = crate::database::lock_order::execute_update_returning_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			|update| {
				update.value_expr(
					Alias::new("title"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(title.to_owned()).into()],
					),
				);
				if let Some(review) = completion_review {
					update.value_expr(Alias::new("completion_review"), Expr::value(review));
				}
				update
					.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ? AND revision = ?)".to_owned(),
						vec![
							Expr::value(id).into(),
							Expr::value(revision).into(),
						],
					))
					.and_where(Expr::col("closed_at").is_null())
					// Rechecked on the row a concurrent deletion wrote, so a
					// deleted Thread is never renamed (#1008).
					.and_where(Expr::col(Alias::new("deleted_at")).is_null())
					.returning_all();
			},
		)
		.await?
		.ok_or_else(|| Error::Conflict("thread revision changed".into()))?;
		let w: Thread = crate::database::Record::decode(&w_row)?;
		self.event(tx, Some(id), "thread.updated", json!(w)).await?;
		Ok(w)
	}
	pub async fn task(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<Task> {
		Ok(self
			.pool
			.atomic_with(outside, scope, async |tx| TaskRecord::read(tx, id).await)
			.await?
			.into())
	}
	pub async fn task_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		offset: u64,
	) -> Result<TaskPage> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				TaskRecord::page(tx, offset).await
			})
			.await
	}
	pub async fn tasks(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		thread: Option<Uuid>,
	) -> Result<Vec<Task>> {
		Ok(self
			.pool
			.atomic_with(outside, scope, async |tx| {
				TaskRecord::chronological(tx, thread).await
			})
			.await?
			.into_iter()
			.map(Into::into)
			.collect())
	}
	pub async fn create_task(
		&self,
		scope: &TenancyScope,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
	) -> Result<Task> {
		retry_publication(|| async {
			let store = self.clone();
			let scope = scope.clone();
			let input = input.clone();
			let creator = creator.to_owned();
			let key = key.map(str::to_owned);
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							store
								.create_task_in(tx, thread, &input, &creator, key.as_deref())
								.await
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value
		})
		.await
	}
	pub(crate) async fn create_task_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
	) -> Result<Task> {
		self.create_task_with_duty_in(tx, thread, input, creator, key, None)
			.await
	}

	/// Create a fresh Task using a caller-assigned deterministic UUID (for example,
	/// a Delivery Follow-up Task admitted by the Card Writer under ADR 0274).
	pub(crate) async fn create_task_with_id_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
		task_id: Uuid,
	) -> Result<Task> {
		if aidash_domain::deliverable::Correction::from_requirements(&input.requirements)?.is_some()
			|| aidash_domain::deliverable::ExternalAgentFindingsRequest::from_requirements(
				&input.requirements,
			)?
			.is_some()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		self.insert_task_in(tx, thread, input, creator, key, None, Some(task_id))
			.await
	}

	pub(crate) async fn create_task_with_duty_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
		duty: Option<DutyTaskStart>,
	) -> Result<Task> {
		if aidash_domain::deliverable::Correction::from_requirements(&input.requirements)?.is_some()
			|| aidash_domain::deliverable::ExternalAgentFindingsRequest::from_requirements(
				&input.requirements,
			)?
			.is_some()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		self.insert_task_in(tx, thread, input, creator, key, duty, None)
			.await
	}

	/// Workspace admission has checked the person's cited records in this transaction.
	pub(crate) async fn create_cited_task_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
	) -> Result<Task> {
		self.insert_task_in(tx, thread, input, creator, key, None, None)
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn insert_task_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: Option<&str>,
		duty: Option<DutyTaskStart>,
		fixed_id: Option<Uuid>,
	) -> Result<Task> {
		nonempty(&input.title, "task title")?;
		nonempty(&input.description, "task description")?;
		aidash_domain::goal::validate_goal(input.goal.as_deref())?;
		if !input.requirements.is_object() {
			return Err(Error::Invalid("requirements must be an object".into()));
		}
		aidash_domain::deliverable::search_requirements(&input.requirements)?;
		finalization::insert_target(tx, thread).await?;
		// Conducted admission seals the Thread after inserting its sole Root Task.
		if crate::apps::workspaces::models::Thread::lock_for_task(&mut **tx, thread).await?
			&& input.parent_id.is_none()
		{
			return Err(Error::Conflict(
				"a conducted Thread already has its Root Task".into(),
			));
		}
		for dep in input.dependencies.iter().chain(input.parent_id.iter()) {
			let valid: bool = {
				let query_bind_1 = dep;
				let query_bind_2 = thread;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(EXISTS(SELECT 1 FROM tasks WHERE id = ? AND thread_id = ?))"
								.to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
							],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?
			};
			if !valid {
				return Err(Error::Invalid(
					"dependencies and parent must belong to the same thread".into(),
				));
			}
		}
		let mut ancestor = input.parent_id;
		let mut visited = std::collections::BTreeSet::new();
		while let Some(id) = ancestor {
			if input.dependencies.contains(&id) || !visited.insert(id) {
				return Err(Error::Invalid(
					"task dependencies cannot include an ancestor".into(),
				));
			}
			ancestor = {
				let query_bind_1 = id;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.column(reinhardt::query::Alias::new("parent_id"))
						.from(reinhardt::query::Alias::new("tasks"))
						.and_where(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("id"),
							))
							.eq(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							)),
						)
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?
			};
		}
		// Completion takes the same row lock before testing its children.
		if let Some(parent) = input.parent_id
			&& finalization::task(tx, parent).await?.status.is_terminal()
		{
			let replay: bool = {
				let query_bind_1 = key;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(EXISTS(SELECT 1 FROM tasks WHERE creation_key = ?))".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?
			};
			if !replay {
				return Err(Error::Conflict(
					"cannot add a child to a terminal parent".into(),
				));
			}
			// A lost Home reply rolls back the receiving Card transaction,
			// but its Run must still replay the exact frozen completion. The
			// parent lock serializes this check with staging the Card. A
			// refused attempt clears the freeze when the Run enters its hold.
			if !replay && finalization::receiving_completion_pending(tx, thread).await? {
				return Err(Error::TransactionPending);
			}
		}
		// Both associations must be in place before emitting task.created.
		let (duty_id, started_by_duty) = match duty {
			Some(DutyTaskStart::Automatic(duty)) => (Some(duty), Some(duty)),
			Some(DutyTaskStart::Manual(duty)) => (Some(duty), None),
			None => (None, None),
		};
		let goal = match (input.goal.clone(), duty_id) {
			(Some(goal), _) => Some(goal),
			(None, Some(duty)) => {
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("goal"))
						.from(Alias::new("duties"))
						.and_where(Expr::col("id").eq(Expr::value(duty)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?
			}
			(None, None) => None,
		};
		let task: Option<Task> = {
			let query_bind_1 = fixed_id.unwrap_or_else(Uuid::new_v4);
			let query_bind_2 = thread;
			let query_bind_3 = &input.title;
			let query_bind_4 = &input.description;
			let query_bind_5 = &input.requirements;
			let query_bind_6 = creator;
			let query_bind_7 = &input.dependencies;
			let query_bind_8 = input.parent_id;
			let query_bind_9 = key;
			let task_model = input
				.task_model
				.as_ref()
				.map(serde_json::to_value)
				.transpose()?;
			let tenant = crate::database::scope::tenant_of("threads", "id", query_bind_2);
			// The caller holds the Thread. Nobody can hold the new UUID, and one
			// creation key belongs to one Thread, so the key check waits only for
			// a creator that this Thread lock lets in too.
			let row = crate::database::lock_order::execute_insert_returning_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(query_bind_1)],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::FreshInsert::Root),
				|insert| {
					insert
						.columns([
							reinhardt::query::Alias::new("id"),
							reinhardt::query::Alias::new("thread_id"),
							reinhardt::query::Alias::new("title"),
							reinhardt::query::Alias::new("description"),
							reinhardt::query::Alias::new("goal"),
							reinhardt::query::Alias::new("requirements"),
							reinhardt::query::Alias::new("created_by"),
							reinhardt::query::Alias::new("dependencies"),
							reinhardt::query::Alias::new("parent_id"),
							reinhardt::query::Alias::new("creation_key"),
							reinhardt::query::Alias::new("duty_id"),
							reinhardt::query::Alias::new("started_by_duty"),
							reinhardt::query::Alias::new("task_model"),
							reinhardt::query::Alias::new("tenant"),
						])
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(Expr::value(query_bind_1.to_owned()))
								.expr(Expr::value(query_bind_2.to_owned()))
								.expr(Expr::value(query_bind_3.to_owned()))
								.expr(Expr::value(query_bind_4.to_owned()))
								.expr(Expr::value(goal.clone()))
								.expr(Expr::value(query_bind_5.to_owned()))
								.expr(Expr::value(query_bind_6.to_owned()))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![crate::database::uuid_array(query_bind_7.to_owned())],
								))
								.expr(Expr::value(query_bind_8.to_owned()))
								.expr(Expr::value(query_bind_9.to_owned()))
								.expr(Expr::value(duty_id))
								.expr(Expr::value(started_by_duty))
								.expr(Expr::value(task_model))
								.expr(tenant)
								.to_owned(),
						)
						.on_conflict(
							reinhardt::query::OnConflict::columns([reinhardt::query::Alias::new(
								"creation_key",
							)])
							.do_nothing()
							.to_owned(),
						)
						.returning_all();
				},
			)
			.await?;
			row.as_ref()
				.map(crate::database::Record::decode)
				.transpose()?
		};
		let task = match task {
			Some(t) => {
				self.event(tx, Some(thread), "task.created", json!(t))
					.await?;
				t
			}
			None => {
				let t: Task = {
					let query_bind_1 = key;
					aidash_server::database::query_as(
						&reinhardt::query::Query::select()
							.expr(reinhardt::query::SimpleExpr::from(
								reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
							))
							.from(reinhardt::query::Alias::new("tasks"))
							.and_where(SimpleExpr::CustomWithExpr(
								"(creation_key = ?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.fetch_one(&mut **tx)
					.await?
				};
				if t.thread_id != thread
					|| t.title != input.title
					|| t.description != input.description
					|| t.requirements != input.requirements
					|| t.dependencies != input.dependencies
					|| t.parent_id != input.parent_id
					|| t.task_model != input.task_model
					|| t.started_by_duty != started_by_duty
					|| t.created_by != creator
				{
					return Err(Error::Conflict(
						"idempotency key reused for a different task".into(),
					));
				}
				t
			}
		};
		Ok(task)
	}
	pub async fn claim(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		owner: &str,
		agent: &Entry,
	) -> Result<Task> {
		let task = self.task(outside, scope, id).await?;
		let store = self.clone();
		let scope = scope.clone();
		let owner = owner.to_owned();
		let agent = agent.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let (claimed, finalization) = store
							.claim_in(tx, &task, revision, &owner, &agent, None)
							.await?;
						crate::semantic::repositories::bindings::claimed(
							&store,
							&mut crate::semantic::service::Lease::BorrowedWithoutSubject(tx),
							task.id,
							&agent,
						)
						.await?;
						store.finish_claim_in(tx, &claimed, finalization).await?;
						Ok(claimed)
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// The Node of a Thread, read in the caller's transaction.
	pub(crate) async fn thread_node_in(
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
	) -> Result<aidash_domain::nodes::NodeName> {
		let name: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		Ok(aidash_domain::nodes::NodeName::parse(&name)?)
	}
	async fn thread_node_and_tenant_in(
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
	) -> Result<(aidash_domain::nodes::NodeName, String)> {
		let sql = Query::select()
			.columns([Alias::new("node"), Alias::new("tenant")])
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder);
		let (name, tenant): (String, String) = crate::database::native::query_as(&sql)
			.columns(&["node", "tenant"])
			.fetch_one(&mut **tx)
			.await?;
		Ok((aidash_domain::nodes::NodeName::parse(&name)?, tenant))
	}
	async fn publish_claimed_task(
		tx: &mut crate::database::native::Transaction,
		claimed: &Task,
		run_id: Uuid,
	) -> Result<()> {
		use crate::apps::identity::services::run_inputs;
		use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};
		let producer: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(claimed.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		let work_queue_item: Option<Uuid> = crate::database::native::query_scalar::<Option<Uuid>>(
			&Query::select()
				.column(Alias::new("work_queue_item_task_id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(claimed.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.flatten();
		let subnode_handoff_id: Option<Uuid> = if let Some(giver) = producer {
			crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("thread_id").eq(Expr::value(claimed.thread_id)))
					.and_where(Expr::col("creator_run_id").eq(Expr::value(giver)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?
		} else {
			None
		};
		let (audience, subnode_handoff) = match subnode_handoff_id {
			Some(subnode_id) => (
				match work_queue_item {
					Some(item) => Audience::Item(item),
					None => Audience::Subnode(subnode_id),
				},
				true,
			),
			None => (Audience::Run(run_id), false),
		};
		run_inputs::publish(
			&mut **tx,
			claimed.thread_id,
			&Publication {
				content: Content::new(ContentKind::Task, claimed.id),
				producer,
				audience,
				subnode_handoff,
			},
		)
		.await?;
		let audiences = run_inputs::audiences_of(&mut **tx, run_id).await?;
		run_inputs::admit(&mut **tx, run_id, &audiences).await?;
		Ok(())
	}

	pub(crate) async fn claim_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: &Task,
		revision: i64,
		owner: &str,
		agent: &Entry,
		admitted: Option<&aidash_domain::registry::bindings::BindingSnapshot>,
	) -> Result<(Task, Option<ClaimFinalization>)> {
		let id = task.id;
		// Resolve Registry bindings (1300) and Tenant embedding definitions
		// before locking Tasks (1690) when no admitted snapshot is supplied (ADR 0256).
		// Every pin of a local Run needs the Tenant (160) and the Provider
		// Credential key (390) too, whichever way its snapshot was resolved.
		use crate::apps::identity::repositories::provider_credentials;
		let mut admitted_embedding = None;
		let pre_snapshot = if let Ok((node, tenant)) =
			Self::thread_node_and_tenant_in(tx, task.thread_id).await
			&& owner == qualified_agent(&self.deployment.node(node), &agent.id, &agent.version)
		{
			provider_credentials::prelock_admission(
				&mut **tx,
				&tenant,
				self.provider_credentials.is_some(),
			)
			.await?;
			let embedding_refs =
				provider_credentials::tenant_embedding_refs(&mut **tx, &tenant).await?;
			if admitted.is_some() {
				let providers =
					provider_credentials::embedding_providers(&mut **tx, &tenant, &embedding_refs)
						.await?;
				admitted_embedding = Some((embedding_refs, providers));
				None
			} else {
				Some((
					task.task_model.clone(),
					embedding_refs.clone(),
					crate::apps::registry::repositories::bindings::snapshot_mode_with_embeddings(
						tx,
						self.deployment.as_str(),
						agent,
						false,
						true,
						self.provider_credentials.is_some(),
						task.task_model.as_ref(),
						&embedding_refs,
					)
					.await,
				))
			}
		} else {
			None
		};
		let locked = finalization::task(tx, id).await?;
		if locked.thread_id != task.thread_id
			|| locked.revision != revision
			|| locked.status != TaskStatus::Open
		{
			return Err(Error::Conflict(
				"task already claimed, revision changed, or dependencies are incomplete".into(),
			));
		}
		super::node_cancellations::require_task_open(&mut **tx, id).await?;
		let task = &locked;
		let mut requirements: Search =
			aidash_domain::deliverable::search_requirements(&task.requirements)?;
		requirements.kind = Some("agent".into());
		if !requirements.matches(agent) {
			return Err(Error::Invalid(
				"agent does not satisfy task requirements".into(),
			));
		}
		let claimed_row = crate::database::lock_order::execute_update_returning_optional(tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			|update| {
				update
					.value_expr(Alias::new("status"), Expr::cust("'CLAIMED'")).value_expr(Alias::new("owner"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(owner.to_owned()).into()],
						),
					).value_expr(Alias::new("revision"), Expr::cust("revision + 1")).and_where(SimpleExpr::CustomWithExpr("(id = ? AND revision = ? AND status = 'OPEN' AND NOT EXISTS(SELECT 1 FROM delegations AS d WHERE d.task_id = tasks.id AND d.node_id || '/agents/' || d.agent_id || '@' || d.agent_version <> ?) AND NOT EXISTS(SELECT 1 FROM tasks AS d WHERE d.id = ANY(tasks.dependencies) AND d.status <> 'COMPLETED'))".to_owned(), vec![Expr::value(id).into(), Expr::value(revision).into(), Expr::value(owner.to_owned()).into(),
						],
					)).returning_all();
			},
		).await? .ok_or_else(|| {
			Error::Conflict("task already claimed, revision changed, or dependencies are incomplete".into())})?;
		let claimed: Task = crate::database::Record::decode(&claimed_row)?;
		let node = Self::thread_node_in(tx, claimed.thread_id).await?;
		let node_name = node.as_str().to_owned();
		let address = self.deployment.node(node);
		let finalization = if owner == qualified_agent(&address, &agent.id, &agent.version) {
			let (snapshot, preloaded_embedding) = if let Some(snapshot) = admitted {
				(snapshot.clone(), admitted_embedding)
			} else if let Some((resolved_model, embedding_refs, snapshot)) = pre_snapshot {
				if resolved_model != claimed.task_model {
					return Err(Error::Conflict(
						"task already claimed, revision changed, or dependencies are incomplete"
							.into(),
					));
				}
				let (snapshot, embedding_providers) = snapshot?;
				(snapshot, Some((embedding_refs, embedding_providers)))
			} else {
				return Err(Error::Conflict(
					"task already claimed, revision changed, or dependencies are incomplete".into(),
				));
			};
			let config = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
			config.run_model(&agent.id, &agent.version)?;
			self.require_run_projection(&snapshot)?;
			let tenant: String = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("tenant"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(claimed.thread_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **tx)
			.await?;
			aidash_application::usage::require(
				self.admission.as_ref(),
				&tenant,
				aidash_application::usage::Work::Run,
			)
			.await?;
			// The Tenant and Node Instructions of the Node that executes are pinned
			// with the claim, so later edits never change this Run (#1010).
			let mut standing =
				crate::apps::identity::repositories::standing_instructions::standing(
					&mut **tx, &tenant, &node_name,
				)
				.await?;
			// A Task a Duty started works under the Duty's mission and
			// procedure, pinned the same way (#1011).
			if let Some(duty) =
				crate::apps::workspaces::repositories::duties::brief_of_task(&mut **tx, &tenant, id)
					.await?
			{
				standing.duty = duty;
			}
			use aidash_domain::role_prompts::{Pinned, Position, Requester};
			// The Duty's own Task carries `started_by_duty`; a Task the
			// Conductor creates in the same Thread may not, so fall back to the
			// Thread's root Task before pinning a direct requester (#1357).
			let duty_origin = if claimed.started_by_duty.is_some() {
				true
			} else {
				// A handoff opens a nested Thread, so walk the Thread ancestry
				// (`card_thread_id`) to the Duty's root Task.
				let mut thread = Some(claimed.thread_id);
				let mut seen = std::collections::BTreeSet::new();
				let mut found = false;
				while let Some(current) = thread.filter(|current| seen.insert(*current)) {
					let duty_root = Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("tasks"))
						.and_where(
							Expr::col((Alias::new("tasks"), Alias::new("thread_id")))
								.equals((Alias::new("threads"), Alias::new("id"))),
						)
						.and_where(Expr::col("parent_id").is_null())
						.and_where(Expr::col("started_by_duty").is_not_null())
						.to_owned();
					let sql = Query::select()
						.column(Alias::new("card_thread_id"))
						.expr_as(Expr::exists(duty_root), Alias::new("duty_root"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(current)))
						.to_string(PostgresQueryBuilder);
					let Some((parent, duty_root)): Option<(Option<Uuid>, bool)> =
						crate::database::native::query_as(&sql)
							.columns(&["card_thread_id", "duty_root"])
							.fetch_optional(&mut **tx)
							.await?
					else {
						break;
					};
					if duty_root {
						found = true;
						break;
					}
					thread = parent;
				}
				found
			};
			let requester = if duty_origin {
				Requester::Duty
			} else if agent.id == aidash_domain::tool::conductor::ID {
				Requester::PersonThroughConductor
			} else {
				Requester::PersonDirect
			};
			// The Conductor parks a participant with its seat pinned. The claim
			// must keep that prompt instead of replacing it with the agent's
			// standing position (#1357).
			let sql = Query::select()
				.expr(pinned_role_prompt())
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").eq(Expr::value(id)))
				.and_where(pinned_role_prompt().is_not_null())
				.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder);
			let parked_role_prompt =
				crate::database::native::query_scalar::<serde_json::Value>(&sql)
					.scalar_optional(&mut **tx)
					.await?
					.and_then(|value| serde_json::from_value::<Pinned>(value).ok());
			let role_prompt = parked_role_prompt.or_else(|| {
				self.role_prompts
					.load(std::sync::atomic::Ordering::Relaxed)
					.then(|| Pinned::new(requester, Position::for_agent(&agent.id)))
			});
			let mut context = crate::context::Context::admitted(snapshot, standing);
			self.pin_native_cache(&mut context);
			context.role_prompt = role_prompt;
			context.share_intended =
				aidash_domain::memory::l0::task_requests_share_intended(&claimed.requirements);
			// Persist the local execution with the claim; no crash can strand a
			// claimed task between the control API and its worker queue.
			// Lock existing runs before run_inboxes so tasks -> task_executions
			// -> run_inbox_heads stays strictly increasing (ADR 0256).
			let new_run_id = Uuid::new_v4();
			let address_str = address.to_string();
			let context_json = serde_json::to_value(&context)?;
			// A Topology claims a Task it just created with the Subnode held.
			crate::database::lock_order::execute_checked_child_insert_for(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				crate::database::lock_order::LockKey::Uuid(new_run_id),
				(
					crate::database::lock_order::LockResource::Tasks,
					crate::database::lock_order::LockKey::Uuid(id),
				),
				|insert| {
					insert
						.columns([
							Alias::new("id"),
							Alias::new("task_id"),
							Alias::new("thread_id"),
							Alias::new("home_node"),
							Alias::new("node"),
							Alias::new("agent_id"),
							Alias::new("agent_version"),
							Alias::new("context"),
							Alias::new("tenant"),
						])
						.from_subquery(
							Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(new_run_id).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(id).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(claimed.thread_id).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(address_str.clone()).into()],
								))
								.expr(Expr::value(address.node.as_str().to_owned()))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(agent.id.clone()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(agent.version.clone()).into()],
								))
								.expr(Expr::value(context_json))
								.expr(crate::database::scope::tenant_of(
									"threads",
									"id",
									claimed.thread_id,
								))
								.to_owned(),
						)
						.on_conflict(
							OnConflict::columns([Alias::new("home_node"), Alias::new("task_id")])
								.do_nothing()
								.to_owned(),
						);
				},
			)
			.await?;
			let existing_id: Uuid = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("home_node").eq(Expr::value(address_str.clone())))
					.and_where(Expr::col("task_id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **tx)
			.await?;
			let mut exec_query = Query::select();
			exec_query
				.columns([
					Alias::new("id"),
					Alias::new("agent_id"),
					Alias::new("agent_version"),
				])
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(existing_id)))
				.and_where(Expr::col("home_node").eq(Expr::value(address_str)))
				.and_where(Expr::col("task_id").eq(Expr::value(id)));
			let exec_row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(existing_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				exec_query,
			)
			.await?;
			let executor: (String, String) = (
				exec_row.try_get("agent_id")?,
				exec_row.try_get("agent_version")?,
			);
			if executor != (agent.id.clone(), agent.version.clone()) {
				return Err(Error::Conflict(
					"task has a queued run for a different agent".into(),
				));
			}
			let run_id: Uuid = exec_row.try_get("id")?;
			// Only a subject's own admission passes its Binding snapshot.
			if admitted.is_some() {
				crate::apps::identity::repositories::subnodes::hold_admission(
					tx,
					&tenant,
					&claimed,
					&aidash_domain::registry::EntityRef::from(agent),
				)
				.await?;
			}
			Self::publish_claimed_task(tx, &claimed, run_id).await?;
			Some(ClaimFinalization {
				run_id,
				binding_snapshot: context
					.binding_snapshot
					.as_deref()
					.expect("admitted Binding snapshot")
					.clone(),
				// Only a subject's own admission passes its Binding snapshot;
				// its grant pins the Plan Connection next (ADR 0007).
				plan_admission: if admitted.is_some() {
					crate::apps::identity::repositories::provider_credentials::PlanAdmission::Deferred
				} else {
					crate::apps::identity::repositories::provider_credentials::PlanAdmission::Refused
				},
				preloaded_embedding,
			})
		} else {
			None
		};
		Ok((claimed, finalization))
	}
	/// Runs the high-rank tail of claiming after `bindings::claimed` finishes
	/// memory admission (2650..2730): `admit_thread` (`SemanticIndexes` 2740),
	/// `run_inboxes` (`RunInboxHeads` 3500), and the `task.claimed` event (3510).
	pub(crate) async fn finish_claim_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		claimed: &Task,
		finalization: Option<ClaimFinalization>,
	) -> Result<()> {
		if let Some(finalization) = finalization {
			crate::apps::identity::repositories::provider_credentials::admit_thread_with_preloaded(
				&mut **tx,
				finalization.run_id,
				claimed.thread_id,
				&finalization.binding_snapshot,
				self.provider_credentials.is_some(),
				self.data_protection_floor,
				&self.keyless,
				finalization.plan_admission,
				finalization.preloaded_embedding.as_ref(),
			)
			.await?;
			finalization::run_inboxes(tx, claimed.id).await?;
		}
		self.event(tx, Some(claimed.thread_id), "task.claimed", json!(claimed))
			.await?;
		Ok(())
	}

	/// Claim a Task directly for a `kind = "external_agent"` seat without an
	/// internal `BindingSnapshot` or Aidash model (ADR 0252 §1).
	pub(crate) async fn claim_external_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: &Task,
		revision: i64,
		owner: &str,
		entry: &Entry,
		seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
	) -> Result<Task> {
		let id = task.id;
		let locked = finalization::task(tx, id).await?;
		if locked.thread_id != task.thread_id
			|| locked.revision != revision
			|| locked.status != TaskStatus::Open
		{
			return Err(Error::Conflict(
				"task already claimed, revision changed, or dependencies are incomplete".into(),
			));
		}
		super::node_cancellations::require_task_open(&mut **tx, id).await?;
		let task = &locked;
		let mut requirements: Search =
			aidash_domain::deliverable::search_requirements(&task.requirements)?;
		requirements.kind = Some("external_agent".into());
		if !requirements.matches(entry) {
			return Err(Error::Invalid(
				"external_agent does not satisfy task requirements".into(),
			));
		}
		// Another delegation, or a dependency that has not completed, refuses the claim.
		let delegated_elsewhere = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("delegations"))
			.and_where(Expr::col("task_id").eq(Expr::value(id)))
			.and_where(
				Expr::col("agent_id")
					.ne(Expr::value(entry.id.clone()))
					.or(Expr::col("agent_version").ne(Expr::value(entry.version.clone()))),
			)
			.to_owned();
		let incomplete_dependency = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("task_dependencies"))
			.inner_join(
				Alias::new("tasks"),
				Expr::col((Alias::new("tasks"), Alias::new("id")))
					.equals((Alias::new("task_dependencies"), Alias::new("dependency_id"))),
			)
			.and_where(
				Expr::col((Alias::new("task_dependencies"), Alias::new("task_id")))
					.eq(Expr::value(id)),
			)
			.and_where(
				Expr::col((Alias::new("tasks"), Alias::new("status")))
					.ne(Expr::value(TaskStatus::Completed.as_str())),
			)
			.to_owned();
		let claimed_row = crate::database::lock_order::execute_update_returning_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			|update| {
				update
					.value(Alias::new("status"), TaskStatus::Claimed.as_str())
					.value(Alias::new("owner"), owner)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("revision").eq(Expr::value(revision)))
					.and_where(Expr::col("status").eq(Expr::value(TaskStatus::Open.as_str())))
					.and_where(Expr::not_exists(delegated_elsewhere))
					.and_where(Expr::not_exists(incomplete_dependency))
					.returning_all();
			},
		)
		.await?
		.ok_or_else(|| {
			Error::Conflict(
				"task already claimed, revision changed, or dependencies are incomplete".into(),
			)
		})?;
		let claimed: Task = crate::database::Record::decode(&claimed_row)?;
		let node = Self::thread_node_in(tx, claimed.thread_id).await?;
		let node_name = node.as_str().to_owned();
		let address = self.deployment.node(node);
		let tenant: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(claimed.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		aidash_application::usage::require(
			self.admission.as_ref(),
			&tenant,
			aidash_application::usage::Work::Run,
		)
		.await?;
		let mut standing = crate::apps::identity::repositories::standing_instructions::standing(
			&mut **tx, &tenant, &node_name,
		)
		.await?;
		if let Some(duty) =
			crate::apps::workspaces::repositories::duties::brief_of_task(&mut **tx, &tenant, id)
				.await?
		{
			standing.duty = duty;
		}
		let sql = Query::select()
			.expr(pinned_role_prompt())
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(id)))
			.and_where(pinned_role_prompt().is_not_null())
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder);
		let parked_role_prompt = crate::database::native::query_scalar::<serde_json::Value>(&sql)
			.scalar_optional(&mut **tx)
			.await?
			.and_then(|value| {
				serde_json::from_value::<aidash_domain::role_prompts::Pinned>(value).ok()
			});
		let mut context = crate::context::Context::admitted_external_agent(seat.clone(), standing);
		context.role_prompt = parked_role_prompt;
		let run_uuid = Uuid::new_v4();
		let context = serde_json::to_value(&context)?;
		// A Topology claims a Task it just created with the Subnode held.
		crate::database::lock_order::execute_checked_child_insert_for(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(run_uuid),
			(
				crate::database::lock_order::LockResource::Tasks,
				crate::database::lock_order::LockKey::Uuid(id),
			),
			|insert| {
				insert
					.columns([
						Alias::new("id"),
						Alias::new("task_id"),
						Alias::new("thread_id"),
						Alias::new("home_node"),
						Alias::new("node"),
						Alias::new("agent_id"),
						Alias::new("agent_version"),
						Alias::new("context"),
						Alias::new("tenant"),
					])
					.from_subquery(
						Query::select()
							.expr(Expr::value(run_uuid))
							.expr(Expr::value(id))
							.expr(Expr::value(claimed.thread_id))
							.expr(Expr::value(address.to_string()))
							.expr(Expr::value(address.node.as_str().to_owned()))
							.expr(Expr::value(entry.id.clone()))
							.expr(Expr::value(entry.version.clone()))
							.expr(Expr::value(context))
							.expr(crate::database::scope::tenant_of(
								"threads",
								"id",
								claimed.thread_id,
							))
							.to_owned(),
					)
					.on_conflict(
						OnConflict::columns([Alias::new("home_node"), Alias::new("task_id")])
							.do_nothing()
							.to_owned(),
					);
			},
		)
		.await?;
		let run_id: Uuid = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("home_node").eq(Expr::value(address.to_string())))
				.and_where(Expr::col("task_id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		crate::apps::identity::repositories::subnodes::hold_admission(
			tx,
			&tenant,
			&claimed,
			&aidash_domain::registry::EntityRef::from(entry),
		)
		.await?;
		Self::publish_claimed_task(tx, &claimed, run_id).await?;
		// Inbox heads rank above every row this claim locked before (ADR 0256).
		finalization::run_inboxes(tx, claimed.id).await?;
		self.event(tx, Some(claimed.thread_id), "task.claimed", json!(claimed))
			.await?;
		Ok(claimed)
	}
	pub async fn transition(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
	) -> Result<Task> {
		let store = self.clone();
		let scope = scope.clone();
		let owner = owner.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store
							.transition_in(tx, id, revision, &owner, next, &Ending::default())
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub(crate) async fn transition_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
		ending: &Ending<'_>,
	) -> Result<Task> {
		let task = self
			.transition_item_task_in(&mut **tx, id, revision, owner, next, ending)
			.await?;
		crate::authorization::execution::conductor::work_queues::settle_in_tx(
			self, tx, &task, None,
		)
		.await?;
		self.propagate_item_terminal(tx, &task).await?;
		Ok(task)
	}

	// Worker cleanup and remote reconciliation can write a terminal status
	// without publishing a Completion. Record that transition in the same
	// transaction so the evaluator can recover the affected Participant.
	async fn propagate_item_terminal(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: &Task,
	) -> Result<()> {
		use crate::authorization::execution::conductor::work_queues;
		if !matches!(task.status, TaskStatus::Cancelled | TaskStatus::Failed)
			|| super::work_queue_signals::queue_item_root(tx, task.id)
				.await?
				.is_none()
		{
			return Ok(());
		}
		if task.status == TaskStatus::Failed {
			// FailureDelivery has no model answer. Only the failure classification
			// is used here, never publish an answer or copy private Run diagnostics.
			let mut failure = aidash_domain::deliverable::Completion::new(
				task.id,
				"failure-delivery",
				String::new(),
				None,
			);
			failure.harness_failure =
				Some("Participant Run failed before publishing a result.".into());
			work_queues::settle_in_tx(self, tx, task, Some(&failure)).await?;
		} else {
			work_queues::on_task_cancelled_in_tx(
				self,
				tx,
				task.thread_id,
				task.id,
				"Task cancelled",
			)
			.await?;
		}
		Ok(())
	}

	/// The queue controller already owns the Card state when it transitions
	/// siblings. Calling back into that controller would reload stale state.
	/// `ending` says why, for a `next` that ends the Task.
	pub(crate) async fn transition_item_task_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
		ending: &Ending<'_>,
	) -> Result<Task> {
		let task = finalization::task(tx, id).await?;
		let terminate_unclaimed = matches!(next, TaskStatus::Cancelled | TaskStatus::Failed)
			&& task.status == crate::domain::TaskStatus::Open
			&& task.owner.is_none();
		if task.owner.as_deref() != Some(owner) && !terminate_unclaimed {
			return Err(Error::Unauthorized);
		}
		let before = task.status;
		let after = next;
		if after == TaskStatus::Completed {
			return Err(Error::Invalid(
				"use completion with an idempotency key".into(),
			));
		}
		if task.status == next {
			return Ok(task);
		}
		if !before.can_transition(&after) {
			return Err(Error::Conflict(format!(
				"invalid task transition {} -> {next}",
				task.status
			)));
		}
		if after.is_terminal() || before == TaskStatus::Failed {
			finalization::terminal(tx, &task).await?;
		} else if after == TaskStatus::Blocked {
			finalization::wakes(tx, id).await?;
		}
		let mut update = Query::update();
		update
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(Expr::value(revision)));
		// The row is locked, so it still is what `task` says. A Task nobody
		// claimed ends in the name of whoever ends it.
		if after == TaskStatus::Open {
			update.value_expr(Alias::new("owner"), Expr::value(None::<String>));
		} else {
			update.value_expr(Alias::new("owner"), Expr::value(owner));
		}
		let t = if after.is_terminal() {
			let attempt = terminal_port::attempt_in(&mut *tx, &task, None).await?;
			terminal_port::end_task_in(&mut *tx, &task, attempt, after, ending, &mut update).await?
		} else {
			update.value_expr(Alias::new("status"), Expr::value(after.as_str()));
			crate::database::lock_order::execute_built_row_update(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				id,
				&mut update,
			)
			.await?
		}
		.ok_or_else(|| Error::Conflict("task revision changed".into()))?;
		if after.is_terminal() || before == TaskStatus::Failed {
			super::task_pods::stint::park_pending(tx, &t).await?;
		}
		self.event_in_executor(tx, Some(t.thread_id), "task.updated", json!(t))
			.await?;
		Ok(t)
	}
	/// Consume this remote run's admitted-message fences and perform an explicit
	/// cancellation or failure while holding the same authoritative task lock.
	#[allow(clippy::too_many_arguments)] // The scope joins the task, Run and fence arguments.
	pub async fn transition_remote_run_message_terminal(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
		run_id: Uuid,
		keys: &[String],
	) -> Result<Task> {
		self.transition_remote_run_message_terminal_in(
			scope,
			id,
			revision,
			owner,
			next,
			run_id,
			TerminalRunMessageInputs::Keys(keys),
		)
		.await
	}
	#[allow(clippy::too_many_arguments)] // The scope joins the task, Run and fence arguments.
	async fn transition_remote_run_message_terminal_in(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
		run_id: Uuid,
		inputs: TerminalRunMessageInputs<'_>,
	) -> Result<Task> {
		enum OwnedTerminalInputs {
			Keys(Vec<String>),
			Through(i64),
		}
		let inputs = match inputs {
			TerminalRunMessageInputs::Keys(keys) => OwnedTerminalInputs::Keys(keys.to_vec()),
			TerminalRunMessageInputs::Through(through) => OwnedTerminalInputs::Through(through),
		};
		let store = self.clone();
		let scope = scope.clone();
		let owner = owner.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let inputs = match &inputs {
							OwnedTerminalInputs::Keys(keys) => TerminalRunMessageInputs::Keys(keys),
							OwnedTerminalInputs::Through(through) => {
								TerminalRunMessageInputs::Through(*through)
							}
						};
						store
							.transition_remote_terminal_in(
								tx,
								id,
								revision,
								&owner,
								next,
								run_id,
								inputs,
								&Ending::default(),
							)
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	/// Explicit Deployment Administrator abandonment preserves the failed outcome and reason
	/// while allowing the parent to finish using the remaining results.
	pub async fn abandon_task(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		revision: i64,
		reason: &str,
	) -> Result<Task> {
		let store = self.clone();
		let scope = scope.clone();
		let reason = reason.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store
							.abandon_task_in(tx, id, revision, &reason, "human")
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub(crate) async fn abandon_task_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		revision: i64,
		reason: &str,
		actor: &str,
	) -> Result<Task> {
		nonempty(reason, "abandonment reason")?;
		let task = finalization::task(tx, id).await?;
		let unassigned =
			task.status == crate::domain::TaskStatus::Open && !self.started_in(tx, id).await?;
		if task.revision != revision
			|| !(unassigned
				|| matches!(
					task.status,
					crate::domain::TaskStatus::Failed
						| crate::domain::TaskStatus::Blocked
						| crate::domain::TaskStatus::Cancelled
				)) {
			return Err(Error::Conflict(
				"only a failed, blocked or cancelled task, or an open task nobody has started, at the current revision can be abandoned"
					.into(),
			));
		}
		self.abandon_locked_in(tx, &task, reason, actor, None).await
	}
	/// Abandon a Task whose row this transaction has locked and whose state
	/// the caller has already judged abandonable.
	async fn abandon_locked_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: &Task,
		reason: &str,
		actor: &str,
		parent: Option<&Attempt>,
	) -> Result<Task> {
		let id = task.id;
		let active_children =
			crate::apps::workspaces::models::Task::unfinished_children(&mut **tx, id).await?;
		if active_children {
			return Err(Error::Conflict(
				"resolve or abandon this task's children first".into(),
			));
		}
		finalization::terminal(tx, task).await?;
		let updated = terminal_port::abandon_in(tx.as_mut(), task, reason, parent).await?;
		super::task_pods::stint::park_pending(tx, &updated).await?;
		self.event(
			tx,
			Some(task.thread_id),
			"task.abandoned",
			json!({"task":updated,"previous_status":task.status,"reason":reason,"actor":actor,"abandoned_by_run_id":parent.and_then(Attempt::run)}),
		)
		.await?;
		Ok(updated)
	}
	/// Whether anybody has the Task: a Run under way, another Node that took
	/// it, or a generated specialist on its way. Read under the Task's row
	/// lock, so a concurrent handover has either committed or waits.
	async fn started_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
	) -> Result<bool> {
		let started: bool = crate::database::native::query_scalar(
			&Query::select()
				.expr(crate::apps::workspaces::models::child_flags::started())
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		Ok(started)
	}
	/// Abandon the listed children of `parent` that are still Unassigned
	/// Tasks created by a Run of it. One that has since been handed over, or
	/// is no longer open, is left alone: that is not an error here, because
	/// completing the parent then fails on the unresolved child and rolls the
	/// whole transaction back.
	pub(crate) async fn abandon_unassigned_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		parent: Uuid,
		ids: &[Uuid],
		actor: &str,
		parent_attempt: &Attempt,
	) -> Result<Vec<Uuid>> {
		// A fixed order keeps two transactions from locking in opposite ones.
		let mut ids = ids.to_vec();
		ids.sort();
		ids.dedup();
		let mut abandoned = Vec::new();
		for id in ids {
			let child = match finalization::task(tx, id).await {
				Ok(task) => task,
				Err(Error::NotFound(_)) => continue,
				Err(error) => return Err(error),
			};
			if child.parent_id != Some(parent) || child.status != crate::domain::TaskStatus::Open {
				continue;
			}
			let eligible: bool = crate::database::native::query_scalar(
				&Query::select()
					.expr(
						crate::apps::workspaces::models::child_flags::started()
							.not()
							.and(crate::apps::workspaces::models::child_flags::abandonable(
								parent,
							)),
					)
					.from(Alias::new("tasks"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **tx)
			.await?;
			if !eligible {
				continue;
			}
			self.abandon_locked_in(
				tx,
				&child,
				aidash_domain::unassigned::ABANDON_REASON,
				actor,
				Some(parent_attempt),
			)
			.await?;
			abandoned.push(id);
		}
		Ok(abandoned)
	}
	/// Abandon Unassigned children of a running parent without completing it.
	pub async fn abandon_unassigned(
		&self,
		scope: &TenancyScope,
		parent: Uuid,
		owner: &str,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		self.abandon_unassigned_as(scope, parent, owner, None, ids)
			.await
	}
	/// Abandon Unassigned children on behalf of an explicit parent Run (#1952).
	pub async fn abandon_unassigned_for_run(
		&self,
		scope: &TenancyScope,
		parent: Uuid,
		owner: &str,
		run_id: Uuid,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		self.abandon_unassigned_as(scope, parent, owner, Some(run_id), ids)
			.await
	}
	async fn abandon_unassigned_as(
		&self,
		scope: &TenancyScope,
		parent: Uuid,
		owner: &str,
		run_id: Option<Uuid>,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		let store = self.clone();
		let scope = scope.clone();
		let owner = owner.to_owned();
		let ids = ids.to_vec();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store
							.abandon_unassigned_for_in(tx, parent, &owner, run_id, &ids)
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub(crate) async fn abandon_unassigned_for_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		parent: Uuid,
		owner: &str,
		abandoned_by_run: Option<Uuid>,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		let task = finalization::task(tx, parent).await?;
		if task.owner.as_deref() != Some(owner) {
			return Err(Error::Unauthorized);
		}
		if task.status != crate::domain::TaskStatus::Running {
			return Err(Error::Conflict(
				"only a running task can abandon its unassigned children".into(),
			));
		}
		let attempt = terminal_port::attempt_in(tx.as_mut(), &task, abandoned_by_run).await?;
		self.abandon_unassigned_in(tx, parent, ids, owner, &attempt)
			.await
	}
	/// Complete a Task and abandon the listed Unassigned children in the same
	/// transaction (#772).
	pub async fn complete_abandoning(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<Task> {
		self.complete_from_run(
			scope,
			id,
			owner,
			key,
			completion,
			Publication::default(),
			None,
			abandon,
		)
		.await
		.map(|(task, _)| task)
	}
	pub async fn complete(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
	) -> Result<Task> {
		self.complete_from_run(
			scope,
			id,
			owner,
			key,
			completion,
			Publication::default(),
			None,
			&[],
		)
		.await
		.map(|(task, _)| task)
	}
	#[allow(clippy::too_many_arguments)] // The tenancy scope joins existing parameters.
	pub(crate) async fn complete_from_run(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		publication: Publication,
		remote_run_fence: Option<(Uuid, i64)>,
		abandon: &[Uuid],
	) -> Result<(Task, aidash_domain::deliverable::Completion)> {
		let store = self.clone();
		let owned = scope.clone();
		let owner = owner.to_owned();
		let key = key.to_owned();
		let completion = completion.clone();
		let abandon = abandon.to_vec();
		let (task, mut completion) =
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					crate::apps::execution::models::subnode_journal::batch::transaction_with!(
						outside,
						&store.pool,
						&owned,
						async |tx| {
							store
								.complete_in(
									tx,
									id,
									&owner,
									&key,
									&completion,
									publication,
									remote_run_fence,
									&abandon,
								)
								.await
						},
					)
					.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
		if remote_run_fence.is_none() && !completion.failed() {
			// The Task is complete; what its Fold adds to the Completion
			// Message is returned when it can run at once.
			self.settle_fold(scope, &task, &mut completion).await;
		}
		Ok((task, completion))
	}
	/// Fold what `task` left right after its completion committed, and take
	/// what the Fold recorded on `completion`.
	async fn settle_fold(
		&self,
		scope: &TenancyScope,
		task: &Task,
		completion: &mut aidash_domain::deliverable::Completion,
	) {
		let settled =
			super::task_pods::fold::settle_completed(self, scope, task.id, completion.message_id)
				.await;
		if let Some(settled) = settled {
			*completion = settled;
		}
	}
	/// A worker's own completion of the Task its local Run works on. When
	/// the end must settle work its Card holds, the completion is left to
	/// the Card Writer and this returns [`Error::Settling`] with the Card;
	/// the worker no longer holds the Run (#1847, ADR 0222). Completions the
	/// server makes for others stay synchronous through `complete_from_run`.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn complete_from_worker(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		run: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		tracked: bool,
		abandon: &[Uuid],
		prepared: Option<std::sync::Arc<super::task_pods::fold::gate::Prepared>>,
	) -> std::result::Result<(Task, aidash_domain::deliverable::Completion), Settling> {
		enum Ending {
			Ended(Box<(Task, aidash_domain::deliverable::Completion)>),
			Settling(Uuid),
		}
		let publication = Publication::by(run, tracked);
		let store = self.clone();
		let owned = scope.clone();
		let owner = owner.to_owned();
		let key = key.to_owned();
		let original = completion.clone();
		let abandon = abandon.to_vec();
		let ending = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let review_id = prepared.as_ref().and_then(|candidate| candidate.review);
				let checks = match review_id {
					Some(_) => {
						crate::apps::drives::jobs::review::preflight(outside, &store, &owned, run)
							.await?
					}
					None => None,
				};
				let result =
					crate::apps::execution::models::subnode_journal::batch::transaction_with!(
						outside,
						&store.pool,
						&owned,
						async |tx| {
							nonempty(&key, "idempotency key")?;
							let mut completion = original.clone();
							if let Some(review) = review_id {
								tx.origins = checks.clone();
								let published =
									Box::pin(crate::apps::drives::jobs::review::publish(
										tx, &store, run, review,
									))
									.await?;
								completion.deliverable.drive_versions.extend(published);
							}

							store
								.conductor_may_complete(tx, id, run, &completion)
								.await?;
							if let Some(candidate) = prepared.as_ref() {
								candidate.lock(tx).await?;
							} else if let Some(card) = super::settle::defer(
								tx,
								id,
								run,
								&owner,
								&key,
								&completion,
								publication,
								&abandon,
							)
							.await?
							{
								return Ok(Ending::Settling(card));
							}
							let mut ended = store
								.complete_in(
									tx,
									id,
									&owner,
									&key,
									&completion,
									publication,
									None,
									&abandon,
								)
								.await?;
							if let Some(candidate) = prepared.as_ref() {
								Box::pin(candidate.commit(&store, tx, &ended.0, &mut ended.1))
									.await?;
							}
							Ok(Ending::Ended(Box::new(ended)))
						},
					)
					.await;
				// A conflicting Drive rolls back all staged publications and Task settlement
				// before the saved review continuation is parked again.
				if let (Some(review), Err(Error::Conflict(detail))) = (review_id, &result)
					&& detail == crate::apps::drives::jobs::review::PUBLICATION_CHANGED
				{
					store
						.control_pool
						.scoped_with(outside, &owned, async |tx| {
							super::completion_reviews::repark(tx, review, true, detail).await
						})
						.await?;
					return Err(Error::TransactionPending);
				}
				result
			})
		})
		.await
		.map_err(|_| Settling::Failed(Error::Conflict("node is draining".into())))?
		.value
		.map_err(Settling::Failed)?;
		match ending {
			Ending::Ended(ended) => {
				let (task, mut completion) = *ended;
				if !completion.failed() {
					self.settle_fold(scope, &task, &mut completion).await;
				}
				Ok((task, completion))
			}
			Ending::Settling(card) => Err(Settling::Card(card)),
		}
	}
	/// The Card Writer's check of a Conductor's normal completion, in the
	/// transaction that commits it (ADR 0240 §6): an open Conductor Request,
	/// or Card work nobody else can move, refuses it. The Card's head is
	/// taken first and held to the commit, so a request opened meanwhile
	/// either lands before this check or waits for the completion and then
	/// finds the Conductor gone. A failed or `could_not` end is no normal
	/// completion and is never held.
	async fn conductor_may_complete(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: Uuid,
		run: Uuid,
		completion: &aidash_domain::deliverable::Completion,
	) -> Result<()> {
		if completion.failed()
			|| completion.outcome == Some(aidash_domain::goal::TaskOutcome::CouldNot)
		{
			return Ok(());
		}
		let conductor = InputRecord::read_run(&mut **tx, run).await?;
		if conductor.task_id != task {
			return Ok(());
		}
		match crate::authorization::execution::conductor::requests::conductor_wait(
			self,
			&mut **tx,
			&conductor,
			true,
			None,
			&[],
		)
		.await?
		{
			Some((denial, _)) => Err(Error::ConductorWaitDenied(denial)),
			None => Ok(()),
		}
	}
	// Preserve the existing fenced store contract while sharing the caller authority transaction.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn complete_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		publication: Publication,
		remote_run_fence: Option<(Uuid, i64)>,
		abandon: &[Uuid],
	) -> Result<(Task, aidash_domain::deliverable::Completion)> {
		crate::database::contention::operation(
			"complete",
			self.complete_unlabelled(
				tx,
				id,
				owner,
				key,
				completion,
				publication,
				remote_run_fence,
				abandon,
				None,
			),
		)
		.await
	}
	/// Complete a Task that another Node executed, up to the input `fence`
	/// names. `received` is what that Node froze about the attempt before it
	/// sent this; a peer before Federation v3 sends none.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn complete_remote_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		fence: (Uuid, i64),
		abandon: &[Uuid],
		received: Option<&SettlementRecord>,
	) -> Result<(Task, aidash_domain::deliverable::Completion)> {
		crate::database::contention::operation(
			"complete",
			self.complete_unlabelled(
				tx,
				id,
				owner,
				key,
				completion,
				Publication::default(),
				Some(fence),
				abandon,
				received,
			),
		)
		.await
	}
	#[allow(clippy::too_many_arguments)]
	async fn complete_unlabelled(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		owner: &str,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		publication: Publication,
		remote_run_fence: Option<(Uuid, i64)>,
		abandon: &[Uuid],
		received: Option<&SettlementRecord>,
	) -> Result<(Task, aidash_domain::deliverable::Completion)> {
		nonempty(key, "idempotency key")?;
		let card = if remote_run_fence.is_some() && !completion.failed() {
			settlement::lock_card_for_node_return(tx, id).await?
		} else {
			settlement::lock_card(tx, id).await?
		};
		let t = finalization::task(tx, id).await?;
		if t.owner.as_deref() != Some(owner) {
			return Err(Error::Unauthorized);
		}
		let existing: Option<crate::apps::workspaces::models::Message> = crate::database::query_as(
			&Query::select()
				.expr(Expr::col(reinhardt::query::ColumnRef::Asterisk))
				.from(Alias::new("messages"))
				.and_where(Expr::col("id").eq(Expr::value(completion.message_id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(t.thread_id)))
				.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?;
		if let Some(existing) = existing {
			let mut replay = existing.into_completion(t.id)?;
			if !replay.failed() && t.status == TaskStatus::Failed {
				// Legacy messages omitted the failure reason. Use the Task status
				// only when it belongs to this same completion attempt.
				let terminal_key: Option<String> = crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("completion_key"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").eq(Expr::value(t.id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?;
				if terminal_key.as_deref() == Some(key) {
					replay.harness_failure =
						Some(completion.harness_failure.clone().unwrap_or_else(|| {
							"The Harness recorded this completion as failed.".into()
						}));
				}
			}
			return Ok((t, replay));
		}
		finalization::terminal(tx, &t).await?;
		let mut completion = completion.clone();
		// Before anything reads it: the report is the Home's alone.
		completion.begin_report();
		// The completion's own failure is why the attempt ended. Work it left
		// without a holder is a consequence of that.
		let already_failed = completion.failed();
		let attempt = terminal_port::attempt_in(
			tx.as_mut(),
			&t,
			publication.run.or(remote_run_fence.map(|(run, _)| run)),
		)
		.await?;
		let mut adopted = None;
		let end = Box::pin(settlement::ended(
			self,
			tx,
			card,
			&t,
			publication.run,
			Some(&completion),
			None,
		))
		.await?;
		if let settlement::End::Orphaned(reason) = &end {
			if !completion.failed() {
				completion.harness_failure = Some(reason.clone());
				completion.outcome_reason = Some(reason.clone());
			} else if completion.outcome_reason.is_none() {
				completion.outcome_reason = Some(reason.clone());
			}
			completion.begin_report();
		}
		let impossible = completion.failed();
		if t.parent_id.is_none()
			&& !impossible
			&& completion.outcome != Some(aidash_domain::goal::TaskOutcome::CouldNot)
		{
			// The plan checks declared byproducts. Recipients already have their
			// Thread Attachments while Drive archives exchanges separately (ADR 0191).
			crate::authorization::execution::conductor::plan::require_finished(
				&mut **tx,
				t.thread_id,
				&completion,
			)
			.await?;
		}
		if let Some(outcome) = completion.outcome {
			aidash_domain::goal::OutcomeDeclaration {
				outcome,
				reason: completion.outcome_reason.clone(),
			}
			.validate()?;
		}
		if completion.outcome == Some(aidash_domain::goal::TaskOutcome::CouldNot) {
			if completion.verdict.is_some() {
				return Err(Error::Invalid(
					"A could_not completion cannot carry a verdict".into(),
				));
			}
		} else if let Some(goal) = &t.goal
			&& (matches!(end, settlement::End::Completion) || completion.verdict.is_some())
		{
			let detail =
				crate::apps::workspaces::repositories::goals::detail(&mut **tx, &t).await?;
			let run_id = publication.run.or(remote_run_fence.map(|fence| fence.0));
			let refused =
				|| Error::Conflict("Completion requires a current terminal Goal verdict".into());
			let record = detail
				.verdicts
				.last()
				.filter(|record| {
					Some(record.run_id) == run_id
						&& &record.goal == goal
						&& Some(&record.judgment) == completion.verdict.as_ref()
				})
				.ok_or_else(refused)?;
			// Adoption is what settles the attempt (ADR 0253 Section 1).
			adopted = Some(record.adopt(attempt.id().ok_or_else(refused)?, detail.revision())?);
		} else if completion.verdict.is_some() {
			return Err(Error::Conflict("Goal changed before completion".into()));
		}
		if t.parent_id.is_none() {
			crate::authorization::execution::conductor::plan::release_waits(&mut **tx, t.id)
				.await?;
		}
		if t.status != crate::domain::TaskStatus::Running {
			return Err(Error::Conflict("only a running task can complete".into()));
		}
		if !impossible {
			super::tools::script::completion::accept(self, &mut **tx, &t, &completion.text).await?;
		}
		// After the key replay above, so a replayed completion abandons nothing.
		// A child handed over since the Run looked is kept and then blocks the
		// completion below, which rolls these abandonments back with it.
		self.abandon_unassigned_in(tx, id, abandon, owner, &attempt)
			.await?;
		if let Some(attempt) = attempt.id() {
			let given_up: Vec<_> =
				super::settlement::abandoned_children_in(tx.as_mut(), id, attempt)
					.await?
					.into_iter()
					.map(|(id, title)| aidash_domain::unassigned::UnassignedTask {
						id,
						title,
						abandonable: true,
						handed_over: false,
					})
					.collect();
			completion
				.report
				.extend(aidash_domain::unassigned::abandoned_report(&given_up));
		}
		if TaskRecord::unfinished_children(tx.as_mut(), id).await? {
			// The worker can now distinguish this refused commit from a lost
			// reply, even if its Run Inputs omit the outstanding child.
			if publication.run.is_some() || remote_run_fence.is_some() {
				return Err(Error::UnresolvedChildren);
			}
			return Err(Error::Conflict("task has unresolved children".into()));
		}
		if let Some((run_id, through_seq)) = remote_run_fence {
			let unobserved: bool = {
				let query_bind_1 = id;
				let query_bind_2 = run_id;
				let query_bind_3 = through_seq;
				crate::database::native::query_scalar(&reinhardt::query::Query::select()
					.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM remote_run_message_fences WHERE task_id = ? AND NOT consumed AND (expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP) AND (run_id <> ? OR input_seq IS NULL OR input_seq > ?)))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into()]))
					.to_string(reinhardt::query::PostgresQueryBuilder))
			.scalar_one(&mut **tx)
			.await?
			};
			if unobserved {
				return Err(Error::TransactionPending);
			}
			// Keep these fences through every corrected output write. Consume them
			// atomically with terminal completion so an old worker cannot publish
			// between acknowledgement and task completion.
			{
				let query_bind_1 = id;
				let query_bind_2 = run_id;
				let query_bind_3 = through_seq;
				crate::database::native::query(
					&reinhardt::query::Query::update()
						.table(reinhardt::query::Alias::new("remote_run_message_fences"))
						.value_expr(
							reinhardt::query::Alias::new("consumed"),
							reinhardt::query::Expr::cust("TRUE"),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(task_id = ? AND run_id = ? AND NOT consumed AND input_seq <= ?)"
								.to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?
			};
		}
		let mut awaits_fold = false;
		if !impossible && remote_run_fence.is_none() {
			let fold =
				super::task_pods::fold::complete(self, tx, &t, completion.message_id).await?;
			// A Work Queue item settles and is released only after its own Task's
			// Fold, which may still conflict. The transaction that ends the Fold
			// does both.
			awaits_fold = fold.pending && super::task_pods::fold::settles_item(tx, t.id).await?;
			completion
				.report
				.extend(fold.failed_children.iter().cloned().map(|child| {
					aidash_domain::agent_result::CompletionNotice::Files(
						super::task_pods::fold::withheld_child(child),
					)
				}));
			if !fold.failed_children.is_empty() {
				completion.fold = Some(
					aidash_domain::scratch::fold::FoldResult::Published
						.with_children(&fold.failed_children),
				);
			}
		} else if impossible {
			super::task_pods::stint::park_pending(&mut **tx, &t).await?;
		}
		let audience = Self::resolve_task_audience(&mut **tx, t.id, t.thread_id).await?;
		crate::apps::workspaces::models::Message::publish_completion(
			&mut **tx,
			&t,
			owner,
			key,
			publication.run.map_or(Publisher::System, Publisher::Run),
			&completion,
			&self.capacity,
			audience,
		)
		.await?;
		self.record_output_in_to(
			tx,
			publication.tracked_run(),
			t.thread_id,
			"message",
			completion.message_id,
			audience,
		)
		.await?;
		let orphaned = match &end {
			settlement::End::Orphaned(reason) if !already_failed => Some(reason.as_str()),
			_ => None,
		};
		let ending = Ending {
			evidence: aidash_domain::settlement::AttemptEvidence {
				completion: Some(&completion),
				adopted,
				orphaned,
				fold_conflict: !impossible
					&& crate::authorization::execution::conductor::work_queues::fold_conflict(
						&completion,
					)
					.is_some(),
				..Default::default()
			},
			received,
			abandoned_now: abandon,
			message: Some(completion.message_id),
			awaits_fold,
			..Default::default()
		};
		let mut update = Query::update();
		update
			.value_expr(
				Alias::new("outcome"),
				Expr::value(completion.outcome.map(|outcome| outcome.as_str())),
			)
			.value_expr(
				Alias::new("outcome_reason"),
				Expr::value(completion.outcome_reason.clone()),
			)
			.value_expr(Alias::new("completion_key"), Expr::value(key))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let t = terminal_port::end_task_in(
			tx.as_mut(),
			&t,
			attempt,
			if impossible {
				TaskStatus::Failed
			} else {
				TaskStatus::Completed
			},
			&ending,
			&mut update,
		)
		.await?
		.ok_or_else(|| Error::Conflict("Task changed before completion".into()))?;
		event_records::record(
			&mut **tx,
			Some(t.thread_id),
			if impossible {
				"task.failed"
			} else {
				"task.completed"
			},
			// Dashboard notifications and Duty provenance read the Task here.
			json!({"task":t,"message_id":completion.message_id}),
			(!impossible && t.parent_id.is_some()).then_some(t.id),
		)
		.await?;
		if !awaits_fold {
			crate::authorization::execution::conductor::work_queues::settle_in_tx(
				self,
				tx,
				&t,
				Some(&completion),
			)
			.await?;
		}
		// A Conductor that completes ends the members of its own Thread's team
		// that returned their work (ADR 0195). A member's Thread holds no team.
		if !impossible && t.parent_id.is_none() {
			Box::pin(
				crate::authorization::execution::conductor::teams::complete_returned_members_of_thread(
					self,
					tx,
					t.thread_id,
				),
			)
			.await?;
		}
		Ok((t, completion))
	}

	pub async fn events(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		after: i64,
		thread: Option<Uuid>,
		limit: i64,
	) -> Result<Vec<Event>> {
		Ok(self
			.pool
			.atomic_with(outside, scope, async |tx| {
				EventRecord::after(tx, after, thread, limit).await
			})
			.await?
			.into_iter()
			.map(Into::into)
			.collect())
	}
	pub async fn snapshot_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		thread: Uuid,
		collection: &str,
		after: Option<Uuid>,
	) -> Result<SnapshotPage> {
		let rows = self
			.pool
			.atomic_with(outside, scope, async |tx| {
				ThreadRecord::snapshot_rows(tx, thread, collection, after).await
			})
			.await?;
		snapshots::page(rows, after)
	}
	/// Read one exact thread record without relying on the bounded recent
	/// event/message collections in `snapshot`.
	pub async fn thread_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		self.pool
			.atomic_with(outside, scope, async |db| match kind {
				"thread" if thread == id => {
					Ok(json!(Thread::from(ThreadRecord::read(db, thread).await?)))
				}
				"thread" => Err(Error::Invalid("thread record not available".into())),
				"event" => Ok(json!(Event::from(
					EventRecord::in_thread(db, thread, id).await?
				))),
				_ => ThreadRecord::record(db, thread, kind, id).await,
			})
			.await
	}

	pub async fn child_task_summary(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		thread: Uuid,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				TaskRecord::child_summary(tx, thread, parent).await
			})
			.await
	}
	pub async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<ThreadSnapshot> {
		self.pool
			.atomic_with(outside, scope, async |db| {
				if let Some(tenant) = scope.tenant_name() {
					crate::authorization::remote::deployment_administrator::tenant(
						db,
						tenant.as_str(),
					)
					.await?;
				}
				Ok(ThreadSnapshot {
					next_event_cursor: None,
					partial: false,
					thread: ThreadRecord::read(db, id).await?.into(),
					tasks: TaskRecord::chronological(db, Some(id))
						.await?
						.into_iter()
						.map(Into::into)
						.collect(),
					events: EventRecord::recent(db, id)
						.await?
						.into_iter()
						.map(Into::into)
						.collect(),
					messages: MessageRecord::recent(db, id)
						.await?
						.into_iter()
						.map(Into::into)
						.collect(),
					unconfirmed: vec![],
				})
			})
			.await
	}
	pub async fn message(
		&self,
		scope: &TenancyScope,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: Option<&str>,
	) -> Result<()> {
		self.message_record(scope, thread, sender, content, key)
			.await
			.map(|_| ())
	}
	pub async fn message_record(
		&self,
		scope: &TenancyScope,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: Option<&str>,
	) -> Result<Message> {
		retry_publication(|| async {
			let store = self.clone();
			let scope = scope.clone();
			let sender = sender.to_owned();
			let content = content.to_owned();
			let key = key.map(str::to_owned);
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							store
								.message_in(tx, thread, &sender, &content, key.as_deref())
								.await
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value
		})
		.await
	}
	/// Reserve home-task lifetime before the executor admits a remote input.
	/// The task lock orders this operation with every terminal transition.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub async fn reserve_remote_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
		run_id: Uuid,
		peer_node: &str,
		key: &str,
		content: &str,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				RemoteRunMessageFence::reserve(tx, task_id, run_id, peer_node, key, content).await
			})
			.await
	}
	/// Persist a reservation beyond its short lease, and bind the admitted input
	/// sequence when one is available. A durable fence remains active until the
	/// matching run atomically completes or transitions the home task.
	pub async fn commit_remote_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
		run_id: Uuid,
		key: &str,
		content: &str,
	) -> Result<()> {
		self.commit_remote_run_message_with_sequence(
			outside, scope, task_id, run_id, key, content, None,
		)
		.await
	}
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn commit_remote_run_message_with_sequence(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
		run_id: Uuid,
		key: &str,
		content: &str,
		input_seq: Option<i64>,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				RemoteRunMessageFence::commit(tx, task_id, run_id, key, content, input_seq).await
			})
			.await
	}
	pub async fn release_remote_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
		run_id: Uuid,
		peer_node: &str,
		keys: &[String],
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				RemoteRunMessageFence::release(tx, task_id, run_id, peer_node, keys).await
			})
			.await
	}
	pub async fn acknowledge_remote_run_messages(
		&self,
		_task_id: Uuid,
		_run_id: Uuid,
		_keys: &[String],
	) -> Result<()> {
		// Keep the pre-terminal fence even when an older executor reports that
		// it observed the input. Only an atomic terminal transition can make a
		// stale legacy worker unable to publish or complete the home task.
		Ok(())
	}
	pub(crate) async fn run_message_output_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		output: FencedRunMessageOutput<'_>,
	) -> Result<Message> {
		let FencedRunMessageOutput {
			thread,
			task_id,
			run_id,
			included_input_seq,
			sender,
			content,
			key,
		} = output;
		if included_input_seq < 0 {
			return Err(Error::Invalid("invalid included input sequence".into()));
		}
		let task: Task = {
			let mut task_query = reinhardt::query::Query::select();
			task_query
				.expr(reinhardt::query::Expr::col(
					reinhardt::query::ColumnRef::Asterisk,
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		if task.thread_id != thread {
			return Err(Error::Unauthorized);
		}
		if matches!(
			task.status,
			crate::domain::TaskStatus::Completed
				| crate::domain::TaskStatus::Failed
				| crate::domain::TaskStatus::Cancelled
				| crate::domain::TaskStatus::Abandoned
		) {
			return Err(Error::Conflict("home task is terminal".into()));
		}
		let newer_input_pending: bool = {
			let query_bind_1 = task_id;
			let query_bind_2 = run_id;
			let query_bind_3 = included_input_seq;
			crate::database::native::query_scalar(&reinhardt::query::Query::select()
				.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM remote_run_message_fences WHERE task_id = ? AND run_id = ? AND NOT consumed AND (expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP) AND (input_seq IS NULL OR input_seq > ?)))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into()]))
				.to_string(reinhardt::query::PostgresQueryBuilder))
		.scalar_one(&mut **tx)
		.await?
		};
		if newer_input_pending {
			return Err(Error::TransactionPending);
		}
		let _: String = crate::database::native::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust(
					"set_config('aidash.input_ledger_worker', 'true', true)",
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		nonempty(content, "message")?;
		self.remote_message_in(
			tx,
			thread,
			sender,
			content,
			key,
			RemotePost {
				task: task_id,
				attachments: &[],
			},
		)
		.await
		.map(|(message, _)| message)
	}
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub async fn accept_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		max_input_tokens: usize,
	) -> Result<()> {
		let mut publication = PublicationRetry::default();
		loop {
			let attempt = self
				.pool
				.atomic_with(outside, scope, async |tx| {
					InputRecord::admit(
						tx,
						self.deployment.as_str(),
						run_id,
						sender,
						content,
						key,
						max_input_tokens,
					)
					.await
				})
				.await;
			if let ControlFlow::Break(result) = publication.settle(attempt).await {
				break result;
			}
		}
	}
	pub(crate) async fn accept_run_message_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		run_id: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		max_input_tokens: usize,
	) -> Result<()> {
		InputRecord::admit(
			tx,
			self.deployment.as_str(),
			run_id,
			sender,
			content,
			key,
			max_input_tokens,
		)
		.await
	}
	/// A Subnode member's message to the Run that created the Subnode. Returns the
	/// creator's Thread and the copy written there, none when the creator is remote.
	pub(crate) async fn accept_member_message_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		creator: Uuid,
		member: &RunMetadata,
		content: &str,
		key: &str,
		max_input_tokens: usize,
	) -> Result<Option<(Uuid, Uuid)>> {
		let deployment = self.deployment.as_str();
		let result_key = format!(
			"{}{creator}:{key}",
			aidash_domain::run_input::SUBNODE_RESULT_PREFIX
		);
		InputRecord::admit_from_run(
			tx,
			deployment,
			creator,
			member.id,
			(&member.executor_subject(deployment), content, &result_key),
			max_input_tokens,
		)
		.await?;
		InputRecord::local_message_of(tx, creator, &result_key).await
	}
	/// The pages people asked `run_id` to read, oldest first (ADR 0052).
	pub async fn url_intents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<Vec<aidash_domain::research::intent::UrlIntent>> {
		let records = self
			.pool
			.atomic_with(outside, scope, async |tx| {
				crate::apps::execution::models::url_intents::UrlIntentRecord::for_run(tx, run_id)
					.await
			})
			.await?;
		Ok(records.iter().map(|record| record.intent()).collect())
	}
	pub async fn run_inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<Vec<RunInput>> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::for_run(tx, run_id).await
			})
			.await
	}
	pub(crate) async fn run_input_sequence(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		key: &str,
		content: &str,
	) -> Result<i64> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::matching_sequence(tx, run_id, key, content).await
			})
			.await
	}
	pub(crate) async fn run_input_high_watermark(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<i64> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::high_watermark(tx, run_id).await
			})
			.await
	}
	pub async fn pending_terminal_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<RunMetadata>> {
		let scope = &TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
		Ok({
			let query_bind_1 = self.deployment.as_str();
			aidash_server::database::query_as(&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr("(NOT (home_node = ? || '/' || node) AND phase IN ('COMPLETED', 'FAILED', 'CANCELLED') AND EXISTS (SELECT 1 FROM run_inputs WHERE run_inputs.run_id = task_executions.id AND message_id IS NULL AND (delivery_retry_at IS NULL OR delivery_retry_at <= CURRENT_TIMESTAMP)))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into()]))
				.order_by(reinhardt::query::Alias::new("updated_at"), reinhardt::query::Order::Asc)
				.limit(1)
				.to_string(reinhardt::query::PostgresQueryBuilder))
		.fetch_optional(self.pool.in_scope_with(outside, scope))
		.await?
		})
	}

	pub async fn defer_run_message_delivery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::defer_delivery(tx, run_id).await
			})
			.await
	}
	pub async fn bind_run_input_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		key: &str,
		message_id: Uuid,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::bind_message(tx, run_id, key, message_id).await
			})
			.await
	}
	pub async fn import_remote_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		key: &str,
		message: &Message,
		max_input_tokens: usize,
	) -> Result<()> {
		self.import_remote_run_messages(
			outside,
			scope,
			run_id,
			&[(key.to_owned(), message.clone())],
			max_input_tokens,
		)
		.await
	}
	pub async fn import_remote_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		messages: &[(String, Message)],
		max_input_tokens: usize,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::import_history(tx, run_id, messages, max_input_tokens).await
			})
			.await
	}
	pub(crate) async fn import_remote_run_messages_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		run_id: Uuid,
		messages: &[(String, Message)],
		max_input_tokens: usize,
	) -> Result<()> {
		InputRecord::import_history(tx, run_id, messages, max_input_tokens).await
	}
	/// Import the remote home's history and new input under one run-row lock.
	#[allow(clippy::too_many_arguments)] // The tenancy scope joins existing parameters.
	pub async fn import_remote_run_messages_and_accept(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
		messages: &[(String, Message)],
		sender: &str,
		content: &str,
		key: &str,
		max_input_tokens: usize,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, scope, async |tx| {
				InputRecord::import_history(tx, run_id, messages, max_input_tokens).await?;
				InputRecord::admit(
					tx,
					self.deployment.as_str(),
					run_id,
					sender,
					content,
					key,
					max_input_tokens,
				)
				.await
			})
			.await
	}
	pub async fn begin_final_completion(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
	) -> Result<bool> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						// `FOR NO KEY UPDATE`, as `Run::hold_worker_lease`: only `pending` and
						// `context` change, so `FOR KEY SHARE` readers need not wait (#1157).
						let current_row = {
							let mut run_query = reinhardt::query::Query::select();
							run_query
								.expr(reinhardt::query::Expr::col(
									reinhardt::query::ColumnRef::Asterisk,
								))
								.from(reinhardt::query::Alias::new("task_executions"))
								.and_where(Expr::col("id").eq(Expr::value(run.id)))
								.and_where(crate::apps::execution::models::RunLease::live(
									"task_executions",
								));
							crate::database::lock_order::query_optional(
								tx.as_mut(),
								crate::database::lock_order::LockResource::TaskExecutions,
								vec![crate::database::lock_order::LockKey::Uuid(run.id)],
								crate::database::lock_order::LockMode::NoKeyUpdate,
								None,
								run_query,
								None,
							)
							.await?
						}
						.ok_or_else(|| Error::Conflict("worker lease lost".into()))?;
						let mut current: Run = crate::database::Record::decode(&current_row)?;
						if current.lease_owner != Some(worker)
							|| current.phase() != crate::domain::RunPhase::ToolCall
							|| current.control == crate::domain::RunControl::Cancelled
							|| current.state.failure_delivery()
						{
							return Err(Error::Conflict("worker lease lost".into()));
						}
						// Finalizing closes the Run to input. Wait for a sender that is
						// admitting on the inbox head first, so the check sees its input (#1847).
						crate::apps::execution::models::RunInbox::lock_ordered(&mut *tx, run.id)
							.await?;
						let stale: bool = {
							let query_bind_1 = run.id;
							let query_bind_2 = run.observed_input_seq;
							crate::database::native::query_scalar(
								&reinhardt::query::Query::select()
									.expr(SimpleExpr::CustomWithExpr(
										"(EXISTS(SELECT 1 FROM run_inputs WHERE run_id = ? AND seq > ?))"
											.to_owned(),
										vec![
											Expr::value(query_bind_1.to_owned()).into(),
											Expr::value(query_bind_2.to_owned()).into(),
										],
									))
									.to_string(reinhardt::query::PostgresQueryBuilder),
							)
							.scalar_one(&mut **tx)
							.await?
						};
						if stale {
							return Ok(false);
						}
						if run
							.context
							.final_completion
							.as_deref()
							.is_some_and(|answer| !answer.failed())
							&& run.is_local(store.deployment.as_str())
							&& crate::authorization::execution::conductor::work_queues::request_missing_pass(
								&store, tx, &run,
							)
							.await?
						{
							return Ok(false);
						}
						current.state.tool_mut()?.finalizing = true;
						current.state.tool_mut()?.abandoning = run.state.tool()?.abandoning.clone();
						// Freeze and crash recovery read this row before the worker's
						// next save. The answer alone lacks the Home's verdict identity.
						current
							.context
							.goal_judging
							.clone_from(&run.context.goal_judging);
						current
							.context
							.investigation
							.clone_from(&run.context.investigation);
						current.context.final_completion = run.context.final_completion.clone();
						current.context.final_settlement = None;
						let changed = {
							let query_bind_1 = run.id;
							let query_bind_2 = worker;
							let query_bind_3 = current.stored_pending()?;
							let context = serde_json::to_value(&current.context)?;
							crate::database::lock_order::execute_update_for_mode(
								tx.as_mut(),
								crate::database::lock_order::LockResource::TaskExecutions,
								vec![crate::database::lock_order::LockKey::Uuid(run.id)],
								crate::database::lock_order::LockMode::NoKeyUpdate,
								true,
								|update| {
									update.value_expr(
										reinhardt::query::Alias::new("pending"),
										SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_3.to_owned()).into()],
										),
									);
									update.value_expr(Alias::new("context"), Expr::value(context));
									update
										.and_where(Expr::col("id").eq(Expr::value(query_bind_1)))
										.and_where(
											Expr::col("lease_owner").eq(Expr::value(query_bind_2)),
										)
										.and_where(crate::apps::execution::models::RunLease::live(
											"task_executions",
										));
								},
							)
							.await?
						};
						if changed != 1 {
							return Err(Error::Conflict("worker lease lost".into()));
						}
						Ok(true)
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Every local Run owns its message. Scoped authority also journals its read.
	pub(crate) async fn message_from_run(
		&self,
		scope: &TenancyScope,
		run: &RunMetadata,
		sender: &str,
		content: &str,
		key: &str,
		track_read: bool,
	) -> Result<()> {
		nonempty(content, "message")?;
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let sender = sender.to_owned();
		let content = content.to_owned();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						super::subnodes::require_writable(tx.as_mut(), run.thread_id).await?;
						let audience =
							Self::resolve_run_audience(tx.as_mut(), Some(run.id), run.thread_id)
								.await?;
						let (message, inserted) = MessageRecord::publish_message_keyed(
							tx.as_mut(),
							crate::apps::workspaces::models::NewMessage {
								thread: run.thread_id,
								sender: &sender,
								content: &content,
								key: Some(&key),
								publisher: Publisher::Run(run.id),
								cause: None,
							},
							audience,
						)
						.await?;
						if inserted && track_read {
							store
								.record_output_in_to(
									tx,
									Some(run.id),
									run.thread_id,
									"message",
									message.id,
									audience,
								)
								.await?;
						}
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub(crate) async fn resolve_thread_audience(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
	) -> Result<aidash_domain::provenance::Audience> {
		let subnode: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?;
		Ok(match subnode {
			Some(id) => aidash_domain::provenance::Audience::Subnode(id),
			None => aidash_domain::provenance::Audience::Thread(thread),
		})
	}

	async fn resolve_follow_up_audience(
		tx: &mut dyn TransactionExecutor,
		task: Uuid,
		thread: Uuid,
	) -> Result<aidash_domain::provenance::Audience> {
		// orm-query-exception: executes on `&mut dyn TransactionExecutor` rather than an `OrmExecutor`
		let origin: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(creator_run) = origin {
			return Ok(aidash_domain::provenance::Audience::Run(creator_run));
		}
		// orm-query-exception: executes on `&mut dyn TransactionExecutor` rather than an `OrmExecutor`
		let creator: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("creator_run_id"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let creator_run = creator.ok_or_else(|| {
			Error::Internal(format!("follow-up task {task} has no private creator Run"))
		})?;
		Ok(aidash_domain::provenance::Audience::Run(creator_run))
	}

	pub(crate) async fn resolve_task_audience(
		tx: &mut dyn TransactionExecutor,
		task: Uuid,
		thread: Uuid,
	) -> Result<aidash_domain::provenance::Audience> {
		// orm-query-exception: executes on `&mut dyn TransactionExecutor` rather than an `OrmExecutor`
		let row = crate::database::native::query(
			&Query::select()
				.columns(["work_queue_item_task_id", "creation_key"].map(Alias::new))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?;
		if let Some(row) = row {
			let item: Option<Uuid> = row.try_get("work_queue_item_task_id")?;
			if let Some(item) = item {
				return Ok(aidash_domain::provenance::Audience::Item(item));
			}
			let creation_key: Option<String> = row.try_get("creation_key")?;
			if creation_key.is_some_and(|key| {
				key.starts_with(
					aidash_domain::topology::work_queue::follow_up::FOLLOW_UP_TASK_KEY_PREFIX,
				)
			}) {
				return Self::resolve_follow_up_audience(tx, task, thread).await;
			}
		}
		Self::resolve_thread_audience(tx, thread).await
	}

	pub(crate) async fn resolve_run_audience(
		tx: &mut dyn TransactionExecutor,
		run: Option<Uuid>,
		thread: Uuid,
	) -> Result<aidash_domain::provenance::Audience> {
		if let Some(run) = run {
			let row = crate::database::native::query(
				&Query::select()
					.column((Alias::new("t"), Alias::new("id")))
					.column((Alias::new("t"), Alias::new("work_queue_item_task_id")))
					.column((Alias::new("t"), Alias::new("creation_key")))
					.from_as(Alias::new("task_executions"), Alias::new("r"))
					.inner_join(
						reinhardt::query::TableRef::table_alias(
							Alias::new("tasks"),
							Alias::new("t"),
						),
						reinhardt::query::Condition::all()
							.add(Expr::col(("t", "id")).equals(("r", "task_id")))
							.add(Expr::col(("t", "tenant")).equals(("r", "tenant"))),
					)
					.and_where(Expr::col(("r", "id")).eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?;
			if let Some(row) = row {
				let item: Option<Uuid> = row.try_get("work_queue_item_task_id")?;
				if let Some(item) = item {
					return Ok(aidash_domain::provenance::Audience::Item(item));
				}
				let creation_key: Option<String> = row.try_get("creation_key")?;
				if creation_key.is_some_and(|key| {
					key.starts_with(
						aidash_domain::topology::work_queue::follow_up::FOLLOW_UP_TASK_KEY_PREFIX,
					)
				}) {
					let task_id: Uuid = row.try_get("id")?;
					return Self::resolve_follow_up_audience(tx, task_id, thread).await;
				}
			}
		}
		Self::resolve_thread_audience(tx, thread).await
	}
	pub(crate) async fn record_output_in_to(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: Option<Uuid>,
		thread: Uuid,
		kind: &str,
		id: Uuid,
		audience: aidash_domain::provenance::Audience,
	) -> Result<()> {
		let Some(run) = run else {
			return Ok(());
		};
		let own = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_owned();
		let subnode = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("creator_run_id").eq(Expr::value(run)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_owned();
		let receiving_card = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.and_where(Expr::col("incoming_admission").eq(Expr::value(run)))
			.to_owned();
		let valid: bool = crate::database::native::query_scalar(
			&Query::select()
				.expr(
					Expr::exists(own)
						.or(Expr::exists(subnode))
						.or(Expr::exists(receiving_card)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		if !valid {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let read_kind = if kind == "delegated_task" {
			"task"
		} else {
			kind
		};
		crate::apps::identity::models::AuthorizationRunRead::record_sources(
			&mut **tx,
			run,
			thread,
			&[(read_kind.to_owned(), id)],
		)
		.await?;
		Self::insert_output_in_to(tx, run, thread, kind, id, audience).await
	}
	/// A Subnode member Run produced the `message` it sent to the Run that created
	/// the Subnode, in that creator's Thread (#793). Only that case is accepted:
	/// `thread` must be one the creating Run works in. The member does not read its
	/// own message there, so no self-read is journaled; its Thread is a foreign one.
	pub(crate) async fn record_member_message_in_to(
		&self,
		tx: &mut crate::database::native::Transaction,
		member: Uuid,
		thread: Uuid,
		message: Uuid,
		audience: aidash_domain::provenance::Audience,
	) -> Result<()> {
		let valid: bool = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::exists(
					Query::select()
						.expr(Expr::value(1_i32))
						.from(Alias::new("subnodes"))
						.and_where(
							Expr::col("thread_id").in_subquery(
								Query::select()
									.column(Alias::new("thread_id"))
									.from(Alias::new("authorization_execution"))
									.and_where(Expr::col("run_id").eq(Expr::value(member)))
									.to_owned(),
							),
						)
						.and_where(
							Expr::col("creator_run_id").in_subquery(
								Query::select()
									.column(Alias::new("run_id"))
									.from(Alias::new("authorization_execution"))
									.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
									.to_owned(),
							),
						)
						.to_owned(),
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		if !valid {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Self::insert_output_in_to(tx, member, thread, "message", message, audience).await
	}
	pub(crate) async fn insert_output_in_to(
		tx: &mut crate::database::native::Transaction,
		run: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
		audience: aidash_domain::provenance::Audience,
	) -> Result<()> {
		crate::apps::identity::services::run_inputs::publish_output(
			&mut **tx, run, thread, kind, id, audience,
		)
		.await
	}
	pub(crate) async fn message_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: Option<&str>,
	) -> Result<Message> {
		nonempty(content, "message")?;
		self.message_in_with_attachments(tx, thread, sender, content, key)
			.await
			.map(|(message, _)| message)
	}

	/// The Task's creator is the specific recipient. On a receiving Card
	/// without an origin, use its admitted Run. A person-only grant has no
	/// local Run recipient and must never fall back to a Thread audience.
	pub(crate) async fn remote_message_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		post: RemotePost<'_>,
	) -> Result<(Message, bool)> {
		ThreadRecord::lock_live(&mut **tx, thread).await?;
		let origin = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(post.task)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		let recipient = match origin {
			Some(run) => Some(run),
			None => {
				crate::database::native::query_scalar::<Uuid>(
					&Query::select()
						.column(Alias::new("incoming_admission"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(thread)))
						.and_where(Expr::col("incoming_admission").is_not_null())
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
			}
		};
		MessageRecord::publish_remote(
			&mut **tx,
			thread,
			sender,
			content,
			key,
			recipient,
			post.attachments,
		)
		.await
	}

	/// The channel may carry a media-only message. The caller must check that
	/// at least one attachment belongs to this submission before calling it.
	pub(crate) async fn message_in_with_attachments(
		&self,
		tx: &mut crate::database::native::Transaction,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: Option<&str>,
	) -> Result<(Message, bool)> {
		// No message commits into a Thread being deleted (#1008).
		crate::apps::workspaces::models::Thread::lock_live(&mut **tx, thread).await?;
		let audience = Self::resolve_thread_audience(&mut **tx, thread).await?;
		MessageRecord::publish_person(&mut **tx, thread, sender, content, key, audience).await
	}
}

impl Store {
	pub async fn run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<Run> {
		self.pool
			.atomic_with(outside, scope, async |tx| RunRecord::read(tx, id).await)
			.await?
			.try_into()
	}
	/// List validated executable records. Inspection uses inspect_runs and retains invalid rows.
	pub async fn runs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
	) -> Result<Vec<Run>> {
		let rows: Vec<RawRun> = aidash_server::database::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("task_executions"))
				.order_by_expr(
					reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
						reinhardt::query::Alias::new("updated_at"),
					)),
					reinhardt::query::Order::Desc,
				)
				.limit(500)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_all(self.pool.in_scope_with(outside, scope))
		.await?;
		Ok(rows
			.into_iter()
			.filter_map(|raw| raw.decode().ok())
			.collect())
	}
	/// Claims the next due Run through the recovery pass, without the activation
	/// obligation that worker recovery records beside it.
	pub async fn lease_run(&self, worker: Uuid, seconds: i32) -> Result<Option<Run>> {
		use crate::apps::execution::activation::repositories::durable::{
			RecoveryPass, recovery_pass,
		};
		let store = self.clone();
		let pass = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move { recovery_pass(outside, &store, worker, seconds, false).await })
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		Ok(match pass {
			RecoveryPass::Claimed(run, _) => Some(*run),
			RecoveryPass::Idle { .. } => None,
		})
	}
	pub async fn renew_lease(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		worker: Uuid,
		seconds: i32,
	) -> Result<bool> {
		crate::database::contention::operation(
			"renew_lease",
			self.renew_lease_unlabelled(scope, id, worker, seconds),
		)
		.await
	}
	async fn renew_lease_unlabelled(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		worker: Uuid,
		seconds: i32,
	) -> Result<bool> {
		let store = self.clone();
		let scope = scope.clone();

		// Housekeeping beside the step, which decides nothing from what it
		// sees: a commit must not refuse it, or swallow the step's one Stale
		// report (ADR 0153).
		let (expired, renewed) =
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					crate::database::visibility::exempt(store.pool.scoped_with(
						outside,
						&scope,
						async |tx| {
							let expired = RunRecord::expired_lease(tx.as_mut(), id, worker).await?;
							let renewed =
								RunRecord::renew(tx.as_mut(), id, worker, seconds).await?;
							Ok((expired, renewed))
						},
					))
					.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
		if renewed && let Some(expired) = expired {
			// Nobody took the Run while its lease had expired, so the worker
			// keeps it and no Lease Recovery is charged (#786).
			tracing::warn!(run_id = %id, expired_ms = expired.num_milliseconds(), "worker reclaimed its own expired lease");
			metrics::counter!("aidash_worker_lease_reclaims_total").increment(1);
		}
		Ok(renewed)
	}

	/// Commits the Lease Recovery an Isolated Step charges before it runs (#604).
	pub async fn charge_lease_recovery(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		worker: Uuid,
		lease_recoveries: u32,
	) -> Result<bool> {
		let store = self.clone();
		let scope = scope.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						RunRecord::charge_lease_recovery(tx.as_mut(), id, worker, lease_recoveries)
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub async fn save_run(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		kind: aidash_domain::run_state::RunEventKind,
	) -> Result<Run> {
		self.save_step(scope, run, worker, RunSave::Standalone(kind))
			.await?
			.ok_or_else(|| Error::Internal("Unconditional Run save was skipped".into()))
	}

	/// Executor::advance closes sessions after a successful terminal step. Never
	/// schedule a second close from the worker's uncommitted in-memory phase.
	pub(crate) async fn save_step_run(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		kind: aidash_domain::run_state::RunEventKind,
	) -> Result<Run> {
		self.save_step(scope, run, worker, RunSave::ExecutorStep(kind))
			.await?
			.ok_or_else(|| Error::Internal("Unconditional Run save was skipped".into()))
	}

	async fn prepare_step_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &mut std::borrow::Cow<'_, Run>,
		save: &RunSave,
	) -> Result<Option<aidash_domain::run_state::RunEventKind>> {
		match save {
			RunSave::Standalone(kind) | RunSave::ExecutorStep(kind) => Ok(Some(*kind)),
			RunSave::LocalGoal { revision, prompt } => {
				use crate::apps::workspaces::repositories::goals;
				if !run.is_local(self.deployment.as_str()) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					));
				}
				// Serialize adoption with Goal edits even if the verdict response
				// was delayed after the historical verdict committed.
				let task = goals::locked_task(tx.as_mut(), run.task_id).await?;
				if task.status != TaskStatus::Running || task.thread_id != run.thread_id {
					return Err(Error::Conflict(
						"Goal execution is no longer current".into(),
					));
				}
				let (_, current) = goals::judgment_target(tx.as_mut(), task.id).await?;
				if current != *revision {
					return Ok(None);
				}
				let request = if let Some(prompt) = prompt {
					if super::operations::remote_tools::is_remote_member(tx.as_mut(), run.id)
						.await?
					{
						return Err(Error::ToolRefused(
							aidash_domain::coordination::Refusal::Subnode(
								aidash_domain::subnodes::Refusal::RemoteMemberCannotAskPerson,
							)
							.refused(),
						));
					}
					let epoch = run.state.tool()?.response_epoch;
					Some(
						self.local_human_request_in(
							tx.as_mut(),
							run,
							"INFORMATION_REQUEST",
							prompt,
							&format!("{}:{epoch}:goal", run.id),
						)
						.await?
						.id,
					)
				} else {
					None
				};
				Ok(Some(
					aidash_application::ports::execution::completion::advance_goal_progress(
						run.to_mut(),
						request,
					),
				))
			}
		}
	}

	/// Stop before replaying preparation if the worker lost its lease while
	/// backing off. This unlocked check leaves the Task before the Run in lock
	/// order. The fenced write still decides whether the save may commit.
	async fn check_step_retry(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
	) -> Result<()> {
		// orm-query-exception: correlate the Run's owner with its live lease clock.
		let live = Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
			.and_where(Expr::col("control").ne(RunControl::Cancelled.as_str()))
			.and_where(crate::apps::execution::models::RunLease::live_now(
				"task_executions",
			))
			.to_string(PostgresQueryBuilder);
		if crate::database::native::query_scalar::<Uuid>(&live)
			.scalar_optional(tx)
			.await?
			.is_none()
		{
			return Err(Error::Conflict(
				"worker lease or Run control changed".into(),
			));
		}
		Ok(())
	}

	pub(crate) async fn save_step(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		save: RunSave,
	) -> Result<Option<Run>> {
		let close_sessions_after_commit = !matches!(&save, RunSave::ExecutorStep(_));
		let store = self.clone();
		let scope = scope.clone();
		let original = run.clone();
		let result = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let attempt = async |outside: &mut aidash_application::OutsideTx, retry: bool| {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							if retry {
								Self::check_step_retry(tx.as_mut(), original.id, worker).await?;
							}
							crate::authorization::execution::conductor::requests::observe_replies(
								&store, &mut **tx, &original,
							)
							.await?;
							// Only Goal adoption mutates its candidate. A rolled-back
							// request ID must never reach the next attempt.
							let mut candidate = std::borrow::Cow::Borrowed(&original);
							let Some(kind) =
								store.prepare_step_in(tx, &mut candidate, &save).await?
							else {
								return Ok(None);
							};
							store
								.save_run_in(tx, &candidate, worker, kind)
								.await
								.map(Some)
						})
						.await
				};
				use aidash_domain::run_state::RunEventKind::ModelCompleted;
				let stage = if matches!(save, RunSave::ExecutorStep(ModelCompleted)) {
					"model_response_save"
				} else {
					"run_step_save"
				};
				let mut pass = leased_settlement::Settling::new(stage, STEP_SAVE_POLICY);
				let mut first = Some(attempt(outside, false).await);
				let result = loop {
					let (clock, _) = pass.next()?;
					let result = match first.take() {
						Some(result) => result,
						None => clock.cover(attempt(outside, true)).await,
					};
					// scoped_with has disposed of the transaction before backoff.
					// Never repeat the inference or Tool call that supplied this step.
					match result {
						Err(error)
							if error.has_database_code("55P03")
								&& outside.is_usable() && !outside.deadline_passed()
								&& original.control != RunControl::Cancelled =>
						{
							if let Some(end) = pass.failed(error).await {
								break Err(end.into_error());
							}
							if outside.deadline_passed() {
								break Err(Error::Unavailable(
									"worker step deadline passed".into(),
								));
							}
						}
						Err(error) => break Err(error),
						Ok(saved) => break Ok(pass.settled(saved)),
					}
				};
				match result {
					// The stale response's attempt closes as discarded once the save
					// that would have accepted it is rolled back.
					Err(Error::StaleInference) => {
						store
							.discard_stale_inference(outside, &scope, original.id, worker)
							.await;
						Err(Error::StaleInference)
					}
					result => result,
				}
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		let Some((saved, closed, wakes)) = result else {
			return Ok(None);
		};
		wakes.deliver(self);
		if let Some(wait) = run.recovery.placement.as_ref()
			&& saved.recovery.placement.is_none()
		{
			super::placement::recovered(wait);
		}
		crate::apps::execution::repositories::inference::record_interruptions(&closed);
		if close_sessions_after_commit && saved.phase().is_terminal() {
			self.close_plugin_sessions_soon(saved.id);
		}
		crate::apps::knowledge::repositories::engine_jobs::closing::scheduled_after_terminal(
			self, &saved,
		);
		Ok(Some(saved))
	}
	/// Save a wait the Card Writer verifies first, in the same transaction
	/// (ADR 0240 §6, §2). The Card's head is taken before the Run row, so a
	/// request opened after the check waits for this commit and then finds
	/// the wait (and wakes it). A denied Conductor wait and a Participant that
	/// need not wait save nothing.
	pub async fn save_gated_wait(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: &mut Run,
		worker: Uuid,
		kind: aidash_domain::run_state::RunEventKind,
		gate: aidash_application::ports::execution::WaitGate,
	) -> Result<aidash_application::ports::execution::GatedSave> {
		use crate::authorization::execution::conductor::requests;
		use aidash_application::ports::execution::{GatedSave, WaitGate};
		let mut tx = self.pool.begin_with(outside, scope).await?;
		requests::observe_replies(self, &mut **tx, run).await?;
		match gate {
			WaitGate::ConductorAbandon { wait, tasks } => {
				if let Some((denial, _)) =
					requests::conductor_wait(self, &mut **tx, run, true, Some(wait), &tasks).await?
				{
					tx.commit().await?;
					return Ok(GatedSave::Denied(denial));
				}
			}
			WaitGate::Participant { request } => {
				match requests::participant_wait(self, &mut **tx, run, request).await? {
					Ok(pending) => {
						if let Some(gate) = run.recovery.conductor_request.as_mut() {
							gate.pending_delivery = pending;
						}
					}
					Err(note) => {
						tx.commit().await?;
						return Ok(GatedSave::Resume { note });
					}
				}
			}
		}
		let (saved, closed, wakes) = match self.save_run_in(&mut tx, run, worker, kind).await {
			Err(Error::StaleInference) => {
				tx.rollback().await?;
				let store = self.clone();
				let scope = scope.clone();
				let run = run.id;
				// A draining Node leaves the attempt for orphan closure.
				let _ = crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move {
						store
							.discard_stale_inference(outside, &scope, run, worker)
							.await;
					})
				})
				.await;
				return Err(Error::StaleInference);
			}
			result => result?,
		};
		tx.commit().await?;
		wakes.deliver(self);
		if let Some(wait) = run.recovery.placement.as_ref()
			&& saved.recovery.placement.is_none()
		{
			super::placement::recovered(wait);
		}
		crate::apps::execution::repositories::inference::record_interruptions(&closed);
		if saved.phase().is_terminal() {
			self.close_plugin_sessions_soon(saved.id);
		}
		crate::apps::knowledge::repositories::engine_jobs::closing::scheduled_after_terminal(
			self, &saved,
		);
		Ok(GatedSave::Saved)
	}
	/// Whether a Participant parked on `request` may resume (ADR 0240 §2).
	pub async fn conductor_reply(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: &Run,
		request: aidash_domain::conductor_request::ConductorRequestId,
	) -> Result<aidash_application::ports::execution::ConductorReplyGate> {
		use crate::authorization::execution::conductor::requests::{self, Gate};
		use aidash_application::ports::execution::ConductorReplyGate;
		let mut tx = self.pool.begin_with(outside, scope).await?;
		let gate = requests::participant_gate(self, &mut **tx, run, request).await?;
		tx.commit().await?;
		Ok(match gate {
			Gate::Resume => ConductorReplyGate::Resume,
			Gate::Wait { pending_delivery } => ConductorReplyGate::Wait { pending_delivery },
			Gate::Closed { note } => ConductorReplyGate::Closed { note },
		})
	}
	/// Whether the Conductor `run` may complete its Card now; `None` when it
	/// may. The completion's own commit checks again.
	pub async fn conductor_completion_gate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: &Run,
	) -> Result<Option<Box<aidash_domain::conductor_wait::ConductorWaitDenial>>> {
		use crate::authorization::execution::conductor::requests;
		let mut tx = self.pool.begin_with(outside, scope).await?;
		let denial = requests::conductor_wait(self, &mut **tx, run, false, None, &[]).await?;
		tx.commit().await?;
		Ok(denial.map(|(denial, _)| denial))
	}
	/// Lease-fenced Context Projection save. New Context Journal entries are
	/// appended in the caller's transaction, so the journal never trails it.
	/// Returns the Inference Attempt outcomes it closed and any post-commit
	/// Card Writer wakes; the caller delivers them only after committing.
	pub(crate) async fn save_run_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		worker: Uuid,
		kind: aidash_domain::run_state::RunEventKind,
	) -> Result<(
		Run,
		Vec<aidash_domain::provider::progress::ProgressOutcome>,
		super::interventions::PostCommitWakes,
	)> {
		// Settlement can race the worker between committing work_return
		// and saving its wait. Serialize on the same Run as the Card Writer.
		if run.recovery.team_wait
			&& run.agent_id != aidash_domain::tool::conductor::ID
			&& matches!(&run.state, RunState::Waiting(w) if matches!(**w, WaitingState::TaskWait { .. }))
		{
			HumanRequestRecord::require_active_run(&mut **tx, run.id).await?;
			if let Some(request) = Self::member_review(&mut **tx, run.id).await? {
				let mut held = run.clone();
				Self::install_member_review(&mut held, request);
				return self
					.save_run_fenced(
						tx,
						&held,
						RunFence::Worker(worker),
						aidash_domain::run_state::RunEventKind::Waiting,
					)
					.await;
			}
		}
		self.save_run_fenced(tx, run, RunFence::Worker(worker), kind)
			.await
	}
	/// [`Self::save_run_in`] under either fence. The Card Writer ends a Run
	/// in Settle Wait, which no worker holds, through the same save so the
	/// end has the same effects as a worker's (#1847, ADR 0222, ADR 0227 §1).
	pub(crate) async fn save_run_fenced(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		fence: RunFence,
		kind: aidash_domain::run_state::RunEventKind,
	) -> Result<(
		Run,
		Vec<aidash_domain::provider::progress::ProgressOutcome>,
		super::interventions::PostCommitWakes,
	)> {
		let transition = aidash_domain::run_state::machine::next(
			aidash_domain::run_state::RunSlot::from_run(run),
			aidash_domain::run_state::RunEvent::StepSaved { kind },
			run.updated_at,
		)?;
		self.save_run_transition(tx, run, fence, transition).await
	}
	/// Execute a precomputed [`aidash_domain::run_state::RunTransition`] using
	/// only its typed [`aidash_domain::run_state::RunEffects`].
	pub(crate) async fn save_run_transition(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		fence: RunFence,
		transition: aidash_domain::run_state::RunTransition,
	) -> Result<(
		Run,
		Vec<aidash_domain::provider::progress::ProgressOutcome>,
		super::interventions::PostCommitWakes,
	)> {
		use aidash_domain::run_state::{
			ControlEffect, EventPayload, InferenceCloseEffect, InterventionEffect, LeaseEffect,
		};
		let worker = match fence {
			RunFence::Worker(worker) => Some(worker),
			RunFence::Settle(_) | RunFence::TeamWait(_) => None,
		};
		let aidash_domain::run_state::RunTransition {
			mut slot,
			mut effects,
		} = transition;
		let mut wakes = super::interventions::PostCommitWakes::empty();
		if let ControlEffect::Change {
			to,
			source,
			require_active,
		} = effects.control
		{
			let worker = worker.ok_or_else(|| {
				Error::Invalid("only a worker applies control effects here".into())
			})?;
			// Recording a read reply takes locks that follow the Run row.
			let changed = crate::database::lock_order::execute_row_update::<
				crate::domain::run_state::RawRun,
			>(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				run.id,
				|update| {
					update
						.value(Alias::new("control"), to.as_str())
						.value(Alias::new("control_source"), source.as_str())
						.value_expr(
							Alias::new("control_revision"),
							Expr::col("control_revision").add(Expr::value(1_i64)),
						)
						.and_where(Expr::col("id").eq(Expr::value(run.id)))
						.and_where(Expr::col("lease_owner").eq(Expr::value(worker)));
					if require_active {
						update.and_where(Expr::col("control").eq("ACTIVE"));
					} else if to == RunControl::Paused
						&& source != ControlSource::DeploymentAdministrator
					{
						// A Safety Stop placed after the worker read the Run stays (ADR 0101).
						update.and_where(
							Expr::col("control")
								.eq("PAUSED")
								.and(
									Expr::col("control_source")
										.eq(ControlSource::DeploymentAdministrator.as_str()),
								)
								.not(),
						);
					}
				},
			)
			.await?;
			if changed.is_none() {
				return Err(Error::Conflict(
					"worker lease or Run control changed".into(),
				));
			}
			wakes.extend(
				super::interventions::apply_effect(&mut **tx, run.id, &effects.intervention)
					.await?,
			);
		}
		if effects.require_fresh_input {
			let _: Uuid = {
				let mut run_query = reinhardt::query::Query::select();
				run_query
					.column(reinhardt::query::Alias::new("id"))
					.from(reinhardt::query::Alias::new("task_executions"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
				crate::database::lock_order::late::scalar_one(
					tx.as_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(run.id)],
					crate::database::lock_order::LockMode::NoKeyUpdate,
					run_query,
				)
				.await?
			};
			crate::apps::execution::models::RunInbox::lock_ordered(&mut **tx, run.id).await?;
			let stale: bool = {
				let query_bind_1 = run.id;
				let query_bind_2 = run.included_input_seq();
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(EXISTS(SELECT 1 FROM run_inputs WHERE run_id = ? AND seq > ?))"
								.to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
							],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await?
			};
			if stale {
				return Err(Error::StaleInference);
			}
		}
		let retain_lease = effects.lease == LeaseEffect::Keep;
		// A Task that ended first has settled this attempt, and its Run ends the
		// same way whatever the worker expected.
		let end = if slot.state.phase().is_terminal() {
			Some(terminal_port::run_end_in(tx.as_mut(), run.id, slot.state.phase()).await?)
		} else {
			None
		};
		if let Some(end) = &end
			&& end.phase() != slot.state.phase()
		{
			slot.state = terminal_port::ended_state(end.phase())?;
			effects.cancel_subnodes = end.phase() == RunPhase::Cancelled;
		}
		if effects.inference_close == InferenceCloseEffect::Accepted {
			slot.recovery.main_inference = None;
		}
		let pending = aidash_domain::run_state::encode(&slot.state, &slot.recovery)?;
		// Only the row knows what this Node froze for the Home. A Run that is
		// still ending keeps it; one that goes on will end another way.
		let safe_context = aidash_domain::context::Context {
			final_settlement: None,
			..run.context.clone()
		};
		let ending_under_way = slot.state.phase().is_terminal()
			|| slot.state.failure_delivery()
			|| slot.state.tool().is_ok_and(|tool| tool.finalizing);
		let context_json = serde_json::to_value(&safe_context)?;
		let worker_resolved_legacy = run.context.unresolved_independent_pages.is_empty()
			&& !run.context.independent_pages.is_empty();
		// Host-owned `independent_pages` / `unresolved_independent_pages` may be
		// extended by `readings::assign_page` or cleared by `readings::release`
		// while a live worker still holds an older in-memory Context (#1593).
		// Preserve those host-owned fields from the locked DB row unless the DB
		// row still holds pre-upgrade unresolved entries that this worker save
		// just resolved into bound MediaSourceRef entries (`agent.rs`).
		let context: SimpleExpr = match (ending_under_way, worker_resolved_legacy) {
			(true, true) => SimpleExpr::CustomWithExpr(
				"((CASE WHEN context->'final_settlement' IS NULL THEN ?::jsonb ELSE jsonb_set(?::jsonb, '{final_settlement}', context->'final_settlement', true) END - 'independent_pages' - 'unresolved_independent_pages') || CASE WHEN (jsonb_typeof(context->'unresolved_independent_pages') = 'array' AND jsonb_array_length(context->'unresolved_independent_pages') > 0) OR EXISTS (SELECT 1 FROM jsonb_array_elements(COALESCE(context->'independent_pages', '[]'::jsonb)) AS elem WHERE jsonb_typeof(elem->0) = 'string') THEN jsonb_strip_nulls(jsonb_build_object('independent_pages', (SELECT jsonb_agg(elem) FROM (SELECT DISTINCT elem FROM (SELECT elem FROM jsonb_array_elements(COALESCE(context->'independent_pages', '[]'::jsonb)) AS elem WHERE jsonb_typeof(elem->0) <> 'string' UNION ALL SELECT elem FROM jsonb_array_elements(COALESCE(?::jsonb->'independent_pages', '[]'::jsonb)) AS elem) AS merged) AS dedup))) ELSE jsonb_strip_nulls(jsonb_build_object('independent_pages', context->'independent_pages', 'unresolved_independent_pages', context->'unresolved_independent_pages')) END)".to_owned(),
				vec![
					Expr::value(context_json.clone()).into(),
					Expr::value(context_json.clone()).into(),
					Expr::value(context_json).into(),
				],
			),
			(true, false) => SimpleExpr::CustomWithExpr(
				"((CASE WHEN context->'final_settlement' IS NULL THEN ?::jsonb ELSE jsonb_set(?::jsonb, '{final_settlement}', context->'final_settlement', true) END - 'independent_pages' - 'unresolved_independent_pages') || jsonb_strip_nulls(jsonb_build_object('independent_pages', context->'independent_pages', 'unresolved_independent_pages', context->'unresolved_independent_pages')))".to_owned(),
				vec![
					Expr::value(context_json.clone()).into(),
					Expr::value(context_json).into(),
				],
			),
			(false, true) => SimpleExpr::CustomWithExpr(
				"((?::jsonb - 'independent_pages' - 'unresolved_independent_pages') || CASE WHEN (jsonb_typeof(context->'unresolved_independent_pages') = 'array' AND jsonb_array_length(context->'unresolved_independent_pages') > 0) OR EXISTS (SELECT 1 FROM jsonb_array_elements(COALESCE(context->'independent_pages', '[]'::jsonb)) AS elem WHERE jsonb_typeof(elem->0) = 'string') THEN jsonb_strip_nulls(jsonb_build_object('independent_pages', (SELECT jsonb_agg(elem) FROM (SELECT DISTINCT elem FROM (SELECT elem FROM jsonb_array_elements(COALESCE(context->'independent_pages', '[]'::jsonb)) AS elem WHERE jsonb_typeof(elem->0) <> 'string' UNION ALL SELECT elem FROM jsonb_array_elements(COALESCE(?::jsonb->'independent_pages', '[]'::jsonb)) AS elem) AS merged) AS dedup))) ELSE jsonb_strip_nulls(jsonb_build_object('independent_pages', context->'independent_pages', 'unresolved_independent_pages', context->'unresolved_independent_pages')) END)".to_owned(),
				vec![
					Expr::value(context_json.clone()).into(),
					Expr::value(context_json).into(),
				],
			),
			(false, false) => SimpleExpr::CustomWithExpr(
				"((?::jsonb - 'independent_pages' - 'unresolved_independent_pages') || jsonb_strip_nulls(jsonb_build_object('independent_pages', context->'independent_pages', 'unresolved_independent_pages', context->'unresolved_independent_pages')))".to_owned(),
				vec![Expr::value(context_json).into()],
			),
		};
		// A gateway Pause, Work Queue Judgment Hold fence, or Resume can commit
		// after the worker read pending. Keep control-owned recovery flags from
		// the locked row in either case.
		let mut update = Query::update();
		update
			.value_expr(Alias::new("context"), context)
			.value_expr(
				Alias::new("pending"),
				SimpleExpr::CustomWithExpr(
					"(CASE WHEN pending #>> '{recovery,queue_hold_fenced}' = 'true' THEN jsonb_set(CASE WHEN pending #>> '{recovery,egress_budget_paused}' = 'true' THEN jsonb_set(?::jsonb, '{recovery,egress_budget_paused}', 'true'::jsonb, true) ELSE ?::jsonb #- '{recovery,egress_budget_paused}' END, '{recovery,queue_hold_fenced}', 'true'::jsonb, true) ELSE (CASE WHEN pending #>> '{recovery,egress_budget_paused}' = 'true' THEN jsonb_set(?::jsonb, '{recovery,egress_budget_paused}', 'true'::jsonb, true) ELSE ?::jsonb #- '{recovery,egress_budget_paused}' END) #- '{recovery,queue_hold_fenced}' END)".to_owned(),
					vec![
						Expr::value(pending.clone()).into(),
						Expr::value(pending.clone()).into(),
						Expr::value(pending.clone()).into(),
						Expr::value(pending).into(),
					],
				),
			)
			.value_expr(Alias::new("step"), Expr::value(slot.step))
			.value_expr(
				Alias::new("causes"),
				SimpleExpr::CustomWithExpr(
					"((?::jsonb - 'unrecorded_calls') || jsonb_strip_nulls(jsonb_build_object('unrecorded_calls', causes->'unrecorded_calls')))".to_owned(),
					vec![Expr::value(serde_json::to_value(&slot.causes)?).into()],
				),
			)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value_expr(
				Alias::new("observed_input_seq"),
				Expr::value(slot.observed_input_seq),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.value_expr(
				Alias::new("lease_owner"),
				Expr::cust(if retain_lease { "lease_owner" } else { "NULL" }),
			)
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(match fence {
				RunFence::Worker(worker) => Expr::col("lease_owner")
					.eq(Expr::value(worker))
					.and(crate::apps::execution::models::RunLease::live(
						"task_executions",
					))
					.and(Expr::cust("pending->'tenant_deletion' IS NULL"))
					.and(
						Expr::value(effects.allow_cancelled)
							.or(Expr::col("control").ne(Expr::value("CANCELLED"))),
					),
				RunFence::TeamWait(revision) => Expr::col("lease_owner")
					.is_null()
					.and(Expr::col("revision").eq(Expr::value(revision)))
					.and(Expr::col("phase").eq(Expr::value(RunPhase::Waiting.as_str())))
					.and(Expr::col("control").ne(Expr::value("CANCELLED"))),
				// Settle Wait: no worker holds the Run, and only the Card
				// Writer ends it, fenced by WaitingState::Settle.request_id.
				RunFence::Settle(request_id) => {
					use reinhardt::query::IntoIden;
					let wait = |field: &str| {
						SimpleExpr::FunctionCall(
							"jsonb_extract_path_text".into_iden(),
							vec![
								Expr::col("pending").into(),
								Expr::value("data").into(),
								Expr::value(field).into(),
							],
						)
					};
					Expr::col("lease_owner")
						.is_null()
						.and(Expr::col("phase").eq(Expr::value(RunPhase::Waiting.as_str())))
						.and(wait("reason").eq(Expr::value("settle")))
						.and(wait("request_id").eq(Expr::value(request_id.to_string())))
				}
			});
		// Fence duplicate continuations even if both carry the same live worker token.
		if effects.event_kind == aidash_domain::run_state::RunEventKind::GoalCheckpoint {
			update.and_where(Expr::col("revision").eq(Expr::value(run.revision)));
		}
		let saved: Option<Run> = match end {
			Some(end) => {
				let ending = Ending {
					evidence: aidash_domain::settlement::AttemptEvidence {
						causes: Some(&slot.causes),
						completion: run.context.final_completion.as_deref(),
						declared: run.context.task_outcome.as_ref(),
						..Default::default()
					},
					message: run
						.context
						.final_completion
						.as_ref()
						.map(|completion| completion.message_id),
					..Default::default()
				};
				end.commit_in(tx.as_mut(), &ending, &mut update)
					.await?
					.map(|raw| raw.decode())
					.transpose()?
			}
			None => {
				update.value_expr(
					Alias::new("phase"),
					Expr::value(slot.state.phase().as_str()),
				);
				crate::database::lock_order::execute_built_row_update(
					tx.as_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					run.id,
					&mut update,
				)
				.await?
			}
		};
		let saved = saved.ok_or_else(|| Error::Conflict("worker lease lost".into()))?;
		if !retain_lease && let Some(worker) = worker {
			crate::apps::execution::models::RunLease::release(tx.as_mut(), run.id, worker).await?;
		}
		if matches!(effects.control, ControlEffect::Unchanged)
			&& (saved.phase().is_terminal() || saved.control == RunControl::Active)
		{
			if !matches!(effects.intervention, InterventionEffect::Keep) {
				wakes.extend(
					super::interventions::apply_effect(&mut **tx, saved.id, &effects.intervention)
						.await?,
				);
			} else {
				wakes.extend(
					super::interventions::transition(
						&mut **tx,
						saved.id,
						aidash_domain::intervention::Recovery::waiting(&saved.state),
						"",
					)
					.await?,
				);
			}
		}
		super::interventions::verify_wait_resolver(
			&mut **tx,
			&saved,
			self.deployment.as_str(),
			self.pool.dashboard_policy().is_some(),
		)
		.await?;
		if effects.event_kind
			== aidash_domain::run_state::RunEventKind::WaitingForExternalAgentAllowance
			&& let RunState::Waiting(wait) = &saved.state
			&& let WaitingState::ExternalAgentAllowance { resets_at, resume } = wait.as_ref()
			&& let Some(operation) = aidash_application::external_agent::allowance_operation(resume)
		{
			// One release then reaches this Run and every other user of the account.
			super::external_agent_profiles::await_allowance(
				tx.as_mut(),
				saved.id,
				operation,
				*resets_at,
			)
			.await?;
		}
		if effects.event_kind == aidash_domain::run_state::RunEventKind::Resumed
			&& let RunState::ToolCall(progress) = &saved.state
			&& let Some(operation) =
				aidash_application::external_agent::left_allowance_wait(progress)
		{
			// Until this commit the outage's end still has to wake the Run.
			super::external_agent_profiles::leave_allowance(tx.as_mut(), saved.id, operation)
				.await?;
		}
		let mut saved = saved;
		// The terminal port has closed the calls of a Run that ended.
		if effects.close_unrecorded_invocations && !saved.phase().is_terminal() {
			saved
				.causes
				.unrecorded_calls
				.extend(InvocationRecord::close_unrecorded(tx.as_mut(), saved.id, true).await?);
		}
		if effects.close_terminal_resources {
			super::subnodes::lock_for_end(tx, saved.id).await?;
			HumanRequestRecord::close_for_run(tx.as_mut(), saved.id).await?;
			crate::authorization::execution::conductor::journal::record_run_ended_in(
				&mut **tx,
				saved.id,
				saved.task_id,
				saved.phase(),
			)
			.await?;
			crate::apps::workspaces::repositories::conducted::stop_received(
				tx.as_mut(),
				self,
				&saved.metadata(),
				saved.phase(),
			)
			.await?;
		}
		if effects.detach_outages {
			super::outages::detach(tx.as_mut(), saved.id).await?;
		}
		super::context_journal::append(tx, run.id, &safe_context, saved.phase().is_terminal())
			.await?;
		let closed = match effects.inference_close {
			InferenceCloseEffect::Accepted => {
				crate::apps::execution::repositories::inference::close_pending(
					tx.as_mut(),
					self.deployment.as_str(),
					run.id,
					Some(aidash_domain::provider::progress::ProgressOutcome::Accepted),
				)
				.await?;
				Vec::new()
			}
			InferenceCloseEffect::Orphaned => {
				crate::apps::execution::repositories::inference::close_pending(
					tx.as_mut(),
					self.deployment.as_str(),
					run.id,
					None,
				)
				.await?
			}
			InferenceCloseEffect::Keep => Vec::new(),
		};
		let mut data = json!({"run_id":saved.id,"task_id":saved.task_id,"thread_id":saved.thread_id,"agent_id":saved.agent_id,"phase":saved.phase(),"step":saved.step,"causes":saved.causes.listed(),"context_usage":saved.context.usage});
		if matches!(fence, RunFence::Settle(_)) {
			data["settled_by"] = json!("card_writer");
		}
		match effects.event_payload {
			EventPayload::SemanticDegraded => {
				if let Some(degraded) = run.recovery.degraded.recent.last() {
					data["cause"] = serde_json::to_value(degraded.cause)?;
				}
			}
			EventPayload::PluginToolsPinned => {
				data["skipped"] = serde_json::to_value(
					run.context
						.plugin_tools
						.as_ref()
						.map(aidash_domain::agent_plugin::PluginTools::skipped)
						.unwrap_or_default(),
				)?;
			}
			EventPayload::None => {}
		}
		if effects.close_terminal_resources && effects.cancel_subnodes {
			self.subnode_control_in(
				tx,
				saved.id,
				RunControlAction::Cancel,
				ControlSource::System,
				Some("creator_cancelled"),
			)
			.await?;
		}
		self.run_event(
			tx,
			run.id,
			(run.is_local(self.deployment.as_str())).then_some(run.thread_id),
			effects.event_kind.as_str(),
			data,
		)
		.await?;
		Ok((saved, closed, wakes))
	}
	pub async fn release_lease(&self, scope: &TenancyScope, id: Uuid, worker: Uuid) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						RunRecord::release_worker(tx.as_mut(), id, worker).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub(crate) async fn outage_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
		outage_id: &str,
		now: chrono::DateTime<chrono::Utc>,
	) -> Result<aidash_application::ports::activation::OutageTurn> {
		use reinhardt::query::{PostgresQueryBuilder, QueryStatementBuilder};
		let (sql, values) = super::outages::turn_query(outage_id).build(PostgresQueryBuilder);
		let values = reinhardt::db::orm::execution::convert_values(values);
		let row = self
			.pool
			.atomic_with(outside, scope, async |tx| {
				Ok(tx.fetch_optional(&sql, values).await?)
			})
			.await?;
		super::outages::turn(row, run, now)
	}
	/// A previous worker obtained a response but could not commit acceptance.
	/// A sweep may have closed its display stream as lease_lost. Neither that
	/// bookkeeping nor a database retry authorizes another charge (ADR 0233).
	pub(super) async fn hold_unaccepted_response(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		worker: Uuid,
		attempt: Uuid,
		included: i64,
	) -> Result<bool> {
		use aidash_application::recovery::Pause;
		let scope = self.run_tenancy_with(outside, run.id).await?;
		let safe_to_retry = self
			.pool
			.scoped_with(outside, &scope, async |tx| {
				if InputRecord::newer_than(tx.as_mut(), run.id, included).await? {
					return Ok(true);
				}
				// A replacement lease can turn dispatched usage into unknown
				// before the original worker reports its bill. Require affirmative
				// evidence that this attempt no longer needs response settlement.
				let released = Query::select()
					.expr(Expr::value(1_i64))
					.from("inference_usage")
					.inner_join(
						"inference_attempts",
						Expr::col(("inference_attempts", "id"))
							.equals(("inference_usage", "attempt_id")),
					)
					.and_where(Expr::col(("inference_usage", "run_id")).eq(Expr::value(run.id)))
					.and_where(
						Expr::col(("inference_usage", "attempt_id")).eq(Expr::value(attempt)),
					)
					.and_where(Expr::col(("inference_usage", "purpose")).eq("main"))
					.and_where(
						Expr::col(("inference_usage", "outcome"))
							.eq("rejected")
							.or(Expr::col(("inference_attempts", "outcome")).eq("discarded"))
							.or(Expr::col(("inference_attempts", "outcome"))
								.eq("interrupted")
								.and(Expr::col(("inference_attempts", "reason")).ne("lease_lost"))),
					)
					.to_owned();
				crate::database::native::query_scalar::<bool>(
					&Query::select()
						.expr(Expr::exists(released))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(tx.as_mut())
				.await
			})
			.await?;
		if safe_to_retry {
			return Ok(false);
		}
		let pause = Pause::OperatorNeeded;
		// Consume the fence only when the Intervention commits under the new lease.
		// An explicit Resume can then authorize another attempt.
		let reason = "A model request has no saved response. Check its usage before resuming, as another request may incur a second charge.";
		self.pause_for_execution_reason(
			run,
			worker,
			reason,
			(pause.kind(), pause.event()),
			None,
			Some(PauseAction::UnacceptedResponse),
		)
		.await?;
		Ok(true)
	}

	pub(crate) async fn pause_for_execution(
		&self,
		run: impl Into<RunMetadata>,
		worker: Uuid,
		reason: &str,
		pause: aidash_application::recovery::Pause,
		refusal: Option<&aidash_domain::tool::AuthorityRefusal>,
	) -> Result<()> {
		let (reason, recovery) = match pause {
			aidash_application::recovery::Pause::AccountSuspended(epoch) => (
				"account_suspended",
				Some(json!({"account_suspension_epoch":epoch})),
			),
			// The retries are spent; a resume starts a new set of them.
			aidash_application::recovery::Pause::OperatorNeeded => {
				(reason, Some(json!({"retry":null})))
			}
			_ => (reason, None),
		};
		self.pause_for_execution_reason(
			run,
			worker,
			reason,
			(pause.kind(), pause.event()),
			recovery,
			refusal.map(PauseAction::Refusal),
		)
		.await
	}
	pub(crate) async fn cancel_execution(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
	) -> Result<()> {
		self.cancel_owned_execution(scope, &run.metadata(), worker)
			.await
	}
	/// Terminal cleanup needs the durable owner and lease, never live Node admission
	/// or decoding the canceled agent's potentially newer execution state.
	pub(crate) async fn cancel_owned_execution(
		&self,
		scope: &TenancyScope,
		run: &RunMetadata,
		worker: Uuid,
	) -> Result<()> {
		crate::database::contention::operation(
			"cancel",
			self.cancel_owned_unlabelled(scope, run, worker),
		)
		.await
	}
	async fn cancel_owned_unlabelled(
		&self,
		scope: &TenancyScope,
		run: &RunMetadata,
		worker: Uuid,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let run_id = run.id;
		let run = run.clone();
		let (wakes, closed) = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
		crate::transactions::gate::read_in(tx).await?;
		RunRecord::worker_context(tx.as_mut()).await?;
		// A remote Run has no local Home Task. Its admitted-message
		// fences remain the responsibility of the Home.
		let local = if run.is_local(store.deployment.as_str()) {
			let card = settlement::lock_card(tx, run.task_id).await?;
			let task = finalization::task(tx, run.task_id).await?;
			if task.thread_id != run.thread_id {
				return Err(Error::Conflict("worker lease lost".into()));
			}
			finalization::run_inboxes(tx, task.id).await?;
			Some((card, task))
		} else {
			None
		};
		let valid: Option<Uuid> = {
			let mut run_query = reinhardt::query::Query::select()
				;
			run_query
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("id")),
				))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
				.and_where(crate::apps::execution::models::RunLease::live_now(
					"task_executions",
				))
				.and_where(Expr::col("control").eq(Expr::value("CANCELLED")))
				.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
				;
			crate::database::contention::row(
				"task_executions",
				run.id,
				crate::database::lock_order::scalar_optional(
tx.as_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(run.id)],
					crate::database::lock_order::LockMode::Update,
					Some(crate::database::lock_order::NonBlocking::Nowait),
					run_query,
				),
			)
			.await?
		};
		if valid.is_none() {
			return Err(Error::Conflict("worker lease lost".into()));
		}
		// Before the first event below; see `lock_end`.
		super::subnodes::lock_for_end(tx, run.id).await?;
		if let Some((_, task)) = &local
			&& !task.status.is_terminal()
		{
			finalization::after_runs(tx, task).await?;
		} else {
			super::tools::script::settlement::task_ended(tx.as_mut(), run.task_id).await?;
		}
		HumanRequestRecord::close_for_run(tx.as_mut(), run.id).await?;
		let saved: crate::domain::run_state::RawRun = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **tx)
		.await?;
		if aidash_domain::federation::execution::settlement::has_saved_continuation(&saved) {
			let captured: bool = crate::database::native::query_scalar(
				&Query::select()
					.expr(Expr::exists(
						Query::select()
							.expr(Expr::value(1_i32))
							.from(Alias::new("node_cancellation_jobs"))
							.and_where(Expr::col("kind").eq("run"))
							.and_where(Expr::col("work_id").eq(Expr::value(run.id)))
							.and_where(
								Expr::col("tenant").in_subquery(
									Query::select()
										.column(Alias::new("tenant"))
										.from(Alias::new("task_executions"))
										.and_where(Expr::col("id").eq(Expr::value(run.id)))
										.to_owned(),
								),
							)
							.to_owned(),
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **tx)
			.await?;
			if captured {
				return Err(Error::Conflict(
					"saved Node execution settlement is pending".into(),
				));
			}
		}
		// A could_not the Agent declared before the cancel decides how the Task
		// ends; the cancel is only recorded (#1848, hole 2).
		let declared = saved
			.decode()
			.ok()
			.and_then(|saved| saved.context.task_outcome)
			.filter(|declared| declared.outcome == aidash_domain::goal::TaskOutcome::CouldNot);
		let phase = if let Some((card, task)) = local {
			let mut phase = match task.status {
				crate::domain::TaskStatus::Completed => "COMPLETED",
				crate::domain::TaskStatus::Failed => "FAILED",
				_ => "CANCELLED",
			};
			if !matches!(
				task.status,
				crate::domain::TaskStatus::Completed
					| crate::domain::TaskStatus::Failed
					| crate::domain::TaskStatus::Cancelled
					| crate::domain::TaskStatus::Abandoned
			) {
				if declared.is_some() {
					phase = "FAILED";
				}
				let status = if declared.is_some() {
					TaskStatus::Failed
				} else {
					TaskStatus::Cancelled
				};
				let mut update = Query::update();
				update
					.value_expr(
						Alias::new("outcome"),
						Expr::value(declared.as_ref().map(|d| d.outcome.as_str())),
					)
					.value_expr(
						Alias::new("outcome_reason"),
						Expr::value(declared.as_ref().and_then(|d| d.reason.clone())),
					)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.and_where(Expr::col("id").eq(Expr::value(run.task_id)));
				let attempt = terminal_port::attempt_in(tx.as_mut(), &task, Some(run.id)).await?;
				let ending = Ending {
					evidence: aidash_domain::settlement::AttemptEvidence {
						declared: declared.as_ref(),
						..Default::default()
					},
					..Default::default()
				};
				let mut task = terminal_port::end_task_in(
					tx.as_mut(),
					&task,
					attempt,
					status,
					&ending,
					&mut update,
				)
				.await?
				.ok_or_else(|| Error::Conflict("task unavailable".into()))?;
				super::task_pods::stint::park_pending(tx, &task).await?;
				super::completion_reviews::retire_for_run(tx.as_mut(), run_id, "Run cancelled")
					.await?;
				settlement::failed(
					&store,
					tx,
					card,
					&mut task,
					Some(run.id),
					Some(
						declared
							.as_ref()
							.and_then(|d| d.reason.as_deref())
							.unwrap_or("cancelled"),
					),
				)
				.await?;
				store.event(tx, Some(run.thread_id), "task.updated", json!(task))
					.await?;
				store.propagate_item_terminal(tx, &task).await?;
			}
			phase
		} else {
			"CANCELLED"
		};

		let end = terminal_port::run_end_in(
			tx.as_mut(),
			run.id,
			match phase {
				"COMPLETED" => RunPhase::Completed,
				"FAILED" => RunPhase::Failed,
				_ => RunPhase::Cancelled,
			},
		)
		.await?;
		let run_phase = end.phase();

		use aidash_domain::run_state::{TerminalCause, TerminalKind};
		let mut causes = saved.causes.clone();
		causes.current_wait = None;
		if run_phase == RunPhase::Completed {
			causes.terminal_cause = None;
		} else {
			let fallback = if run_phase == RunPhase::Failed {
				TerminalKind::HarnessFailure
			} else {
				TerminalKind::Cancelled
			};
			causes.end(
				TerminalCause::declared(declared.as_ref())
					.unwrap_or_else(|| TerminalCause::new(fallback)),
			);
		}

		{
			let mut update = Query::update();
			update
				.value_expr(
					Alias::new("pending"),
					Expr::value(crate::domain::run_state::encode(
						&terminal_port::ended_state(run_phase)?,
						&RecoveryState::default(),
					)?),
				)
				// The recovered calls were just added to the row.
				.value_expr(
					Alias::new("causes"),
					SimpleExpr::CustomWithExpr(
						"((?::jsonb - 'unrecorded_calls') || jsonb_strip_nulls(jsonb_build_object('unrecorded_calls', causes->'unrecorded_calls')))".to_owned(),
						vec![Expr::value(serde_json::to_value(&causes)?).into()],
					),
				)
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
				.value_expr(Alias::new("lease_owner"), Expr::cust("NULL"))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
				.and_where(crate::apps::execution::models::RunLease::live_now(
					"task_executions",
				))
				.and_where(Expr::col("control").eq(Expr::value("CANCELLED")));
			let ending = Ending {
				evidence: aidash_domain::settlement::AttemptEvidence {
					causes: Some(&causes),
					declared: declared.as_ref(),
					..Default::default()
				},
				..Default::default()
			};
			if end
				.commit_in(tx.as_mut(), &ending, &mut update)
				.await?
				.is_none()
			{
				return Err(Error::Conflict("worker lease lost".into()));
			}
			crate::apps::execution::models::RunLease::release(tx.as_mut(), run.id, worker).await?;
		};
		let wakes = super::interventions::transition(
			&mut **tx,
			run.id,
			aidash_domain::intervention::Recovery::Automatic,
			"",
		)
		.await?;
		crate::authorization::execution::conductor::journal::record_run_ended_in(
			&mut **tx,
			run.id,
			run.task_id,
			run_phase,
		)
		.await?;
		store.run_event(
			tx,
			run.id,
			run.is_local(store.deployment.as_str())
				.then_some(run.thread_id),
			if run_phase == RunPhase::Cancelled {
				"execution.cancelled"
			} else {
				"execution.reconciled"
			},
			json!({"run_id":run.id,"task_id":run.task_id}),
		)
		.await?;
		// A completed creator leaves its Subnodes in place (#1012).
		if run_phase != RunPhase::Completed {
			store.subnode_control_in(
				tx,
				run.id,
				RunControlAction::Cancel,
				ControlSource::System,
				Some("creator_cancelled"),
			)
			.await?;
		}
		let closed = crate::apps::execution::repositories::inference::close_pending(
			tx.as_mut(),
			store.deployment.as_str(),
			run.id,
			None,
		)
		.await?;
						Ok((wakes, closed))
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		wakes.deliver(self);
		crate::apps::execution::repositories::inference::record_interruptions(&closed);
		self.close_plugin_sessions_soon(run_id);
		Ok(())
	}

	/// Call only after releasing the step lease or committing the control write.
	/// Export browser state first (ADR 0164). The stdio stop ends every MCP
	/// session for the Run, including the browser supervisor.
	pub(crate) async fn close_run_sessions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) {
		use aidash_application::ports::tools::PluginSessions;
		self.browser_sessions.close(outside, run).await;
		self.plugin_sessions.close(outside, run).await;
		self.stdio_sessions.close(outside, run).await;
	}

	/// Ends the Run's MCP sessions with its plugin servers without making the caller wait for
	/// them. A Run that pauses, fails, expires or is cancelled may not reach the harness's close, and
	/// a session closed too early reopens on the next call.
	fn close_plugin_sessions_soon(&self, run: Uuid) {
		let store = self.clone();
		let _ = crate::database::provider_io::spawn_detached_under(
			self.run_drains.service_slot("plugin_session_close"),
			async move {
				let _ = crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move {
						store.close_run_sessions(outside, run).await;
					})
				})
				.await;
			},
		);
	}

	/// Release retained sessions only after the caller's control transaction has committed.
	pub(crate) fn run_control_committed(&self, run: Uuid, control: RunControl) {
		if control == RunControl::Paused {
			self.close_plugin_sessions_soon(run);
		}
	}

	pub async fn control(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		action: RunControlAction,
	) -> Result<RunInspection> {
		let store = self.clone();
		let scope = scope.clone();
		let (run, wakes) = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::apps::execution::models::subnode_journal::batch::transaction_with!(
					outside,
					&store.pool,
					&scope,
					async |tx| {
						store
							.control_in_as_with_recompaction_wakes(
								tx,
								id,
								action,
								ControlSource::Tenant,
								None,
							)
							.await
					},
				)
				.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		wakes.deliver(self);
		self.run_control_committed(run.id, run.control);
		Ok(run)
	}

	pub(crate) async fn control_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		action: RunControlAction,
	) -> Result<RunInspection> {
		self.control_in_executor(&mut **tx, id, action).await
	}

	/// The same ledger/CAS/event owner for lifecycle transactions.
	pub(crate) async fn control_in_executor(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
	) -> Result<RunInspection> {
		self.control_in_as(tx, id, action, ControlSource::Tenant)
			.await
	}

	pub(crate) async fn recompact_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		pause_id: Uuid,
	) -> Result<RunInspection> {
		self.recompact_in_executor(&mut **tx, id, pause_id).await
	}

	pub(crate) async fn recompact_in_executor(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		pause_id: Uuid,
	) -> Result<RunInspection> {
		self.control_in_as_with_recompaction(
			tx,
			id,
			RunControlAction::Resume,
			ControlSource::Tenant,
			Some(pause_id),
		)
		.await
	}

	/// Applies a control decision and records who made it: the control revision
	/// increases and the control source is replaced, even when control itself
	/// keeps its value (a Safety Stop of an already paused Run).
	pub(crate) async fn control_in_as(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
	) -> Result<RunInspection> {
		self.control_in_as_with_recompaction(tx, id, action, source, None)
			.await
	}

	async fn control_in_as_with_recompaction(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
		manual_recompaction: Option<Uuid>,
	) -> Result<RunInspection> {
		let (run, wakes) = self
			.control_in_as_with_recompaction_wakes(tx, id, action, source, manual_recompaction)
			.await?;
		// Callers owning an outer transaction executor rely on Card Writer's
		// 5-second sweep when they do not collect PostCommitWakes directly.
		wakes.defer_to_sweep();
		Ok(run)
	}

	async fn control_in_as_with_recompaction_wakes(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
		manual_recompaction: Option<Uuid>,
	) -> Result<(RunInspection, super::interventions::PostCommitWakes)> {
		// A cancelled Conductor Run closes the Work Queues of the teams it
		// conducts first, taking their Thread locks in the Conductor's order
		// (Thread before Run) (#1396), applying Stop::Parent effects inside tx.
		if action == RunControlAction::Cancel {
			Box::pin(
				crate::authorization::execution::conductor::stops::close_for_cancelled_run(
					tx, self, id,
				),
			)
			.await?;
		}
		// Finish locking the cascade before `execution.control` takes the
		// event lock. Descendant updates below use the single-Run control path
		// and never cascade manual recompaction grants.
		let (cascade, reason) = match action {
			RunControlAction::Cancel => {
				super::subnodes::lock_for_end(tx, id).await?;
				let reason = if source == ControlSource::DeploymentAdministrator {
					"safety_stop"
				} else {
					"creator_cancelled"
				};
				(true, Some(reason))
			}
			RunControlAction::Pause if source == ControlSource::DeploymentAdministrator => {
				super::subnodes::lock_for_end(tx, id).await?;
				(true, None)
			}
			RunControlAction::Resume => (super::subnodes::lock_for_resume(tx, id).await?, None),
			RunControlAction::Pause => (false, None),
		};
		let (run, wakes) = self
			.control_one_in_as_with_recompaction(tx, id, action, source, manual_recompaction)
			.await?;
		if cascade {
			self.subnode_control_in(tx, id, action, source, reason)
				.await?;
		}
		Ok((run, wakes))
	}

	pub(crate) async fn control_one_in_as(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
	) -> Result<RunInspection> {
		let (run, wakes) = self
			.control_one_in_as_with_wakes(tx, id, action, source)
			.await?;
		wakes.defer_to_sweep();
		Ok(run)
	}

	pub(crate) async fn control_one_in_as_with_wakes(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
	) -> Result<(RunInspection, super::interventions::PostCommitWakes)> {
		self.control_one_in_as_with_recompaction(tx, id, action, source, None)
			.await
	}

	async fn control_one_in_as_with_recompaction(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		action: RunControlAction,
		source: ControlSource,
		manual_recompaction: Option<Uuid>,
	) -> Result<(RunInspection, super::interventions::PostCommitWakes)> {
		if manual_recompaction.is_some()
			&& (action != RunControlAction::Resume || source != ControlSource::Tenant)
		{
			return Err(Error::Invalid(
				"manual recompaction requires a Tenant resume".into(),
			));
		}
		// Every control write takes this lock first, so the Safety Stop it reads
		// is the one its UPDATE below replaces (ADR 0101).
		let mut held = Query::select();
		held.columns(["control", "control_source"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let held = crate::database::lock_order::query_optional(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			None,
			held,
			None,
		)
		.await?;
		if let Some(held) = held {
			let (held, held_by): (String, String) =
				(held.try_get("control")?, held.try_get("control_source")?);
			aidash_domain::run_state::keep_safety_stop(
				held.try_into()?,
				held_by.try_into()?,
				None,
				action,
				source,
			)?;
		}
		let control = action.control();
		let mut resume = aidash_domain::run_state::ResumeUpdate::default();
		if action == RunControlAction::Resume {
			let raw_row = {
				let mut run_query = reinhardt::query::Query::select();
				run_query
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(reinhardt::query::Alias::new("task_executions"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
				crate::database::lock_order::query_one(
					tx,
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(id)],
					crate::database::lock_order::LockMode::NoKeyUpdate,
					None,
					run_query,
				)
				.await?
			};
			let raw: RawRun = crate::database::Record::decode(&raw_row)?;
			resume = raw.resume_update(manual_recompaction)?;
			if manual_recompaction.is_some() && resume.pending.is_none() {
				return Err(Error::Conflict(
					"run is not paused for manual recompaction".into(),
				));
			}
		}
		use aidash_domain::run_state::ResumeWait;
		let causes = match resume.wait {
			ResumeWait::Clear => Expr::cust("causes - 'current_wait'").into(),
			ResumeWait::Restore(wait) => SimpleExpr::CustomWithExpr(
				"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".to_owned(),
				vec![Expr::value(serde_json::to_value(wait)?).into()],
			),
			ResumeWait::Keep if control == RunControl::Paused => Expr::cust(
				"CASE WHEN causes->'current_wait'->>'kind' = 'identity_status' THEN causes - 'current_wait' ELSE causes END",
			).into(),
			ResumeWait::Keep => Expr::col(Alias::new("causes")).into(),
		};
		// Control-plane updates are emitted by upgraded code and must remain
		// available while a pre-upgrade worker lease is fenced by run_inputs.
		crate::database::native::query_scalar::<String>(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust(
					"set_config('aidash.input_ledger_worker', 'true', true)",
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let r_row = crate::database::lock_order::execute_update_returning_optional(tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			|update| {
				update.value_expr(reinhardt::query::Alias::new("pending"), SimpleExpr::CustomWithExpr("(COALESCE(?::jsonb, pending))".to_owned(), vec![Expr::value(resume.pending).into()],
						),
					).value_expr(reinhardt::query::Alias::new("control"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(control.as_str()).into()],
						),
					).value_expr(reinhardt::query::Alias::new("causes"), causes,
					).value_expr(reinhardt::query::Alias::new("revision"), reinhardt::query::Expr::cust("revision + 1"),
					).value_expr(reinhardt::query::Alias::new("control_revision"), reinhardt::query::Expr::cust("control_revision + 1"),
					).value_expr(reinhardt::query::Alias::new("control_source"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(source.as_str()).into()],
						),
					).value_expr(reinhardt::query::Alias::new("updated_at"), reinhardt::query::Expr::cust("CURRENT_TIMESTAMP"),
					)
				.and_where(SimpleExpr::CustomWithExpr("(id = ? AND NOT phase IN ('COMPLETED', 'FAILED', 'CANCELLED') AND control <> 'CANCELLED')".to_owned(), vec![Expr::value(id).into()],
					))
				.returning_all()
				;
			},
		)
		.await? .ok_or_else(|| {
			Error::Conflict("run is terminal or cancellation is already requested".into())
		})?;
		let r: RawRun = crate::database::Record::decode(&r_row)?;
		use aidash_domain::intervention::{Kind, Recovery};
		let decision = match action {
			RunControlAction::Pause => Recovery::NeedsDecision(match source {
				ControlSource::DeploymentAdministrator => Kind::SafetyStop,
				ControlSource::Tenant => Kind::ManualPause,
				ControlSource::System => Kind::BudgetStop,
			}),
			RunControlAction::Resume => {
				let (state, _) =
					aidash_domain::run_state::decode(r.metadata.phase, r.pending.clone())?;
				super::interventions::verify_wait_backing(
					tx,
					id,
					&state,
					r.is_local(self.deployment.as_str()),
				)
				.await?;
				Recovery::waiting(&state)
			}
			RunControlAction::Cancel => Recovery::Automatic,
		};
		let wakes = super::interventions::transition(tx, id, decision, "").await?;
		if action != RunControlAction::Resume {
			super::outages::detach(tx, id).await?;
		}
		if action == RunControlAction::Cancel {
			HumanRequestRecord::close_for_run(tx, id).await?;
			crate::apps::workspaces::repositories::conducted::stop_received(
				tx,
				self,
				&r.metadata,
				RunPhase::Cancelled,
			)
			.await?;
			crate::apps::execution::repositories::live_previews::mark_stopped_for_run(
				tx,
				id,
				aidash_domain::preview::live::StopReason::RunCancelled,
			)
			.await?;
		}
		let thread =
			(r.metadata.is_local(self.deployment.as_str())).then_some(r.metadata.thread_id);
		if let Some(reason) = resume.semantic_retry {
			// An authorized manual retry of a semantic pause opens the Run's next
			// Retry Cycle, so its memory operations get a fresh retry ledger while
			// keeping their operation IDs and durable budgets (ADR 0057).
			let cycle_row = crate::database::lock_order::execute_update_returning_optional(
				tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				|update| {
					update
						.value_expr(
							Alias::new("semantic_retry_cycle"),
							Expr::col(Alias::new("semantic_retry_cycle")).add(Expr::value(1_i32)),
						)
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
						.returning([Alias::new("semantic_retry_cycle")]);
				},
			)
			.await?
			.ok_or_else(|| Error::NotFound("run".into()))?;
			let cycle: i32 = cycle_row.try_get("semantic_retry_cycle")?;
			event_records::append_run(
				tx,
				id,
				thread,
				"semantic.manual_retry",
				json!({"run_id":id,"cycle":cycle,"cause":reason,"reason":"authorized_resume"}),
			)
			.await?;
		}
		if let Some(pause_id) = manual_recompaction {
			event_records::append_run(
				tx,
				id,
				thread,
				"execution.manual_recompaction",
				json!({"run_id":id,"pause_id":pause_id}),
			)
			.await?;
		}
		event_records::append_run(
			tx,
			id,
			thread,
			"execution.control",
			// Only a decision of someone other than the Tenant names its source.
			if source == ControlSource::Tenant {
				json!({"run_id":id,"action":action})
			} else {
				json!({"run_id":id,"action":action,"source":source})
			},
		)
		.await?;
		Ok((r.inspect(), wakes))
	}

	/// Durably pause an active, unleased waiting sibling Run (`TaskWait`/`Timer`)
	/// under an already-held `NoKeyUpdate` lock before `JudgmentHold` releases
	/// the item's Work Queue slot (ADR 0238 acceptance #8, ADR 0231).
	pub(crate) async fn fence_image_hold_sibling_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		detail: &str,
	) -> Result<super::interventions::PostCommitWakes> {
		crate::database::native::query_scalar::<String>(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust(
					"set_config('aidash.input_ledger_worker', 'true', true)",
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let current_wait = serde_json::to_value(aidash_domain::run_state::CurrentWait {
			kind: aidash_domain::run_state::WaitKind::Person,
			detail: detail.to_owned(),
		})?;
		let row = crate::database::lock_order::execute_update_returning_optional(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			|update| {
				update
					.value(Alias::new("control"), "PAUSED")
					.value(Alias::new("control_source"), ControlSource::System.as_str())
					.value_expr(
						Alias::new("pending"),
						Expr::cust(
							"jsonb_set(COALESCE(pending, '{}'::jsonb), '{recovery}', COALESCE(pending->'recovery', '{}'::jsonb) || '{\"queue_hold_fenced\":true}'::jsonb, true)",
						),
					)
					.value_expr(
						Alias::new("causes"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".to_owned(),
							vec![Expr::value(current_wait).into()],
						),
					)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.value_expr(
						Alias::new("control_revision"),
						Expr::col("control_revision").add(Expr::value(1_i64)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("phase").eq("WAITING"))
					.and_where(Expr::col("control").eq("ACTIVE"))
					.and_where(Expr::col("lease_owner").is_null())
					.returning_all();
			},
		)
		.await?
		.ok_or_else(|| {
			Error::Conflict("waiting sibling Run changed before image-hold fence".into())
		})?;
		let saved: Run = crate::database::Record::decode(&row)?;
		let wakes = super::interventions::transition(
			&mut *tx,
			id,
			aidash_domain::intervention::Recovery::NeedsDecision(
				aidash_domain::intervention::Kind::MediaRoute,
			),
			detail,
		)
		.await?;
		super::outages::detach(&mut *tx, id).await?;
		super::interventions::verify_wait_resolver(
			&mut *tx,
			&saved,
			self.deployment.as_str(),
			self.pool.dashboard_policy().is_some(),
		)
		.await?;
		Ok(wakes)
	}

	/// Mark an already-paused Run of a held Work Queue attempt as
	/// `queue_hold_fenced` under an already-held `NoKeyUpdate` lock so ordinary
	/// Run `Resume` cannot reactivate it without item readmission / migration.
	pub(crate) async fn mark_image_hold_fenced_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<()> {
		crate::database::native::query_scalar::<String>(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust(
					"set_config('aidash.input_ledger_worker', 'true', true)",
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let changed = crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						Alias::new("pending"),
						Expr::cust(
							"jsonb_set(COALESCE(pending, '{}'::jsonb), '{recovery}', COALESCE(pending->'recovery', '{}'::jsonb) || '{\"queue_hold_fenced\":true}'::jsonb, true)",
						),
					)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("control").eq("PAUSED"))
					.and_where(Expr::col("lease_owner").is_null());
			},
		)
		.await?;
		if changed != 1 {
			return Err(Error::Conflict(
				"paused Run changed before image-hold fence".into(),
			));
		}
		Ok(())
	}

	/// Run the cascade in the creator's transaction after locking the creator.
	pub(crate) async fn subnode_control_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		creator: Uuid,
		action: RunControlAction,
		source: ControlSource,
		reason: Option<&str>,
	) -> Result<()> {
		let reason = reason
			.map(|reason| serde_json::from_value(serde_json::Value::String(reason.into())))
			.transpose()?;
		aidash_application::subnodes::control_for_creator(
			&mut super::subnodes::Cascade { store: self, tx },
			creator,
			action,
			source,
			reason,
		)
		.await
		.map_err(Into::into)
	}

	async fn local_human_request_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		// The Run comes before its Subnode (ADR 0256), but an ended Subnode
		// refuses as Forbidden ahead of the Run's own end.
		let active = HumanRequestRecord::require_active_run(&mut *tx, run.id).await;
		if matches!(&active, Ok(()) | Err(Error::Conflict(_))) {
			super::subnodes::require_writable(&mut *tx, run.thread_id).await?;
		}
		active?;
		self.human_request_in(&mut *tx, run, kind, prompt, key)
			.await
	}
	pub async fn human_request(
		&self,
		scope: &TenancyScope,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let kind = kind.to_owned();
		let prompt = prompt.to_owned();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store
							.local_human_request_in(tx.as_mut(), &run, &kind, &prompt, &key)
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub(crate) async fn cache_home_human(
		&self,
		scope: &TenancyScope,
		run: &Run,
		request: &HumanRequest,
		key: &str,
	) -> Result<()> {
		if request.run_id != run.id || request.thread_id != run.thread_id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let request = request.clone();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let (cached, created) =
							HumanRequestRecord::admit_home(tx.as_mut(), &request, &key).await?;
						human_interaction::validate_replay(
							&cached,
							&run,
							&request.kind,
							&request.prompt,
						)?;
						if cached.id != request.id {
							return Err(Error::Conflict(
								"Home human request identity changed".into(),
							));
						}
						if created {
							event_records::append(
								tx.as_mut(),
								None,
								"human.requested",
								json!(request),
							)
							.await?;
						}
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	/// This request also transfers responsibility for completion to the
	/// worker. Keep recognizing it after the answer, until the Task ends.
	pub(crate) async fn member_review(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Option<Uuid>> {
		use reinhardt::db::orm::Model as _;
		Ok(HumanRequestRecord::objects()
			.filter(
				HumanRequestRecord::field_request_key().eq(format!("team-settled:{run}:children")),
			)
			.all_with_executor(tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.filter(|row| row.run_id() == run)
			.map(|row| row.id))
	}

	fn install_member_review(run: &mut Run, request_id: Uuid) {
		let RunState::Waiting(wait) = &mut run.state else {
			return;
		};
		let WaitingState::TaskWait { resume, .. } = wait.as_mut() else {
			return;
		};
		// The action is already committed. Supply a wake receipt so the
		// suspended tool adopts its invocation instead of parking again.
		if let ResumeState::ToolCall(tool) = resume {
			tool.wait_result = Some(json!({"reason":"human_answer","changes":[],"has_more":false}));
		}
		**wait = WaitingState::Human {
			request_id,
			answer_by: None,
			resume: resume.clone(),
		};
		run.recovery.team_wait = false;
		run.recovery.team_tasks.clear();
		run.recovery.wait_continuation = None;
	}

	pub(crate) async fn request_member_review(
		&self,
		tx: &mut crate::database::native::Transaction,
		task: Uuid,
		id: Uuid,
	) -> Result<()> {
		let mut run = InputRecord::late_run(&mut **tx, id).await?;
		if run.task_id != task || run.phase().is_terminal() || run.control == RunControl::Cancelled
		{
			return Ok(());
		}
		let request = self.human_request_in(
			&mut **tx, &run, "INFORMATION_REQUEST",
			"Please review the subtasks before this Task can finish. Assign or resolve any outstanding work, then answer this request to continue, or cancel the parent Task.",
			&format!("team-settled:{id}:children"),
		).await?;
		if run.lease_owner.is_none()
			&& run.recovery.team_wait
			&& matches!(&run.state, RunState::Waiting(w) if matches!(**w, WaitingState::TaskWait { .. }))
		{
			RunRecord::worker_context(tx.as_mut()).await?;
			Self::install_member_review(&mut run, request.id);
			let (_, _, wakes) = self
				.save_run_fenced(
					tx,
					&run,
					RunFence::TeamWait(run.revision),
					aidash_domain::run_state::RunEventKind::Waiting,
				)
				.await?;
			wakes.defer_to_sweep();
		}
		Ok(())
	}

	pub(crate) async fn human_request_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		if kind == aidash_domain::setting_requests::KIND {
			if !aidash_domain::setting_requests::is_tenant_configurator(&run.agent_id)
				|| !run.is_local(self.deployment.as_str())
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			serde_json::from_str::<aidash_domain::setting_requests::Form>(prompt)?.validate()?;
		} else {
			human_interaction::validate_request(kind, prompt, run.id)?;
		}
		let (request, created) =
			HumanRequestRecord::admit(tx, run.thread_id, run.id, kind, prompt, key, None).await?;
		human_interaction::validate_replay(&request, run, kind, prompt)?;
		if created {
			event_records::append_run(
				tx,
				run.id,
				(run.is_local(self.deployment.as_str())).then_some(run.thread_id),
				"human.requested",
				json!(request),
			)
			.await?;
		}
		Ok(request)
	}

	pub(crate) async fn reconciliation_request(
		&self,
		scope: &TenancyScope,
		run: &mut Run,
		worker: Uuid,
		key: &str,
		prompt: &str,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let mut run_owned = run.clone();
		let key = key.to_owned();
		let prompt = prompt.to_owned();
		let updated = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let h = store
							.human_request_sqlx_in(
								tx,
								&run_owned,
								"CONFIRMATION",
								&prompt,
								&format!("{key}:reconcile"),
							)
							.await?;
						// The retries belong to the attempt that ends here.
						run_owned.recovery.retry = None;
						run_owned.state =
							RunState::Waiting(Box::new(WaitingState::Reconciliation {
								request_id: h.id,
								key,
								resume: Box::new(run_owned.state.tool()?.clone()),
							}));
						let changed = {
							let query_bind_1 = run_owned.id;
							let query_bind_2 = worker;
							let query_bind_3 = run_owned.stored_pending()?;
							crate::database::lock_order::execute_update_for_mode(
								tx.as_mut(),
								crate::database::lock_order::LockResource::TaskExecutions,
								vec![crate::database::lock_order::LockKey::Uuid(query_bind_1)],
								crate::database::lock_order::LockMode::NoKeyUpdate,
								true,
								|update| {
									update
										.value_expr(
											reinhardt::query::Alias::new("pending"),
											SimpleExpr::CustomWithExpr(
												"(?)".to_owned(),
												vec![Expr::value(query_bind_3.to_owned()).into()],
											),
										)
										.value_expr(
											reinhardt::query::Alias::new("phase"),
											reinhardt::query::Expr::cust("'WAITING'"),
										)
										.and_where(Expr::col("id").eq(Expr::value(query_bind_1)))
										.and_where(
											Expr::col("lease_owner").eq(Expr::value(query_bind_2)),
										)
										.and_where(crate::apps::execution::models::RunLease::live(
											"task_executions",
										));
								},
							)
							.await?
						};
						if changed != 1 {
							return Err(Error::Conflict("worker lease lost".into()));
						}
						Ok(run_owned)
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		*run = updated;
		Ok(())
	}

	pub(crate) async fn human_request_by_id(
		&self,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<HumanRequest> {
		let store = self.clone();
		let scope = scope.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						HumanRequestRecord::read_in(tx.as_mut(), id, false)
							.await?
							.ok_or_else(|| Error::NotFound("human request".into()))
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub async fn answer(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		let store = self.clone();
		let scope = scope.clone();
		let (request, wakes) =
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							store.answer_in(tx.as_mut(), id, response, "human").await
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
		wakes.deliver();
		Ok(request)
	}

	/// Answer a request on the Run's own behalf, recorded as `system`.
	pub(crate) async fn close_human_request(
		&self,
		scope: &TenancyScope,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		let store = self.clone();
		let scope = scope.clone();
		let (request, wakes) =
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							store.answer_in(tx.as_mut(), id, response, "system").await
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
		wakes.deliver();
		Ok(request)
	}

	/// The caller owns the commit, and delivers the wakes after it.
	pub(crate) async fn answer_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		response: Value,
		actor: &str,
	) -> Result<(HumanRequest, super::external_agent_profiles::CardWakes)> {
		human_interaction::validate_response(&response)?;
		let original = HumanRequestRecord::read_in(tx, id, false)
			.await?
			.ok_or_else(|| Error::NotFound("human request".into()))?;
		if original.response.is_none() {
			HumanRequestRecord::require_active_run(tx, original.run_id).await?;
		}
		// A person's answer to an account's hold settles the hold with it. The
		// profile is locked before the request, as every hold change does.
		let profile = if original.response.is_none() && actor != "system" {
			super::external_agent_profiles::answered_profile(tx, &original).await?
		} else {
			None
		};
		if let Some(profile) = &profile {
			super::external_agent_profiles::lock_profile(tx, profile).await?;
		}
		let old = HumanRequestRecord::read_in(tx, id, true)
			.await?
			.ok_or_else(|| Error::NotFound("human request".into()))?;
		if old.kind == aidash_domain::setting_requests::KIND
			&& !(actor == "system"
				&& response
					== aidash_application::capabilities::approvals::answer_deadline_response())
		{
			return Err(Error::Invalid(
				"Answer this form through the Setting Request endpoint.".into(),
			));
		}
		let run = RunRecord::read_in(tx, old.run_id, None)
			.await?
			.ok_or_else(|| Error::NotFound("run".into()))?;
		let human_interaction::Answer::Write { response, actor } =
			human_interaction::answer(&old, &run, response, actor)?
		else {
			return Ok((old, Default::default()));
		};
		if actor != "system" && HumanRequestRecord::asks_lost_call(tx, id).await? {
			human_interaction::validate_lost_call_answer(&response)?;
		}
		let answered = HumanRequestRecord::record_answer(
			tx,
			id,
			response.clone(),
			&actor,
			run.is_local(self.deployment.as_str())
				.then_some(run.thread_id),
		)
		.await?;
		let wakes = match &profile {
			Some(profile) => {
				super::external_agent_profiles::apply_answer(
					self, tx, profile, &answered, &response,
				)
				.await?
			}
			None => Default::default(),
		};
		Ok((answered, wakes))
	}

	#[allow(clippy::too_many_arguments)] // The tenancy scope joins existing parameters.
	pub async fn invocation_start(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
		tool: &str,
		input: &Value,
		replay_safe: bool,
	) -> Result<Invocation> {
		let (invocation, _) = self
			.invocation_open(scope, run, worker, key, tool, input, replay_safe)
			.await?;
		Ok(invocation)
	}
	/// As `invocation_start`, also telling whether nothing was sent for this call yet.
	#[allow(clippy::too_many_arguments)] // The tenancy scope joins existing parameters.
	pub(crate) async fn invocation_open(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
		tool: &str,
		input: &Value,
		replay_safe: bool,
	) -> Result<(Invocation, bool)> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let key = key.to_owned();
		let tool = tool.to_owned();
		let input = input.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						// An acknowledged MCP input continues the already admitted logical
						// call. New user input is consumed after it finishes, as for a live call.
						let continuation = matches!(tool.as_str(), "mcp.round" | "mcp.sampling")
							&& run
								.state
								.tool()
								.ok()
								.and_then(|state| state.mcp.as_ref())
								.is_some_and(|checkpoint| {
									checkpoint.input.is_some()
										&& key.starts_with(&format!("{}:mcp:", checkpoint.key))
								});
						// A recovered send also retains its admission across newer user input.
						// The checkpoint alone cannot grant that exemption: a newly prepared
						// send is persisted together with its first journal row below.
						let sent = tool == "mcp.round"
							&& run
								.state
								.tool()
								.ok()
								.and_then(|state| state.mcp.as_ref())
								.and_then(|checkpoint| checkpoint.sent.as_ref())
								.is_some_and(|sent| sent.key == key && sent.input == input);
						let admitted_send = if !continuation && sent {
							crate::database::native::query_scalar::<bool>(
								&Query::select()
									.expr(Expr::value(true))
									.from(Alias::new("invocations"))
									.and_where(
										Expr::col(Alias::new("idempotency_key"))
											.eq(Expr::value(key.as_str())),
									)
									.and_where(
										Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)),
									)
									.and_where(
										Expr::col(Alias::new("tool"))
											.eq(Expr::value(tool.as_str())),
									)
									.and_where(
										Expr::col(Alias::new("input"))
											.eq(Expr::value(input.clone())),
									)
									.to_string(PostgresQueryBuilder),
							)
							.scalar_optional(&mut **tx)
							.await?
							.unwrap_or(false)
						} else {
							false
						};
						if !continuation && !admitted_send {
							RunRecord::ensure_response_current(
								tx.as_mut(),
								run.id,
								worker,
								run.included_input_seq(),
							)
							.await?;
						}
						store.persist_tool_input_in(tx, &run, worker).await?;
						store
							.start_invocation_in(tx, &run, &key, &tool, &input, replay_safe)
							.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Whether an earlier attempt of call `key` may have reached its effect.
	pub(crate) async fn invocation_dispatched(
		&self,
		scope: &TenancyScope,
		run: &Run,
		key: &str,
	) -> Result<bool> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.id;
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						InvocationRecord::dispatched(tx.as_mut(), run, &key).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Admit a Tool Batch in one transaction: the Run, whose ToolCall state
	/// records the batch end, and a STARTED row for every replay-safe call.
	pub async fn invocation_start_batch(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		calls: &[(&str, &str, &Value)],
	) -> Result<Vec<(Invocation, bool)>> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let calls: Vec<(String, String, Value)> = calls
			.iter()
			.map(|(key, tool, input)| ((*key).to_owned(), (*tool).to_owned(), (*input).clone()))
			.collect();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						RunRecord::ensure_response_current(
							tx.as_mut(),
							run.id,
							worker,
							run.included_input_seq(),
						)
						.await?;
						store.persist_tool_input_in(tx, &run, worker).await?;
						let mut invocations = Vec::with_capacity(calls.len());
						for (key, tool, input) in &calls {
							invocations.push(
								store
									.start_invocation_in(tx, &run, key, tool, input, true)
									.await?,
							);
						}
						Ok(invocations)
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Records the Tenant Secret one tool call carried: its id, pinned version
	/// and destination host. The value, headers and body are never recorded.
	pub async fn invocation_secret(
		&self,
		scope: &TenancyScope,
		key: &str,
		secret: &aidash_application::tenant_secrets::SecretRecord,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let key = key.to_owned();
		let secret = secret.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let query_bind_1 = secret.id;
						let query_bind_2 = secret.version.as_str();
						let query_bind_3 = secret.host.as_str();
						let query_bind_4 = key.as_str();
						crate::database::native::query(
							&Query::update()
								.table(Alias::new("invocations"))
								.value_expr(
									Alias::new("tenant_secret_id"),
									SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_1).into()],
									),
								)
								.value_expr(
									Alias::new("tenant_secret_version"),
									SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									),
								)
								.value_expr(
									Alias::new("tenant_secret_host"),
									SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_3.to_owned()).into()],
									),
								)
								.and_where(SimpleExpr::CustomWithExpr(
									"(idempotency_key = ?)".to_owned(),
									vec![Expr::value(query_bind_4.to_owned()).into()],
								))
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?;
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// The transport proved no operation executed. Save that fact under the
	/// worker lease and remove only this attempt's unfinished admission.
	pub async fn connection_refused(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						store.persist_tool_input_in(tx, &run, worker).await?;
						// orm-query-exception: filtered delete executes on `TransactionExecutor`
						let query = Query::delete()
							.from_table(Alias::new("invocations"))
							.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
							.and_where(
								Expr::col(Alias::new("idempotency_key"))
									.eq(Expr::value(key.as_str())),
							)
							.and_where(
								Expr::col(Alias::new("status"))
									.eq(Expr::value(InvocationState::Started.as_str())),
							)
							.to_string(PostgresQueryBuilder);
						crate::database::native::query(&query)
							.execute(&mut **tx)
							.await?;
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	/// Record only the connection id; the token remains in the owner's Store.
	pub async fn invocation_connection(
		&self,
		scope: &TenancyScope,
		key: &str,
		connection: &aidash_application::tenant_secrets::ConnectionRecord,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let key = key.to_owned();
		let connection = connection.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let query = Query::update()
							.table(Alias::new("invocations"))
							.value(Alias::new("connection_id"), connection.id)
							.and_where(
								Expr::col(Alias::new("idempotency_key"))
									.eq(Expr::value(key.as_str())),
							)
							.to_string(PostgresQueryBuilder);
						crate::database::native::query(&query)
							.execute(&mut **tx)
							.await?;
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	async fn persist_tool_input_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		worker: Uuid,
	) -> Result<()> {
		// The bounded call and any prepared thread-read chunk must survive a
		// worker crash once the idempotency key becomes durable. Keep this update
		// and its derived phase in the same transaction as invocation creation.
		let persisted = {
			let query_bind_1 = run.id;
			let query_bind_2 = worker;
			let query_bind_3 = run.stored_pending()?;
			crate::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(run.id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(reinhardt::query::Alias::new("phase"), run.phase().as_str())
						.value_expr(
							reinhardt::query::Alias::new("pending"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_3.to_owned()).into()],
							),
						)
						.value_expr(
							reinhardt::query::Alias::new("revision"),
							reinhardt::query::Expr::cust("revision + 1"),
						)
						.value_expr(
							reinhardt::query::Alias::new("updated_at"),
							reinhardt::query::Expr::cust("CURRENT_TIMESTAMP"),
						)
						.and_where(Expr::col("id").eq(Expr::value(query_bind_1)))
						.and_where(Expr::col("lease_owner").eq(Expr::value(query_bind_2)))
						.and_where(crate::apps::execution::models::RunLease::live(
							"task_executions",
						))
						.and_where(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("phase"))
								.is_not_in([
									RunPhase::Completed.as_str(),
									RunPhase::Failed.as_str(),
									RunPhase::Cancelled.as_str(),
								]),
						);
				},
			)
			.await?
		};
		if persisted != 1 {
			return Err(Error::Conflict(
				"worker lease lost before persisting tool input".into(),
			));
		}
		Ok(())
	}
	async fn start_invocation_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		key: &str,
		tool: &str,
		input: &Value,
		replay_safe: bool,
	) -> Result<(Invocation, bool)> {
		let inserted: Option<Invocation> = {
			let query_bind_1 = key;
			let query_bind_2 = run.id;
			let query_bind_3 = tool;
			let query_bind_4 = input;
			let query_bind_5 = replay_safe;
			crate::database::native::query_as(
				// orm-query-exception: Return the row only when the idempotency key is new.
				&reinhardt::query::Query::insert()
					.into_table(reinhardt::query::Alias::new("invocations"))
					.columns([
						reinhardt::query::Alias::new("idempotency_key"),
						reinhardt::query::Alias::new("run_id"),
						reinhardt::query::Alias::new("tool"),
						reinhardt::query::Alias::new("input"),
						reinhardt::query::Alias::new("status"),
						reinhardt::query::Alias::new("replay_safe"),
						reinhardt::query::Alias::new("tenant"),
					])
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(Expr::value(query_bind_1.to_owned()))
							.expr(Expr::value(query_bind_2.to_owned()))
							.expr(Expr::value(query_bind_3.to_owned()))
							.expr(Expr::value(query_bind_4.to_owned()))
							.expr(Expr::value(InvocationState::Started.as_str()))
							.expr(Expr::value(query_bind_5.to_owned()))
							.expr(crate::database::scope::tenant_of(
								"task_executions",
								"id",
								run.id,
							))
							.to_owned(),
					)
					.on_conflict(OnConflict::new().do_nothing())
					.returning_all()
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?
		};
		let created = inserted.is_some();
		let mut invocation = if let Some(row) = inserted {
			row
		} else {
			// A concurrent winner may only be visible to a new statement.
			let query_bind_1 = key;
			crate::database::native::query_as(
				// orm-query-exception: Read the journal entry on the caller's native transaction.
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::SimpleExpr::from(
						reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
					))
					.from(reinhardt::query::Alias::new("invocations"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(idempotency_key = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(&mut *tx)
			.await?
		};
		if invocation.input != *input || invocation.tool != tool || invocation.run_id != run.id {
			return Err(Error::Conflict(
				"tool idempotency key reused with different input".into(),
			));
		}
		// Nothing was sent for a new or refused call, nor for one whose only attempt
		// was not delivered.
		let prior: InvocationState = invocation.status.parse()?;
		let unexecuted = created
			|| prior == InvocationState::Refused
			|| (prior == InvocationState::Started
				&& invocation.delivery_pending
				&& invocation.uncertain_reason.is_none());
		if !created {
			let next = prior.next(InvocationEvent::Reenter {
				replay_safe: invocation.replay_safe,
				not_delivered: invocation.delivery_pending,
			})?;
			if next == InvocationState::Started || prior != next {
				// orm-query-exception: the ORM updates by filter only on an `OrmExecutor`
				let mut update = Query::update();
				update
					.table(Alias::new("invocations"))
					.value(Alias::new("status"), next.as_str())
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
					.and_where(Expr::col("status").eq(prior.as_str()));
				if next == InvocationState::Started {
					// The row outlives this attempt: keep that an earlier one may have been sent.
					let uncertain_reason = (!unexecuted).then(|| "dispatched".to_owned());
					update
						.value(Alias::new("delivery_pending"), false)
						.value(Alias::new("uncertain_reason"), uncertain_reason.clone());
					invocation.uncertain_reason = uncertain_reason;
					if prior == InvocationState::Refused {
						update.value_expr(Alias::new("result"), Expr::cust("NULL"));
						invocation.result = None;
					}
				}
				if crate::database::native::query(&update.to_string(PostgresQueryBuilder))
					.execute(&mut *tx)
					.await?
					.rows_affected()
					!= 1
				{
					return Err(Error::Conflict(
						"invocation changed during admission".into(),
					));
				}
				invocation.status = next.as_str().into();
			}
		}
		if created {
			self.run_event(
				tx,
				run.id,
				(run.is_local(self.deployment.as_str())).then_some(run.thread_id),
				"tool.started",
				json!({"run_id":run.id,"tool":tool,"idempotency_key":key,"input":input}),
			)
			.await?;
		}
		Ok((invocation, unexecuted))
	}
	pub async fn invocation_not_delivered(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
	) -> Result<u32> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						if !RunRecord::hold_worker_lease(tx.as_mut(), run.id, worker).await? {
							return Err(Error::Conflict(
								"worker lease lost while recording tool delivery".into(),
							));
						}
						let count: i32 = crate::database::native::query_scalar(
							&Query::update()
								.table(Alias::new("invocations"))
								.value_expr(
									Alias::new("delivery_failures"),
									Expr::col(Alias::new("delivery_failures"))
										.add(Expr::value(1_i32)),
								)
								.value(Alias::new("delivery_pending"), true)
								.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
								.and_where(
									Expr::col(Alias::new("idempotency_key"))
										.eq(Expr::value(key.as_str())),
								)
								.and_where(
									Expr::col(Alias::new("status"))
										.eq(Expr::value(InvocationState::Started.as_str())),
								)
								.returning([Alias::new("delivery_failures")])
								.to_string(PostgresQueryBuilder),
						)
						.scalar_one(tx.as_mut())
						.await?;
						u32::try_from(count)
							.map_err(|_| Error::Conflict("invalid tool delivery count".into()))
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Record that an authority check refused a replay-safe call and paused the Run. Only a
	/// `STARTED` row changes, and resuming starts it again.
	pub async fn invocation_refused(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		self.invocations_refused(scope, run, worker, key, &[key], refusal)
			.await
	}
	pub(crate) async fn invocations_refused(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		refused_key: &str,
		undispatched: &[&str],
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		let stored = |pause: AdmissionPause<'_>| {
			AgentReply::new(AgentResult::rejected(&pause), std::time::Duration::ZERO).stored()
		};
		let refused = stored(AdmissionPause::Refused(refusal))?;
		let sibling = stored(AdmissionPause::Sibling)?;
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let refused_key = refused_key.to_owned();
		let undispatched: Vec<String> = undispatched.iter().map(|key| (*key).to_owned()).collect();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						if !RunRecord::hold_worker_lease(tx.as_mut(), run.id, worker).await? {
							return Err(Error::Conflict(
								"worker lease lost while recording tool refusal".into(),
							));
						}
						for key in &undispatched {
							let result = if key == &refused_key {
								&refused
							} else {
								&sibling
							};
							InvocationRecord::refuse(tx.as_mut(), run.id, key, result).await?;
						}
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub async fn invocation_answer_lost(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let key = key.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						if !RunRecord::hold_worker_lease(tx.as_mut(), run.id, worker).await? {
							return Err(Error::Conflict(
								"worker lease lost while recording lost tool answer".into(),
							));
						}
						// orm-query-exception: CAS update checks `rows_affected()` on `TransactionExecutor`
						let changed = crate::database::native::query(
							&Query::update()
								.table(Alias::new("invocations"))
								.value(Alias::new("uncertain_reason"), "answer_lost")
								.value(Alias::new("delivery_pending"), false)
								.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
								.and_where(
									Expr::col(Alias::new("idempotency_key"))
										.eq(Expr::value(key.as_str())),
								)
								.and_where(
									Expr::col(Alias::new("status"))
										.eq(Expr::value(InvocationState::Started.as_str())),
								)
								.to_string(PostgresQueryBuilder),
						)
						.execute(tx.as_mut())
						.await?
						.rows_affected();
						if changed != 1 {
							return Err(Error::Conflict("tool invocation is not started".into()));
						}
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	pub async fn invocation_finish(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
		result: &Value,
	) -> Result<Value> {
		self.finish_invocation(scope, run, worker, key, result, None, false)
			.await
	}
	/// Record one invocation's terminal result. Integration tests exercise the
	/// refusal-classification path through this entry point.
	#[allow(clippy::too_many_arguments)]
	pub async fn finish_invocation(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		key: &str,
		result: &Value,
		sampling: Option<aidash_domain::provider::progress::InferenceAttemptId>,
		agent_refusal: bool,
	) -> Result<Value> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let key = key.to_owned();
		let result = result.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						if !RunRecord::hold_worker_lease(tx.as_mut(), run.id, worker).await? {
							return Err(Error::Conflict(
								"worker lease lost while recording tool result".into(),
							));
						}
						if InvocationRecord::complete(
							tx.as_mut(),
							run.id,
							&key,
							&result,
							agent_refusal,
						)
						.await?
						{
							event_records::append_run(
								tx.as_mut(),
								run.id,
								(run.is_local(store.deployment.as_str())).then_some(run.thread_id),
								"tool.completed",
								json!({"run_id":run.id,"idempotency_key":key,"result":result}),
							)
							.await?;
						}
						if let Some(attempt) = sampling {
							super::inference::accept_sampling(
								tx.as_mut(),
								store.deployment.as_str(),
								run.id,
								attempt,
							)
							.await?;
						}
						Ok(result)
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Send an eager Journal Query receipt acknowledgement outside any database transaction.
	pub async fn acknowledge_journal_query(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		if let Err(error) = super::journal_query::acknowledge(self, outside, run).await {
			tracing::warn!(%error, run = %run.id, "Journal Query receipt remains pending");
		}
		Ok(())
	}
	/// Durable before provider I/O. Like other worker writes, a lost lease
	/// cannot dispatch; this lease supersedes every attempt left dispatched.
	pub async fn record_usage_dispatch(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		dispatch: &aidash_domain::provider::usage::UsageDispatch,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let run = run.clone();
		let dispatch = dispatch.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let Some(leased) =
							RunRecord::hold_usage_run(tx.as_mut(), run.id, worker).await?
						else {
							return Err(Error::Conflict(
								"worker lease lost before dispatching inference".into(),
							));
						};
						// Every model call passes the Budgets that cover its Run (#1012).
						let (gate, _) = crate::apps::identity::repositories::budgets::gate(
							tx.as_mut(),
							run.id,
							chrono::Utc::now(),
						)
						.await?;
						crate::apps::identity::repositories::budgets::admit(gate)?;
						InferenceUsage::dispatch(tx.as_mut(), leased, &dispatch).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}
	/// Usage observed after a lost lease is still a provider fact, so completion
	/// is not lease-fenced. It writes only a record that is still dispatched;
	/// a later dispatch has already made an abandoned record unknown.
	pub async fn complete_usage_record(
		&self,
		scope: &TenancyScope,
		run: &Run,
		attempt: Uuid,
		outcome: &aidash_domain::provider::usage::UsageOutcome,
	) -> Result<bool> {
		let store = self.clone();
		let scope = scope.clone();
		let run_id = run.id;
		let outcome = outcome.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::apps::execution::models::subnode_journal::batch::transaction_with!(
					outside,
					&store.pool,
					&scope,
					async |tx| {
						let completed =
							InferenceUsage::complete(&mut **tx, run_id, attempt, &outcome).await?;
						InferenceUsage::record_subnode_spend(
							&store, &mut **tx, run_id, attempt, &outcome,
						)
						.await?;
						Ok(completed)
					}
				)
				.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub(crate) async fn complete_model_call(
		&self,
		scope: &TenancyScope,
		run: &Run,
		attempt: Uuid,
		usage: &aidash_domain::provider::usage::UsageOutcome,
		outcome: aidash_domain::model_call::Outcome,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let run_id = run.id;
		let usage = usage.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::apps::execution::models::subnode_journal::batch::transaction_with!(
					outside,
					&store.pool,
					&scope,
					async |tx| {
						if InferenceUsage::complete(&mut **tx, run_id, attempt, &usage).await?
							&& let Some(call) =
								InferenceUsage::model_call(&mut **tx, run_id, attempt).await?
						{
							super::model_calls::settle(
								&mut **tx,
								call,
								Some(outcome),
								super::model_calls::reported(&usage),
							)
							.await?;
						}
						InferenceUsage::record_subnode_spend(
							&store, &mut **tx, run_id, attempt, &usage,
						)
						.await
					}
				)
				.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn transition_remote_terminal_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		revision: i64,
		owner: &str,
		next: TaskStatus,
		run_id: Uuid,
		inputs: TerminalRunMessageInputs<'_>,
		ending: &Ending<'_>,
	) -> Result<Task> {
		if !matches!(next, TaskStatus::Cancelled | TaskStatus::Failed) {
			return Err(Error::Invalid(
				"remote run-message terminal transition must be cancelled or failed".into(),
			));
		}
		let task = finalization::task(tx, id).await?;
		let terminate_unclaimed = task.status == crate::domain::TaskStatus::Open
			&& task.owner.is_none()
			&& matches!(next, TaskStatus::Cancelled | TaskStatus::Failed);
		if task.owner.as_deref() != Some(owner) && !terminate_unclaimed {
			return Err(Error::Unauthorized);
		}
		if task.revision != revision {
			return Err(Error::Conflict("task revision changed".into()));
		}
		if task.status != next {
			let before = task.status;
			let after = next;
			if !before.can_transition(&after) {
				return Err(Error::Conflict(format!(
					"invalid task transition {} -> {next}",
					task.status
				)));
			}
		}
		finalization::terminal(tx, &task).await?;
		match inputs {
			TerminalRunMessageInputs::Keys(keys) => {
				for key in keys {
					{
						let query_bind_1 = id;
						let query_bind_2 = run_id;
						let query_bind_3 = key;
						crate::database::native::query(
							&reinhardt::query::Query::update()
								.table(reinhardt::query::Alias::new("remote_run_message_fences"))
								.value_expr(
									reinhardt::query::Alias::new("consumed"),
									reinhardt::query::Expr::cust("TRUE"),
								)
								.and_where(SimpleExpr::CustomWithExpr(
									"(task_id = ? AND run_id = ? AND idempotency_key = ?)"
										.to_owned(),
									vec![
										Expr::value(query_bind_1.to_owned()).into(),
										Expr::value(query_bind_2.to_owned()).into(),
										Expr::value(query_bind_3.to_owned()).into(),
									],
								))
								.to_string(reinhardt::query::PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?
					};
				}
			}
			TerminalRunMessageInputs::Through(through_seq) => {
				// Only a durable admission acknowledgement assigns input_seq.
				// Unadmitted reservations and inputs newer than this snapshot stay
				// active and cause the task update below to roll back atomically.
				{
					let query_bind_1 = id;
					let query_bind_2 = run_id;
					let query_bind_3 = through_seq;
					crate::database::native::query(
						&reinhardt::query::Query::update()
							.table(reinhardt::query::Alias::new("remote_run_message_fences"))
							.value(reinhardt::query::Alias::new("consumed"), true)
							.and_where(SimpleExpr::CustomWithExpr(
								"(task_id = ? AND run_id = ? AND input_seq <= ?)".to_owned(),
								vec![
									Expr::value(query_bind_1.to_owned()).into(),
									Expr::value(query_bind_2.to_owned()).into(),
									Expr::value(query_bind_3.to_owned()).into(),
								],
							))
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?
				};
			}
		}
		if task.status == next {
			return Ok(task);
		}
		// Any concurrently reserved key that was not admitted by this executor is
		// intentionally left active; gate_remote_task_terminal (execution 0315)
		// then rejects this update instead of losing the correction.
		let mut update = Query::update();
		update
			.value_expr(Alias::new("owner"), Expr::value(owner))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(Expr::value(revision)));
		let attempt = terminal_port::attempt_in(tx.as_mut(), &task, Some(run_id)).await?;
		let updated =
			terminal_port::end_task_in(tx.as_mut(), &task, attempt, next, ending, &mut update)
				.await?
				.ok_or_else(|| Error::Conflict("task revision changed".into()))?;
		super::task_pods::stint::park_pending(&mut **tx, &updated).await?;
		self.event(tx, Some(updated.thread_id), "task.updated", json!(updated))
			.await?;
		self.propagate_item_terminal(tx, &updated).await?;
		Ok(updated)
	}
	pub(crate) async fn run_message_delivery_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		delivery: RunMessageDelivery<'_>,
	) -> Result<Message> {
		let RunMessageDelivery {
			thread,
			task_id,
			run_id,
			sender,
			content,
			input_key,
			message_key,
		} = delivery;
		let task: Task = {
			let mut task_query = reinhardt::query::Query::select();
			task_query
				.expr(reinhardt::query::Expr::col(
					reinhardt::query::ColumnRef::Asterisk,
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		if task.thread_id != thread {
			return Err(Error::Unauthorized);
		}
		let reservation: Option<(Uuid, String, bool, bool, bool)> = {
			let mut fence_query = reinhardt::query::Query::select();
			fence_query
				.column(reinhardt::query::Alias::new("run_id"))
				.column(reinhardt::query::Alias::new("content"))
				.expr_as(
					reinhardt::query::Expr::cust("expires_at IS NULL"),
					reinhardt::query::Alias::new("permanent"),
				)
				.expr_as(
					reinhardt::query::Expr::cust(
						"expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP",
					),
					reinhardt::query::Alias::new("unexpired"),
				)
				.column(reinhardt::query::Alias::new("consumed"))
				.from(reinhardt::query::Alias::new("remote_run_message_fences"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ? AND run_id = ? AND idempotency_key = ?)".to_owned(),
					vec![
						Expr::value(task_id).into(),
						Expr::value(run_id).into(),
						Expr::value(input_key).into(),
					],
				));
			crate::database::lock_order::late::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::RemoteRunMessageFences,
				vec![crate::database::lock_order::LockKey::Text(format!(
					"{task_id}:{run_id}:{input_key}"
				))],
				crate::database::lock_order::LockMode::Update,
				fence_query,
			)
			.await?
			.map(|row| {
				Ok::<_, Error>((
					row.try_get("run_id")?,
					row.try_get("content")?,
					row.try_get("permanent")?,
					row.try_get("unexpired")?,
					row.try_get("consumed")?,
				))
			})
			.transpose()?
		};
		let Some((reserved_run, reserved_content, committed, active, consumed)) = reservation
		else {
			return Err(Error::Conflict(
				"remote run message was not reserved at home".into(),
			));
		};
		if reserved_run != run_id || reserved_content != content {
			return Err(Error::Conflict(
				"remote run message reservation changed".into(),
			));
		}
		if !active && !consumed {
			return Err(Error::Conflict(
				"remote run message reservation expired".into(),
			));
		}
		if !committed
			&& !consumed
			&& matches!(
				task.status,
				crate::domain::TaskStatus::Completed
					| crate::domain::TaskStatus::Failed
					| crate::domain::TaskStatus::Cancelled
					| crate::domain::TaskStatus::Abandoned
			) {
			return Err(Error::Conflict("home task is terminal".into()));
		}
		let message = self
			.message_in(tx, thread, sender, content, Some(message_key))
			.await?;
		{
			let query_bind_1 = task_id;
			let query_bind_2 = run_id;
			let query_bind_3 = input_key;
			let query_bind_4 = content;
			crate::database::native::query(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("remote_run_message_fences"))
					.value_expr(
						reinhardt::query::Alias::new("expires_at"),
						reinhardt::query::Expr::cust("NULL"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(task_id = ? AND run_id = ? AND idempotency_key = ? AND content = ?)"
							.to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
							Expr::value(query_bind_4.to_owned()).into(),
						],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};
		Ok(message)
	}
	pub(crate) async fn reserve_remote_run_message_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task_id: Uuid,
		run_id: Uuid,
		peer_node: &str,
		key: &str,
		content: &str,
	) -> Result<()> {
		let task: Task = {
			let mut task_query = reinhardt::query::Query::select();
			task_query
				.expr(reinhardt::query::Expr::col(
					reinhardt::query::ColumnRef::Asterisk,
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		let terminal = matches!(
			task.status,
			crate::domain::TaskStatus::Completed
				| crate::domain::TaskStatus::Failed
				| crate::domain::TaskStatus::Cancelled
				| crate::domain::TaskStatus::Abandoned
		);
		let full_message_key = format!("{peer_node}:{task_id}:{key}");
		let message_exists: bool = {
			let query_bind_1 = task.thread_id;
			let query_bind_2 = &full_message_key;
			let query_bind_3 = format!("human@{peer_node}");
			let query_bind_4 = content;
			crate::database::native::query_scalar(&reinhardt::query::Query::select()
				.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM messages WHERE thread_id = ? AND idempotency_key = ? AND sender = ? AND content = ?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into(), Expr::value(query_bind_4.to_owned()).into()]))
				.to_string(reinhardt::query::PostgresQueryBuilder))
		.scalar_one(&mut **tx)
		.await?
		};
		let previous: Option<(Uuid, String, bool, bool, bool)> = {
			let query_bind_1 = task_id;
			let query_bind_2 = key;
			crate::database::native::query_as(
				&reinhardt::query::Query::select()
					.column(reinhardt::query::Alias::new("run_id"))
					.column(reinhardt::query::Alias::new("content"))
					.expr_as(
						reinhardt::query::Expr::cust("expires_at IS NULL"),
						reinhardt::query::Alias::new("permanent"),
					)
					.expr_as(
						reinhardt::query::Expr::cust(
							"expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP",
						),
						reinhardt::query::Alias::new("unexpired"),
					)
					.column(reinhardt::query::Alias::new("consumed"))
					.from(reinhardt::query::Alias::new("remote_run_message_fences"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(task_id = ? AND idempotency_key = ?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.columns(&["run_id", "content", "permanent", "unexpired", "consumed"])
			.fetch_optional(&mut **tx)
			.await?
		};
		if let Some((previous_run, previous_content, committed, active, consumed)) = previous {
			if previous_run != run_id || previous_content != content {
				return Err(Error::Conflict("run message idempotency key reused".into()));
			}
			if terminal {
				if committed || consumed {
					return Ok(());
				}
				if !message_exists {
					return Err(Error::Conflict("home task is terminal".into()));
				}
				{
					let query_bind_1 = task_id;
					let query_bind_2 = run_id;
					let query_bind_3 = key;
					crate::database::native::query(
						&reinhardt::query::Query::update()
							.table(reinhardt::query::Alias::new("remote_run_message_fences"))
							.value_expr(
								reinhardt::query::Alias::new("expires_at"),
								reinhardt::query::Expr::cust("NULL"),
							)
							.and_where(SimpleExpr::CustomWithExpr(
								"(task_id = ? AND run_id = ? AND idempotency_key = ?)".to_owned(),
								vec![
									Expr::value(query_bind_1.to_owned()).into(),
									Expr::value(query_bind_2.to_owned()).into(),
									Expr::value(query_bind_3.to_owned()).into(),
								],
							))
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?
				};
				return Ok(());
			}
			if !committed && !active && !terminal {
				{
					let query_bind_1 = task_id;
					let query_bind_2 = run_id;
					let query_bind_3 = key;
					crate::database::native::query(
						&reinhardt::query::Query::update()
							.table(reinhardt::query::Alias::new("remote_run_message_fences"))
							.value_expr(
								reinhardt::query::Alias::new("expires_at"),
								reinhardt::query::Expr::cust(
									"CURRENT_TIMESTAMP + INTERVAL '60 seconds'",
								),
							)
							.and_where(SimpleExpr::CustomWithExpr(
								"(task_id = ? AND run_id = ? AND idempotency_key = ?)".to_owned(),
								vec![
									Expr::value(query_bind_1.to_owned()).into(),
									Expr::value(query_bind_2.to_owned()).into(),
									Expr::value(query_bind_3.to_owned()).into(),
								],
							))
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?
				};
			}
		} else {
			if terminal && !message_exists {
				return Err(Error::Conflict("home task is terminal".into()));
			}
			{
				let query_bind_1 = task_id;
				let query_bind_2 = run_id;
				let query_bind_3 = key;
				let query_bind_4 = content;
				crate::database::native::query(
					&reinhardt::query::Query::insert()
						.into_table(reinhardt::query::Alias::new("remote_run_message_fences"))
						.columns([
							reinhardt::query::Alias::new("task_id"),
							reinhardt::query::Alias::new("run_id"),
							reinhardt::query::Alias::new("idempotency_key"),
							reinhardt::query::Alias::new("content"),
							reinhardt::query::Alias::new("expires_at"),
							reinhardt::query::Alias::new("tenant"),
						])
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(Expr::value(query_bind_1.to_owned()))
								.expr(Expr::value(query_bind_2.to_owned()))
								.expr(Expr::value(query_bind_3.to_owned()))
								.expr(Expr::value(query_bind_4.to_owned()))
								.expr(if terminal {
									reinhardt::query::Expr::cust("NULL")
								} else {
									reinhardt::query::Expr::cust(
										"CURRENT_TIMESTAMP + INTERVAL '60 seconds'",
									)
								})
								.expr(crate::database::scope::tenant_of(
									"tasks",
									"id",
									query_bind_1,
								))
								.to_owned(),
						)
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?
			};
		}
		Ok(())
	}
	pub(crate) async fn commit_remote_run_message_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task_id: Uuid,
		run_id: Uuid,
		key: &str,
		content: &str,
		input_seq: Option<i64>,
	) -> Result<()> {
		if input_seq.is_some_and(|seq| seq <= 0) {
			return Err(Error::Invalid("invalid admitted input sequence".into()));
		}
		let task: Task = {
			let mut task_query = reinhardt::query::Query::select();
			task_query
				.expr(reinhardt::query::Expr::col(
					reinhardt::query::ColumnRef::Asterisk,
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		let reservation: Option<(String, bool, bool, Option<i64>)> = {
			let mut fence_query = reinhardt::query::Query::select();
			fence_query
				.column(reinhardt::query::Alias::new("content"))
				.expr_as(
					reinhardt::query::Expr::cust("expires_at IS NULL"),
					reinhardt::query::Alias::new("permanent"),
				)
				.expr_as(
					reinhardt::query::Expr::cust(
						"expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP",
					),
					reinhardt::query::Alias::new("unexpired"),
				)
				.column(reinhardt::query::Alias::new("input_seq"))
				.from(reinhardt::query::Alias::new("remote_run_message_fences"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ? AND run_id = ? AND idempotency_key = ?)".to_owned(),
					vec![
						Expr::value(task_id).into(),
						Expr::value(run_id).into(),
						Expr::value(key).into(),
					],
				));
			crate::database::lock_order::late::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::RemoteRunMessageFences,
				vec![crate::database::lock_order::LockKey::Text(format!(
					"{task_id}:{run_id}:{key}"
				))],
				crate::database::lock_order::LockMode::Update,
				fence_query,
			)
			.await?
			.map(|row| {
				Ok::<_, Error>((
					row.try_get("content")?,
					row.try_get("permanent")?,
					row.try_get("unexpired")?,
					row.try_get("input_seq")?,
				))
			})
			.transpose()?
		};
		let Some((reserved_content, committed, active, previous_seq)) = reservation else {
			return Err(Error::Conflict(
				"remote run message was not reserved at home".into(),
			));
		};
		if reserved_content != content {
			return Err(Error::Conflict(
				"remote run message reservation changed".into(),
			));
		}
		if input_seq
			.zip(previous_seq)
			.is_some_and(|(seq, previous)| seq != previous)
		{
			return Err(Error::Conflict("run message input sequence changed".into()));
		}
		if committed && (input_seq.is_none() || input_seq == previous_seq) {
			return Ok(());
		}
		// A run-bound acknowledgement from the delegated executor describes an
		// already persisted input, not a new admission. Its exact fence remains
		// recoverable after expiry or task termination; this never reopens the task.
		if !committed
			&& input_seq.is_none()
			&& (!active
				|| matches!(
					task.status,
					crate::domain::TaskStatus::Completed
						| crate::domain::TaskStatus::Failed
						| crate::domain::TaskStatus::Cancelled
						| crate::domain::TaskStatus::Abandoned
				)) {
			return Err(Error::Conflict(
				"remote run message reservation expired before admission was committed".into(),
			));
		}
		{
			let query_bind_1 = task_id;
			let query_bind_2 = run_id;
			let query_bind_3 = key;
			let query_bind_4 = content;
			let query_bind_5 = input_seq;
			crate::database::native::query(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("remote_run_message_fences"))
					.value_expr(
						reinhardt::query::Alias::new("expires_at"),
						reinhardt::query::Expr::cust("NULL"),
					)
					.value_expr(
						reinhardt::query::Alias::new("input_seq"),
						SimpleExpr::CustomWithExpr(
							"(COALESCE(input_seq, ?))".to_owned(),
							vec![Expr::value(query_bind_5.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(task_id = ? AND run_id = ? AND idempotency_key = ? AND content = ?)"
							.to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
							Expr::value(query_bind_4.to_owned()).into(),
						],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};
		Ok(())
	}
	pub(crate) async fn release_remote_run_message_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		task_id: Uuid,
		run_id: Uuid,
		peer_node: &str,
		keys: &[String],
	) -> Result<()> {
		// Deletion and task termination must use the same lock order.
		let task: Task = {
			let mut task_query = reinhardt::query::Query::select();
			task_query
				.expr(reinhardt::query::Expr::col(
					reinhardt::query::ColumnRef::Asterisk,
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(task_id)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		for key in keys {
			let full_key = format!("{peer_node}:{task_id}:{key}");
			{
				let query_bind_1 = task_id;
				let query_bind_2 = run_id;
				let query_bind_3 = key;
				let query_bind_4 = task.thread_id;
				let query_bind_5 = full_key;
				crate::database::native::query(&reinhardt::query::Query::delete()
					.from_table(reinhardt::query::Alias::new("remote_run_message_fences"))
					.and_where(SimpleExpr::CustomWithExpr("(task_id = ? AND run_id = ? AND idempotency_key = ? AND NOT consumed AND (expires_at IS NOT NULL OR input_seq IS NULL) AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_id = ? AND idempotency_key = ?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into(), Expr::value(query_bind_4.to_owned()).into(), Expr::value(query_bind_5.to_owned()).into()]))
					.to_string(reinhardt::query::PostgresQueryBuilder))
			.execute(&mut **tx)
			.await?
			};
		}
		Ok(())
	}
	pub(crate) async fn run_message_has_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		message_ids: &[Uuid],
	) -> Result<bool> {
		if message_ids.is_empty() {
			return Ok(false);
		}
		let id: Option<Uuid> = {
			let query_bind_1 = message_ids;
			crate::database::native::query_scalar(
				&reinhardt::query::Query::select()
					.column(reinhardt::query::Alias::new("id"))
					.from(reinhardt::query::Alias::new("channel_attachments"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(message_id = ANY(?))".into(),
						vec![
							Expr::cust_with_values(
								"CAST(? AS uuid[])",
								[SqlValue::Array(
									ArrayType::Uuid,
									Some(Box::new(
										query_bind_1.iter().copied().map(SqlValue::from).collect(),
									)),
								)],
							)
							.into(),
						],
					))
					.limit(1)
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_optional(self.pool.in_scope_with(outside, scope))
			.await?
		};
		Ok(id.is_some())
	}
	/// Borrow the caller's native transaction for both targeted and recovery claims.
	#[cfg(test)]
	pub(crate) async fn lease_run_in(
		tx: &mut dyn TransactionExecutor,
		worker: Uuid,
		seconds: i32,
		run_id: Option<Uuid>,
		node_id: &str,
		cursor: &mut run_state::RecoveryCursor,
		holds_recoveries: bool,
	) -> Result<Option<Run>> {
		aidash_application::activation::lease(
			&mut crate::bootstrap::activation_scheduling_scope(tx, holds_recoveries),
			worker,
			seconds,
			run_id,
			node_id,
			cursor,
		)
		.await
		.map_err(Into::into)
	}
}

pub use crate::apps::execution::serializers::invocations::Invocation;

pub(crate) use crate::apps::federation::remote::models::input_fences::TerminalInputs as TerminalRunMessageInputs;

use reinhardt::query::{ArrayType, Value as SqlValue};

#[derive(Clone)]
enum PauseAction<'a> {
	UnacceptedResponse,
	Refusal(&'a aidash_domain::tool::AuthorityRefusal),
	ContextRetry(ContextRetryIntervention),
}

/// The same two relationships that route terminal Task activations also
/// identify the Conductor of a member on a separate Thread. Target each
/// recipient once, even when it both created and delegated the Task.
async fn wake_for_context_retry(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: &RunMetadata,
	already_woken_cards: &[Uuid],
) -> Result<()> {
	let creators = Query::select()
		.column("source_run_id")
		.from("authorization_task_origins")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
		.to_owned();
	let delegators = Query::select()
		.column("run_id")
		.from("authorization_run_outputs")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("resource_kind").eq("delegated_task"))
		.and_where(Expr::col("resource_id").eq(Expr::value(run.task_id)))
		.to_owned();
	let mut query = Query::select();
	query
		.column("id")
		.from("task_executions")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").ne(Expr::value(run.id)))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.and_where(Expr::col("control").ne("CANCELLED"))
		.and_where(
			Expr::col("id")
				.in_subquery(creators)
				.or(Expr::col("id").in_subquery(delegators)),
		)
		.order_by("id", reinhardt::query::Order::Asc);
	if !already_woken_cards.is_empty() {
		query.and_where(
			Expr::col("thread_id").is_not_in(already_woken_cards.iter().copied().map(Expr::value)),
		);
	}
	let recipients: Vec<Uuid> =
		crate::database::native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_all(&mut *tx)
			.await?;
	// Append only. The recipient consumes this generation with its persisted
	// Thread event cursor. Never change Task status or lock a recipient inbox.
	let reason = format!(
		"{}:{}",
		ContextFailure::ContextRetryExhausted.label(),
		run.task_id
	);
	for recipient in recipients {
		InputRecord::request_wake(&mut *tx, recipient, &reason).await?;
	}
	Ok(())
}

impl Store {
	pub(crate) async fn pause_for_semantic_execution(
		&self,
		run: &Run,
		worker: Uuid,
		reason: crate::semantic::remote::Failure,
	) -> Result<()> {
		self.pause_for_execution_reason(
			run,
			worker,
			&reason.to_string(),
			(
				aidash_domain::intervention::Kind::SemanticRecovery,
				aidash_domain::run_state::RunEventKind::SemanticBlocked,
			),
			// A terminal semantic pause supersedes the pending automatic
			// retry, including a retry after a lost Home reply.
			Some(json!({"semantic_reason":reason,"retry":null})),
			None,
		)
		.await
	}
	/// Context pauses persist their typed reason like semantic pauses, so local
	/// and remote-hosted Runs expose the same paused state, error, and event.
	pub(crate) async fn pause_for_context_execution(
		&self,
		run: &Run,
		worker: Uuid,
		reason: ContextFailure,
	) -> Result<()> {
		let intervention = if reason == ContextFailure::ContextRetryExhausted {
			let episode = &run.context.recovery;
			let last = episode.rejected.last().ok_or_else(|| {
				Error::Invalid("context retry pause requires a rejected request".into())
			})?;
			Some(ContextRetryIntervention {
				id: Uuid::new_v4(),
				resolver: ContextRetryResolver::AuthorizedResume,
				rejection_class: last.rejection_class().to_owned(),
				attempts_used: episode.rejected.len(),
				retry_limit: episode.retry_limit,
			})
		} else {
			None
		};
		self.pause_for_execution_reason(
			run,
			worker,
			&reason.to_string(),
			(
				reason.into(),
				aidash_domain::run_state::RunEventKind::ContextBlocked,
			),
			Some(json!({
				"context_reason":reason,
				"summary_exhaustion":run.recovery.summary_exhaustion,
				"summary_retry_through":run.recovery.summary_retry_through,
				"manual_summary":null,
			})),
			intervention.map(PauseAction::ContextRetry),
		)
		.await
	}
}

impl Store {
	/// The call this refusal stopped, when a person may decline it (#763).
	async fn declinable_pause(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: Uuid,
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<Option<aidash_domain::run_state::PausedCall>> {
		let (Some(call), Some(kind)) = (&refusal.call, refusal.check.declinable_kind()) else {
			return Ok(None);
		};
		let status: Option<InvocationState> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("status"))
				.from(Alias::new("invocations"))
				.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run)))
				.and_where(
					Expr::col(Alias::new("idempotency_key")).eq(Expr::value(call.key.as_str())),
				)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		Ok(
			matches!(status, None | Some(InvocationState::Refused)).then(|| {
				aidash_domain::run_state::PausedCall {
					key: call.key.clone(),
					index: call.index,
					replay_safe: call.replay_safe,
					tool: call
						.tool_call
						.as_ref()
						.map_or_else(|| refusal.tool.clone(), |stopped| stopped.name.clone()),
					kind,
					tool_call: call.tool_call.clone(),
					// A Federation tool list stopped the call: record who has to be asked, by
					// the key the lists matched (carried as the refusal's action).
					ask: match (refusal.check, &refusal.action) {
						(
							aidash_domain::tool::RefusalCheck::FederationTools { home, receiver },
							Some(key),
						) => Some(aidash_domain::federation::tool_lists::ToolAsk {
							key: key.clone(),
							lacking: aidash_domain::federation::tool_lists::Lacking {
								home,
								receiver,
							},
						}),
						_ => None,
					},
				}
			}),
		)
	}
}

impl Store {
	/// `recovery_reason` merges typed fields into `pending.recovery` only
	/// when this pause, rather than a Deployment Administrator, stops an active Run.
	async fn pause_for_execution_reason(
		&self,
		run: impl Into<RunMetadata>,
		worker: Uuid,
		reason: &str,
		pause: (
			aidash_domain::intervention::Kind,
			aidash_domain::run_state::RunEventKind,
		),
		recovery_reason: Option<Value>,
		action: Option<PauseAction<'_>>,
	) -> Result<()> {
		let run = run.into();
		// Simultaneous pauses (e.g. a team burst) share the ADR 0220 event
		// publication lock; retry only PublicationBusy so row-lock refusals
		// still surface immediately.
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		let mut attempt = 0_u64;
		loop {
			let result = self
				.pause_for_execution_reason_once(
					run.clone(),
					worker,
					reason,
					pause,
					recovery_reason.clone(),
					action.clone(),
				)
				.await;
			if !result.as_ref().is_err_and(event_records::yielded)
				|| std::time::Instant::now() >= deadline
			{
				return result;
			}
			let base_ms = (attempt.min(4) + 1) * 10;
			let jitter_ms = u64::from(Uuid::new_v4().as_bytes()[0]) % (base_ms * 2);
			attempt = attempt.saturating_add(1);
			tokio::time::sleep(std::time::Duration::from_millis(base_ms + jitter_ms)).await;
		}
	}

	async fn pause_for_execution_reason_once(
		&self,
		run: RunMetadata,
		worker: Uuid,
		reason: &str,
		pause: (
			aidash_domain::intervention::Kind,
			aidash_domain::run_state::RunEventKind,
		),
		mut recovery_reason: Option<Value>,
		action: Option<PauseAction<'_>>,
	) -> Result<()> {
		let unaccepted = matches!(action, Some(PauseAction::UnacceptedResponse));
		let (refusal, context_retry) = match action {
			Some(PauseAction::Refusal(refusal)) => (Some(refusal.clone()), None),
			Some(PauseAction::ContextRetry(details)) => (None, Some(details)),
			Some(PauseAction::UnacceptedResponse) | None => (None, None),
		};
		let store = self.clone();
		let reason = reason.to_owned();
		// Pausing a claimed Run is the worker's lease bookkeeping.
		let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
		let (wake, closed) = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
		let mut intervention = None;
		if let Some(details) = context_retry {
				// Lock the owned lease even if a human stop has won, so a
				// simultaneous Resume cannot race the ACTIVE check below.
				// Only the worker's ACTIVE -> PAUSED transition opens an Intervention.
				let leased: Option<(String, String)> = crate::database::lock_order::query_optional_columns(
					tx.as_mut(),
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						None,
						Query::select()
						.columns(["tenant", "control"].map(Alias::new))
						.from("task_executions")
						.and_where(Expr::col("id").eq(Expr::value(run.id)))
						.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
						.to_owned(),
				&["tenant", "control"]
,

)
				.await?;
				if let Some((tenant, control)) = leased
					&& control == "ACTIVE"
				{
					recovery_reason.get_or_insert_with(|| json!({}))["context_retry_intervention"] =
						json!(details);
					intervention = Some((tenant, details));
				}
		}
		// A person may decline a refused call only if it certainly did not run: it has no
		// invocation row (the gate refused it first) or a `REFUSED` one. This is the one place
		// that decides it; `STARTED` and `COMPLETED` rows record nothing.
		let recovery_reason = match (recovery_reason, refusal.as_ref()) {
			(None, Some(refusal)) => match store.declinable_pause(tx, run.id, refusal).await? {
				Some(paused) => {
					if store
						.standing_decline_in(tx, run.id, worker, &paused)
						.await?
					{
						let closed =
							crate::apps::execution::repositories::inference::close_pending(
								tx.as_mut(),
								store.deployment.as_str(),
								run.id,
								None,
							)
							.await?;
						return Ok((super::interventions::PostCommitWakes::empty(), closed));
					}
					Some(json!({"paused_call":paused}))
				}
				None => None,
			},
			(reason, _) => reason,
		};
		// Serialize with human control before deciding whether this worker won.
		let active = crate::database::lock_order::scalar_one::<String>(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column("control")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.to_owned(),
		)
		.
await? == "ACTIVE";
		let (kind, event_kind) = pause;
		// Patch only the worker's diagnostics. Control and input processing
		// may have changed unrelated pending fields since the worker read them.
		let pending = match recovery_reason {
			None if unaccepted => Expr::cust(concat!(
				"CASE WHEN control = 'ACTIVE' THEN jsonb_set(",
				"pending #- '{recovery,main_inference}' #- '{recovery,retry}', ",
				"'{requires}', COALESCE(pending->'requires', '[]'::jsonb) - 'main_inference', true) ",
				"ELSE pending END"
			)).into(),
			Some(fields) => SimpleExpr::CustomWithExpr(
				"(CASE WHEN control='ACTIVE' THEN jsonb_set(pending, '{recovery}', COALESCE(pending->'recovery', '{}'::jsonb) || ?::jsonb, true) ELSE pending END)".to_owned(),
				vec![Expr::value(fields).into()],
			),
			None => Expr::col("pending").into(),
		};
		let changed = { let query_bind_1 = run.id; let query_bind_2 = worker; let query_bind_3 = serde_json::to_value(aidash_domain::run_state::CurrentWait::paused(&reason))?; crate::database::lock_order::execute_update_for_mode(tx.as_mut(), crate::database::lock_order::LockResource::TaskExecutions, vec![crate::database::lock_order::LockKey::Uuid(run.id)], crate::database::lock_order::LockMode::NoKeyUpdate, true, |update| { update.value_expr(reinhardt::query::Alias::new("pending"), pending).value_expr(reinhardt::query::Alias::new("control"), reinhardt::query::Expr::cust(
						"CASE WHEN control = 'CANCELLED' THEN control ELSE 'PAUSED' END",
					)).value_expr(reinhardt::query::Alias::new("control_revision"), reinhardt::query::Expr::cust("CASE WHEN control = 'ACTIVE' THEN control_revision + 1 ELSE control_revision END")).value_expr(reinhardt::query::Alias::new("control_source"), reinhardt::query::Expr::cust("CASE WHEN control = 'ACTIVE' THEN 'system' ELSE control_source END")).value_expr(reinhardt::query::Alias::new("causes"), SimpleExpr::CustomWithExpr("(CASE WHEN control = 'PAUSED' AND (causes->'current_wait'->>'kind') IS DISTINCT FROM 'identity_status' THEN causes ELSE jsonb_set(causes, '{current_wait}', ?::jsonb, true) END)".to_owned(), vec![Expr::value(query_bind_3.to_owned()).into()])).value_expr(reinhardt::query::Alias::new("revision"), reinhardt::query::Expr::cust("revision + 1")).value_expr(reinhardt::query::Alias::new("updated_at"), reinhardt::query::Expr::cust("CURRENT_TIMESTAMP")).value_expr(reinhardt::query::Alias::new("lease_owner"), reinhardt::query::Expr::cust("NULL"))
				.and_where(Expr::col("id").eq(Expr::value(query_bind_1)))
				.and_where(Expr::col("lease_owner").eq(Expr::value(query_bind_2)))
				.and_where(crate::apps::execution::models::RunLease::live("task_executions"))
; }
)
		.await? }
		;
		if changed == 0 {
			return Err(Error::Conflict("worker lease lost".into()));
		}
		let (canonical_intervention_id, wake) = if active {
			use aidash_domain::intervention::{Kind, Recovery};
			// The status refresher only enumerates live dashboard origins. A
			// suspension instead needs explicit administrator opt-in (ADR 0132).
			let recovery = match kind {
				Kind::IdentityStatusUnavailable => {
					let scheduled = store.pool.dashboard_policy().is_some()
						&& super::interventions::refreshable_origin(&mut **tx, run.id).await?;
					Recovery::identity(kind, scheduled)
				}
				Kind::AccountSuspended => Recovery::identity(kind, false),
				_ => Recovery::NeedsDecision(kind),
			};
			let preferred_id = intervention.as_ref().map(|(_, details)| details.id);
			super::interventions::transition_with_id(
				&mut **tx,
				run.id,
				recovery,
				&reason,
				preferred_id,
			)
			.await?
		} else {
			(None, super::interventions::PostCommitWakes::empty())
		};
		if let (Some(canonical_id), Some((_, details))) =
			(canonical_intervention_id, intervention.as_mut())
			&& details.id != canonical_id
		{
			details.id = canonical_id;
			crate::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(run.id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value_expr(
							Alias::new("pending"),
							SimpleExpr::CustomWithExpr(
								"jsonb_set(pending, '{recovery,context_retry_intervention,id}', ?::jsonb, true)".to_owned(),
								vec![Expr::value(json!(canonical_id)).into()],
							),
						)
						.and_where(Expr::col("id").eq(Expr::value(run.id)));
				},
			)
			.await?;
		}
		crate::apps::execution::models::RunLease::release(tx.as_mut(), run.id, worker).await?;
		super::outages::detach(tx.as_mut(), run.id).await?;
		if let Some((tenant, _)) = &intervention {
			let cards = wake.cards();
			wake_for_context_retry(tx.as_mut(), tenant, &run, &cards).await?;
		}
		store.run_event(
			tx,
			run.id,
			(run.is_local(store.deployment.as_str())).then_some(run.thread_id),
			event_kind.as_str(),
			// The tool and the check only; never what the call addressed.
			match refusal.as_ref() {
				Some(refusal) => {
					let mut payload = serde_json::to_value(refusal)?;
					// The call's key is offered only to someone who may decline it.
					if let Some(fields) = payload.as_object_mut() {
						fields.remove("call");
					}
					payload["run_id"] = json!(run.id);
					payload["task_id"] = json!(run.task_id);
					payload
				}
				None => {
					let mut payload = json!({"run_id":run.id,"task_id":run.task_id});
					if let Some((_, details)) = intervention {
						// Rejection class and retry counts stay behind Run read access.
						payload["intervention"] = json!({
							"id":details.id,
							"kind":ContextFailure::ContextRetryExhausted.label(),
							"origin":"system",
							"eligible_resolvers":[details.resolver],
						});
					}
					payload
				}
			},
		)
		.await?;
		// Pausing releases the lease; the worker can no longer finish its attempt.
		let closed = crate::apps::execution::repositories::inference::close_pending(
			tx.as_mut(),
			store.deployment.as_str(),
			run.id,
			None,
		)
		.await?;
						Ok((wake, closed))
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		wake.deliver(self);
		crate::apps::execution::repositories::inference::record_interruptions(&closed);
		Ok(())
	}
}
#[path = "store/declines.rs"]
pub(crate) mod declines;
pub(crate) mod finalization;
#[path = "store/run_state.rs"]
pub(crate) mod run_state;
#[path = "store/tenancies.rs"]
pub(crate) mod tenancies;

/// Dashboard journals expose bounded previews; durable invocation records keep
/// the original values for recovery and execution.
pub(crate) fn invocation_summary(alias: Option<&str>) -> reinhardt::query::SelectStatement {
	use reinhardt::query::{Alias, Expr, Query};
	let mut query = Query::select();
	for column in [
		"idempotency_key",
		"run_id",
		"tool",
		"status",
		"replay_safe",
		"delivery_failures",
		"delivery_pending",
		"uncertain_reason",
		"agent_refusal",
		"created_at",
	] {
		if let Some(table) = alias {
			query.column((Alias::new(table), Alias::new(column)));
		} else {
			query.column(Alias::new(column));
		}
	}
	for column in ["input", "result"] {
		let name = alias.map_or_else(|| column.to_owned(), |table| format!("{table}.{column}"));
		query.expr_as(Expr::cust(format!("CASE WHEN octet_length({name}::text) > 1024 THEN jsonb_build_object('truncated',true,'preview',left({name}::text,1024)) ELSE {name} END")), Alias::new(column));
	}
	query
}

impl Store {
	async fn human_request_sqlx_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		HumanRequestRecord::require_active_run(tx.as_mut(), run.id).await?;
		if !matches!(
			kind,
			"QUESTION" | "APPROVAL_REQUIRED" | "CONFIRMATION" | "INFORMATION_REQUEST"
		) {
			return Err(Error::Invalid("unknown human request kind".into()));
		}
		human_interaction::validate_prompt(prompt)?;
		let h: Option<HumanRequest> = {
			let query_bind_1 = Uuid::new_v4();
			let query_bind_2 = run.thread_id;
			let query_bind_3 = run.id;
			let query_bind_4 = kind;
			let query_bind_5 = prompt;
			let query_bind_6 = key;
			aidash_server::database::query_as(
				&reinhardt::query::Query::insert()
					.into_table(reinhardt::query::Alias::new("human_requests"))
					.columns([
						reinhardt::query::Alias::new("id"),
						reinhardt::query::Alias::new("thread_id"),
						reinhardt::query::Alias::new("run_id"),
						reinhardt::query::Alias::new("kind"),
						reinhardt::query::Alias::new("prompt"),
						reinhardt::query::Alias::new("request_key"),
						reinhardt::query::Alias::new("tenant"),
					])
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(Expr::value(query_bind_1.to_owned()))
							.expr(Expr::value(query_bind_2.to_owned()))
							.expr(Expr::value(query_bind_3.to_owned()))
							.expr(Expr::value(query_bind_4.to_owned()))
							.expr(Expr::value(query_bind_5.to_owned()))
							.expr(Expr::value(query_bind_6.to_owned()))
							.expr(crate::database::scope::tenant_of(
								"task_executions",
								"id",
								query_bind_3,
							))
							.to_owned(),
					)
					.on_conflict(
						reinhardt::query::OnConflict::columns([reinhardt::query::Alias::new(
							"request_key",
						)])
						.do_nothing()
						.to_owned(),
					)
					.returning_all()
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?
		};
		let h = match h {
			Some(h) => {
				self.run_event(
					tx,
					run.id,
					(run.is_local(self.deployment.as_str())).then_some(run.thread_id),
					"human.requested",
					json!(h),
				)
				.await?;
				h
			}
			None => {
				let query_bind_1 = key;
				aidash_server::database::query_as(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
						))
						.from(reinhardt::query::Alias::new("human_requests"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(request_key = ?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.fetch_one(&mut **tx)
				.await?
			}
		};
		if h.run_id != run.id || h.kind != kind || h.prompt != prompt {
			return Err(Error::Conflict(
				"human request key reused with different input".into(),
			));
		}
		Ok(h)
	}
}

#[cfg(test)]
#[path = "../tests/targeted_leases.rs"]
mod targeted_leases;

#[cfg(test)]
#[path = "../tests/team_wait_events.rs"]
mod team_wait_events;

#[cfg(test)]
#[path = "../tests/lease_races.rs"]
mod lease_races;

#[cfg(test)]
mod save_step_contention {
	use super::targeted_leases::run_fixtures::{insert_run, run};
	use super::{Error, Store, event_records};
	use crate::apps::execution::{
		models::{Event, Run as Record},
		tests::native_database::{DatabaseFixture, database},
	};
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::run_state::RunEventKind;
	use reinhardt::db::orm::Model;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use rstest::rstest;
	use std::time::Duration;
	use uuid::Uuid;

	enum AfterRefusal {
		Release,
		KeepBusy,
		LoseLease,
		ExpireLease,
	}

	#[rstest]
	#[case::tool_result(RunEventKind::ToolRecorded, AfterRefusal::Release)]
	#[case::model_response(RunEventKind::ModelCompleted, AfterRefusal::Release)]
	#[case::checkpoint(RunEventKind::GoalCheckpoint, AfterRefusal::Release)]
	#[case::persistent(RunEventKind::ToolRecorded, AfterRefusal::KeepBusy)]
	#[case::lost(RunEventKind::ToolRecorded, AfterRefusal::LoseLease)]
	#[case::expired(RunEventKind::ToolRecorded, AfterRefusal::ExpireLease)]
	#[tokio::test]
	async fn publication_refusal_rechecks_the_original_save(
		#[future] database: DatabaseFixture,
		run: Record,
		#[case] kind: RunEventKind,
		#[case] action: AfterRefusal,
	) {
		let db = database.await;
		db.tenant("acme").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://save-retry").unwrap(),
		)
		.await
		.unwrap();
		insert_run(&store.pool, &run).await;
		let worker = Uuid::new_v4();
		let mut run = store.lease_run(worker, 60).await.unwrap().unwrap();
		run.step += 1;

		// A fixture-only statement trigger counts rolled-back attempts and updates
		// matching no rows. Wait for an actual retry before releasing the key.
		let owner = db.owner_connection.clone().into_postgres().unwrap();
		for ddl in [
			"CREATE SEQUENCE step_writes",
			"CREATE FUNCTION count_step_writes() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
			 BEGIN PERFORM nextval('step_writes'); RETURN NULL; END $$",
			"CREATE TRIGGER count_step_writes BEFORE UPDATE OF step ON task_executions
			 FOR EACH STATEMENT EXECUTE FUNCTION count_step_writes()",
		] {
			sqlx::query(ddl).execute(&owner).await.unwrap();
		}
		let count = Query::select()
			.column("last_value")
			.from("step_writes")
			.to_string(PostgresQueryBuilder);
		let writes = async || {
			sqlx::query_scalar::<_, i64>(&count)
				.fetch_one(&owner)
				.await
				.unwrap()
		};
		let mut holder = db.begin_fixture().await;
		event_records::hold_sequence(&mut *holder).await;
		let save = async {
			if kind == RunEventKind::ToolRecorded {
				store.save_step_run(&TEST_FIXTURE, &run, worker, kind).await
			} else {
				store.save_run(&TEST_FIXTURE, &run, worker, kind).await
			}
		};
		let result = tokio::time::timeout(Duration::from_secs(10), async {
			tokio::pin!(save);
			tokio::select! {
				early = &mut save => panic!("step returned before retry: {early:?}"),
				_ = async {
					while writes().await < 2 {
						tokio::time::sleep(Duration::from_millis(5)).await;
					}
				} => {}
			}
			match action {
				AfterRefusal::Release => {
					holder.rollback().await.unwrap();
					return save.await;
				}
				AfterRefusal::KeepBusy => {}
				AfterRefusal::LoseLease => store
					.release_lease(&TEST_FIXTURE, run.id, worker)
					.await
					.unwrap(),
				AfterRefusal::ExpireLease => {
					// orm-query-exception: expire only this worker's lease by the database clock.
					let expire = Query::update()
						.table("run_leases")
						.value_expr(Alias::new("until"), Expr::current_timestamp())
						.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
						.and_where(Expr::col("owner").eq(Expr::value(worker)))
						.to_string(PostgresQueryBuilder);
					let mut tx = crate::database::scope::begin_fixture_deployment(&owner)
						.await
						.unwrap();
					let expired = sqlx::query(&expire).execute(&mut *tx).await.unwrap();
					assert_eq!(expired.rows_affected(), 1);
					tx.commit().await.unwrap();
				}
			}
			let result = save.await;
			holder.rollback().await.unwrap();
			result
		})
		.await
		.expect("the worker must yield and retry locally");
		let events = Event::objects()
			.filter(Event::field_kind().eq(kind.as_str()))
			.all_with_db(&mut db.lease.handle())
			.await
			.unwrap();
		if !matches!(action, AfterRefusal::Release) {
			if matches!(action, AfterRefusal::KeepBusy) {
				assert!(
					result.as_ref().is_err_and(event_records::yielded),
					"{result:?}"
				);
				assert!((2..=8).contains(&writes().await));
			} else {
				assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
			}
			assert!(events.is_empty());
			return;
		}
		let saved = result.unwrap();
		assert_eq!(saved.revision, run.revision + 1);
		assert_eq!(saved.step, run.step);
		assert_eq!(events.len(), 1);
		assert_eq!(events[0].data.0["run_id"], run.id.to_string());
		if kind == RunEventKind::GoalCheckpoint {
			assert_eq!(saved.lease_owner, Some(worker));
			let before = writes().await;
			let stale = store.save_run(&TEST_FIXTURE, &run, worker, kind).await;
			assert!(matches!(stale, Err(Error::Conflict(_))), "{stale:?}");
			assert_eq!(writes().await, before + 1, "never retry a stale revision");
		}
	}
}

#[cfg(test)]
#[path = "../tests/inbox_races.rs"]
mod inbox_races;

#[cfg(test)]
#[path = "../tests/store_tool_parallelism.rs"]
mod store_tool_parallelism;

#[cfg(test)]
#[path = "../tests/declined_calls.rs"]
mod declined_calls;

#[cfg(test)]
#[path = "../tests/unrecorded_calls.rs"]
mod unrecorded_calls;

#[cfg(test)]
#[path = "../tests/settlements.rs"]
mod settlements;

#[cfg(test)]
mod gateway_pool_tests;

/// Deployment opt-in for the role-prompt evaluation. Read only at Run admission.
pub(crate) fn role_prompts_enabled() -> bool {
	std::env::var("AIDASH_ROLE_PROMPTS").as_deref() == Ok("true")
}

impl Store {
	/// Read only at admission. Missing keys or malformed configuration leave
	/// the control rendering in place. A resumed Run never reads these flags.
	pub(crate) fn pin_native_cache(&self, context: &mut crate::context::Context) {
		let (Some(keys), Ok(config)) = (
			&self.cache_salt,
			std::env::var("AIDASH_NATIVE_CACHE_ROLLOUT"),
		) else {
			return;
		};
		match serde_json::from_str::<Vec<aidash_domain::projection::rollout::Route>>(&config) {
			Ok(routes) => context.pin_native_cache(&routes, keys.current()),
			Err(_) => {
				tracing::warn!("invalid AIDASH_NATIVE_CACHE_ROLLOUT, keeping control rendering")
			}
		}
	}
}
