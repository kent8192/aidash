//! Persistence for Script tool dependencies, example test receipts, and
//! invocation audit records (#1657).
//!
//! Covers `script_tool_dependencies`, `script_tool_tests`,
//! `script_tool_invocations` and `script_tool_agent_calls` created by
//! `registry/0141_script_tools.rs`. A transaction advisory lock serializes
//! idempotency checks per Node, caller, tool version and key, and ADR 0106
//! decides what a retry may do.

use crate::apps::registry::models::{
	ScriptToolAgentCallRow, ScriptToolDependencyRow, ScriptToolInvocationRow, ScriptToolTestRow,
};
use crate::apps::workspaces::models::Task as TaskRecord;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::database::native;
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::script::ScriptReplay;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as _;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Func, IntoIden as _, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// `caller_kind` of a call an Agent makes with its own Script tool. It runs in
/// that Agent's Run; every other kind gets a Run of the Script Runner.
pub(crate) const AGENT_CALLER: &str = "agent";
/// `caller_kind` of a call an app's screen makes, which runs in the App Pod.
pub(crate) const SCREEN_CALLER: &str = "viewer_token";

/// Pinned dependency lock bundle stored at registration time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScriptToolDependency {
	pub tenant: String,
	pub tool_id: String,
	pub tool_version: String,
	pub ecosystem: String,
	pub lock_digest: String,
	/// The stored bundle's `core_blobs` digest.
	pub digest: String,
	pub created_at: DateTime<Utc>,
}

/// Deterministic example test receipt stored for a Script tool version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScriptToolTestReceipt {
	pub tenant: String,
	pub tool_id: String,
	pub tool_version: String,
	pub name: String,
	pub passed: bool,
	pub output_digest: Option<String>,
	pub error: Option<String>,
	/// The image the Runner reported for this example.
	pub image_digest: String,
	pub ran_at: DateTime<Utc>,
}

/// Lifecycle state of one Script tool invocation (ADR 0106).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InvocationStatus {
	Running,
	Succeeded,
	/// It never started, so it changed nothing.
	Refused,
	Failed,
	Cancelled,
	/// It was sent, and how it ended is not known. `replay` says whether it may
	/// be made again.
	Uncertain,
}

impl InvocationStatus {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Running => "running",
			Self::Succeeded => "succeeded",
			Self::Refused => "refused",
			Self::Failed => "failed",
			Self::Cancelled => "cancelled",
			Self::Uncertain => "uncertain",
		}
	}

	pub fn parse(raw: &str) -> Result<Self> {
		match raw {
			"running" => Ok(Self::Running),
			"succeeded" => Ok(Self::Succeeded),
			"refused" => Ok(Self::Refused),
			"failed" => Ok(Self::Failed),
			"cancelled" => Ok(Self::Cancelled),
			"uncertain" => Ok(Self::Uncertain),
			other => Err(Error::Invalid(format!(
				"unknown script tool invocation status '{other}'"
			))),
		}
	}

	pub const fn is_terminal(self) -> bool {
		!matches!(self, Self::Running)
	}
}

/// Fields required to create one Script tool invocation audit record.
#[derive(Debug, Clone)]
pub struct NewInvocation<'a> {
	pub id: Uuid,
	pub tenant: &'a str,
	pub node: &'a str,
	pub tool_id: &'a str,
	pub tool_version: &'a str,
	pub run_id: Option<Uuid>,
	pub task_id: Option<Uuid>,
	pub duty_id: Option<Uuid>,
	pub caller_kind: &'a str,
	pub caller_subject: &'a str,
	pub parent_invocation_id: Option<Uuid>,
	pub input: &'a Value,
	pub idempotency_key: Option<&'a str>,
	pub replay: ScriptReplay,
	pub started_at: DateTime<Utc>,
}

impl NewInvocation<'_> {
	/// Whose idempotency keys these are: a Duty's, a Run's or a person's.
	fn caller_scope(&self) -> String {
		match (self.duty_id, self.run_id) {
			(Some(duty), _) => format!("duty:{duty}"),
			(None, Some(run)) => format!("run:{run}"),
			(None, None) => format!("subject:{}", self.caller_subject),
		}
	}
}

/// Stored audit record for one Script tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InvocationRecord {
	pub id: Uuid,
	pub tenant: String,
	pub node: String,
	pub tool_id: String,
	pub tool_version: String,
	pub run_id: Option<Uuid>,
	pub task_id: Option<Uuid>,
	pub duty_id: Option<Uuid>,
	pub caller_kind: String,
	pub caller_subject: String,
	#[serde(skip)]
	pub caller_scope: String,
	pub parent_invocation_id: Option<Uuid>,
	#[serde(skip)]
	pub input: Value,
	#[serde(skip)]
	pub request_digest: String,
	pub output: Option<Value>,
	pub dispatched_at: Option<DateTime<Utc>>,
	/// The image the Runner reported; empty until the command ended.
	pub image_digest: Option<String>,
	pub idempotency_key: Option<String>,
	pub replay: ScriptReplay,
	pub status: InvocationStatus,
	pub error: Option<String>,
	pub logs: Value,
	pub started_at: DateTime<Utc>,
	pub ended_at: Option<DateTime<Utc>>,
}

/// Outcome of attempting to start an invocation with ADR 0106 deduplication.
#[derive(Debug, Clone, PartialEq)]
pub enum StartInvocationOutcome {
	/// A new `running` invocation row was created.
	Started(InvocationRecord),
	/// The same caller already made this call with the same input and key.
	Deduplicated(InvocationRecord),
	/// An existing invocation for this idempotency key is `uncertain` (or an
	/// `unsafe` call whose outcome cannot be proven safe to replay).
	UncertainConflict(InvocationRecord),
}

fn parse_replay(raw: &str) -> Result<ScriptReplay> {
	match raw {
		"read_only" => Ok(ScriptReplay::ReadOnly),
		"idempotent" => Ok(ScriptReplay::Idempotent),
		"unsafe" => Ok(ScriptReplay::Unsafe),
		other => Err(Error::Invalid(format!(
			"unknown script tool replay mode '{other}'"
		))),
	}
}

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

impl From<ScriptToolDependencyRow> for ScriptToolDependency {
	fn from(row: ScriptToolDependencyRow) -> Self {
		Self {
			tenant: row.tenant,
			tool_id: row.tool_id,
			tool_version: row.tool_version,
			ecosystem: row.ecosystem,
			lock_digest: row.lock_digest,
			digest: row.digest,
			created_at: row.created_at,
		}
	}
}

impl From<ScriptToolTestRow> for ScriptToolTestReceipt {
	fn from(row: ScriptToolTestRow) -> Self {
		Self {
			tenant: row.tenant,
			tool_id: row.tool_id,
			tool_version: row.tool_version,
			name: row.name,
			passed: row.passed,
			output_digest: row.output_digest,
			error: row.error,
			image_digest: row.image_digest,
			ran_at: row.ran_at,
		}
	}
}

fn invocation_from_row(row: &native::Row) -> Result<InvocationRecord> {
	let replay: String = row.try_get("replay")?;
	let status: String = row.try_get("status")?;
	Ok(InvocationRecord {
		id: row.try_get("id")?,
		tenant: row.try_get("tenant")?,
		node: row.try_get("node")?,
		tool_id: row.try_get("tool_id")?,
		tool_version: row.try_get("tool_version")?,
		run_id: row.try_get("run_id")?,
		task_id: row.try_get("task_id")?,
		duty_id: row.try_get("duty_id")?,
		caller_kind: row.try_get("caller_kind")?,
		caller_subject: row.try_get("caller_subject")?,
		caller_scope: row.try_get("caller_scope")?,
		parent_invocation_id: row.try_get("parent_invocation_id")?,
		input: row.try_get("input")?,
		request_digest: row.try_get("request_digest")?,
		output: row.try_get("output")?,
		dispatched_at: row.try_get("dispatched_at")?,
		image_digest: row.try_get("image_digest")?,
		idempotency_key: row.try_get("idempotency_key")?,
		replay: parse_replay(&replay)?,
		status: InvocationStatus::parse(&status)?,
		error: row.try_get("error")?,
		logs: row.try_get("logs")?,
		started_at: row.try_get("started_at")?,
		ended_at: row.try_get("ended_at")?,
	})
}

const DEP_COLUMNS: [&str; 7] = [
	"tenant",
	"tool_id",
	"tool_version",
	"ecosystem",
	"lock_digest",
	"digest",
	"created_at",
];

const TEST_COLUMNS: [&str; 9] = [
	"tenant",
	"tool_id",
	"tool_version",
	"name",
	"passed",
	"output_digest",
	"error",
	"image_digest",
	"ran_at",
];

const INVOCATION_COLUMNS: [&str; 24] = [
	"id",
	"tenant",
	"node",
	"tool_id",
	"tool_version",
	"run_id",
	"task_id",
	"duty_id",
	"caller_kind",
	"caller_subject",
	"caller_scope",
	"parent_invocation_id",
	"input",
	"request_digest",
	"output",
	"dispatched_at",
	"image_digest",
	"idempotency_key",
	"replay",
	"status",
	"error",
	"logs",
	"started_at",
	"ended_at",
];

/// Inserts a dependency lock bundle for a Script tool version. Re-inserting
/// identical bytes is idempotent; conflicting digests fail.
pub(crate) async fn record_dependency(
	tx: &mut dyn TransactionExecutor,
	dep: &ScriptToolDependency,
) -> Result<()> {
	let inserted = native::query(
		&Query::insert()
			.into_table(Alias::new("script_tool_dependencies"))
			.columns(DEP_COLUMNS.map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(dep.tenant.as_str()))
					.expr(Expr::value(dep.tool_id.as_str()))
					.expr(Expr::value(dep.tool_version.as_str()))
					.expr(Expr::value(dep.ecosystem.as_str()))
					.expr(Expr::value(dep.lock_digest.as_str()))
					.expr(Expr::value(dep.digest.as_str()))
					.expr(Expr::value(dep.created_at))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::columns(
					["tenant", "tool_id", "tool_version", "ecosystem"].map(Alias::new),
				)
				.do_nothing()
				.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if inserted == 1 {
		return Ok(());
	}
	let existing = ScriptToolDependencyRow::objects()
		.filter(ScriptToolDependencyRow::field_tenant().eq(dep.tenant.clone()))
		.filter(ScriptToolDependencyRow::field_tool_id().eq(dep.tool_id.clone()))
		.filter(ScriptToolDependencyRow::field_tool_version().eq(dep.tool_version.clone()))
		.filter(ScriptToolDependencyRow::field_ecosystem().eq(dep.ecosystem.clone()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| Error::Conflict("script tool dependency row vanished".into()))?;
	if existing.lock_digest != dep.lock_digest || existing.digest != dep.digest {
		return Err(Error::Conflict(format!(
			"script tool {}@{} already pins a different {} dependency bundle",
			dep.tool_id, dep.tool_version, dep.ecosystem
		)));
	}
	Ok(())
}

/// Lists all dependency lock bundles pinned for a Script tool version.
pub(crate) async fn list_dependencies(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
) -> Result<Vec<ScriptToolDependency>> {
	Ok(ScriptToolDependencyRow::objects()
		.filter(ScriptToolDependencyRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolDependencyRow::field_tool_id().eq(tool_id.to_owned()))
		.filter(ScriptToolDependencyRow::field_tool_version().eq(tool_version.to_owned()))
		.order_by(&["ecosystem"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(Into::into)
		.collect())
}

/// Inserts one deterministic example test receipt for a Script tool version.
/// Re-recording an identical receipt is idempotent; changing a stored receipt
/// fails because registered versions are immutable.
pub async fn record_test_receipt(
	tx: &mut dyn TransactionExecutor,
	receipt: &ScriptToolTestReceipt,
) -> Result<()> {
	let inserted = native::query(
		&Query::insert()
			.into_table(Alias::new("script_tool_tests"))
			.columns(TEST_COLUMNS.map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(receipt.tenant.as_str()))
					.expr(Expr::value(receipt.tool_id.as_str()))
					.expr(Expr::value(receipt.tool_version.as_str()))
					.expr(Expr::value(receipt.name.as_str()))
					.expr(Expr::value(receipt.passed))
					.expr(Expr::value(receipt.output_digest.clone()))
					.expr(Expr::value(receipt.error.clone()))
					.expr(Expr::value(receipt.image_digest.as_str()))
					.expr(Expr::value(receipt.ran_at))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::columns(["tenant", "tool_id", "tool_version", "name"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if inserted == 1 {
		return Ok(());
	}
	let existing: ScriptToolTestReceipt = ScriptToolTestRow::objects()
		.filter(ScriptToolTestRow::field_tenant().eq(receipt.tenant.clone()))
		.filter(ScriptToolTestRow::field_tool_id().eq(receipt.tool_id.clone()))
		.filter(ScriptToolTestRow::field_tool_version().eq(receipt.tool_version.clone()))
		.filter(ScriptToolTestRow::field_name().eq(receipt.name.clone()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| Error::Conflict("script tool test receipt row vanished".into()))?
		.into();
	if existing.passed != receipt.passed
		|| existing.output_digest != receipt.output_digest
		|| existing.error != receipt.error
	{
		return Err(Error::Conflict(format!(
			"script tool {}@{} test '{}' already has a different recorded receipt",
			receipt.tool_id, receipt.tool_version, receipt.name
		)));
	}
	Ok(())
}

/// Lists all example test receipts recorded for a Script tool version.
pub(crate) async fn list_tests(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
) -> Result<Vec<ScriptToolTestReceipt>> {
	Ok(ScriptToolTestRow::objects()
		.filter(ScriptToolTestRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolTestRow::field_tool_id().eq(tool_id.to_owned()))
		.filter(ScriptToolTestRow::field_tool_version().eq(tool_version.to_owned()))
		.order_by(&["name"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(Into::into)
		.collect())
}

/// Returns true only when at least one example test receipt exists and all passed.
pub(crate) fn all_tests_passed(receipts: &[ScriptToolTestReceipt]) -> bool {
	!receipts.is_empty() && receipts.iter().all(|receipt| receipt.passed)
}

async fn lock_idempotency_key(
	tx: &mut dyn TransactionExecutor,
	input: &NewInvocation<'_>,
	caller_scope: &str,
	key: &str,
) -> Result<()> {
	// The parts are free text, so JSON keeps their boundaries.
	let lock_key = serde_json::to_string(&(
		"script_tool_invocation",
		input.tenant,
		input.node,
		caller_scope,
		input.tool_id,
		input.tool_version,
		key,
	))?;
	lock_order::queries::advisory_xact_late(
		tx,
		LockResource::AdvisoryScriptToolCall,
		LockKey::Text(lock_key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(lock_key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await
}

/// Starts a Script tool invocation, or returns the one the same caller already
/// made with this key. A key belongs to one Node, caller, tool version and
/// input: a different input under the same key is refused.
///
/// Follows ADR 0106: an `uncertain` prior record (or a failed/cancelled `unsafe`
/// invocation whose side effect is not proven absent) returns
/// [`StartInvocationOutcome::UncertainConflict`] so callers never silently replay.
pub(crate) async fn start_invocation(
	tx: &mut dyn TransactionExecutor,
	input: NewInvocation<'_>,
) -> Result<StartInvocationOutcome> {
	let caller_scope = input.caller_scope();
	let request_digest = aidash_domain::registry::rules::digest(input.input);
	if let Some(key) = input.idempotency_key {
		if key.trim().is_empty() || key.contains('\0') || key.len() > 256 {
			return Err(Error::Invalid(
				"idempotency_key must be 1..=256 bytes without NUL".into(),
			));
		}
		lock_idempotency_key(tx, &input, &caller_scope, key).await?;
		let existing = native::query(
			// orm-query-exception: one decoder also reads the rows `lock_order` locks
			&Query::select()
				.columns(INVOCATION_COLUMNS.map(Alias::new))
				.from(Alias::new("script_tool_invocations"))
				.and_where(Expr::col("tenant").eq(Expr::value(input.tenant)))
				.and_where(Expr::col("node").eq(Expr::value(input.node)))
				.and_where(Expr::col("caller_scope").eq(Expr::value(caller_scope.as_str())))
				.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
				.and_where(Expr::col("tool_id").eq(Expr::value(input.tool_id)))
				.and_where(Expr::col("tool_version").eq(Expr::value(input.tool_version)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.map(|row| invocation_from_row(&row))
		.transpose()?;
		if let Some(record) = existing {
			if record.request_digest != request_digest {
				return Err(Error::Conflict(
					"this idempotency_key was already used with a different input".into(),
				));
			}
			if record.replay == ScriptReplay::Unsafe
				&& matches!(
					record.status,
					InvocationStatus::Failed
						| InvocationStatus::Cancelled
						| InvocationStatus::Uncertain
				) {
				return Ok(StartInvocationOutcome::UncertainConflict(record));
			}
			return Ok(StartInvocationOutcome::Deduplicated(record));
		}
	}

	let record = InvocationRecord {
		id: input.id,
		tenant: input.tenant.to_owned(),
		node: input.node.to_owned(),
		tool_id: input.tool_id.to_owned(),
		tool_version: input.tool_version.to_owned(),
		run_id: input.run_id,
		task_id: input.task_id,
		duty_id: input.duty_id,
		caller_kind: input.caller_kind.to_owned(),
		caller_subject: input.caller_subject.to_owned(),
		caller_scope,
		parent_invocation_id: input.parent_invocation_id,
		input: input.input.clone(),
		request_digest,
		output: None,
		dispatched_at: None,
		image_digest: None,
		idempotency_key: input.idempotency_key.map(str::to_owned),
		replay: input.replay,
		status: InvocationStatus::Running,
		error: None,
		logs: json!([]),
		started_at: input.started_at,
		ended_at: None,
	};
	native::query(
		&Query::insert()
			.into_table(Alias::new("script_tool_invocations"))
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(record.id))
					.expr(Expr::value(record.tenant.as_str()))
					.expr(Expr::value(record.node.as_str()))
					.expr(Expr::value(record.tool_id.as_str()))
					.expr(Expr::value(record.tool_version.as_str()))
					.expr(Expr::value(record.run_id))
					.expr(Expr::value(record.task_id))
					.expr(Expr::value(record.duty_id))
					.expr(Expr::value(record.caller_kind.as_str()))
					.expr(Expr::value(record.caller_subject.as_str()))
					.expr(Expr::value(record.caller_scope.as_str()))
					.expr(Expr::value(record.parent_invocation_id))
					.expr(Expr::value(record.input.clone()))
					.expr(Expr::value(record.request_digest.as_str()))
					.expr(Expr::value(record.output.clone()))
					.expr(Expr::value(record.dispatched_at))
					.expr(Expr::value(record.image_digest.clone()))
					.expr(Expr::value(record.idempotency_key.clone()))
					.expr(Expr::value(record.replay.as_str()))
					.expr(Expr::value(record.status.as_str()))
					.expr(Expr::value(record.error.clone()))
					.expr(Expr::value(record.logs.clone()))
					.expr(Expr::value(record.started_at))
					.expr(Expr::value(record.ended_at))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(StartInvocationOutcome::Started(record))
}

/// Binds a new invocation to the Run and Task that execute it. The Task is the
/// only thing settlement trusts, so it is written once.
pub(crate) async fn bind_execution(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	run: Uuid,
	task: Uuid,
) -> Result<()> {
	let bound = native::query(
		&Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("run_id"), Expr::value(run))
			.value_expr(Alias::new("task_id"), Expr::value(task))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())))
			.and_where(Expr::col("dispatched_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if bound == 1 {
		Ok(())
	} else {
		Err(Error::Conflict(format!(
			"script tool invocation {id} already runs"
		)))
	}
}

/// Whether a command may go to the Runner.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Dispatch {
	/// It goes there now, for the first time.
	First,
	/// It went there before, so its outcome may already exist.
	Repeated,
	/// The call ended meanwhile, so nothing may be sent.
	Ended(Box<InvocationRecord>),
}

/// Records that the command goes to the Runner now, unless its call ended.
pub(crate) async fn mark_dispatched(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	at: DateTime<Utc>,
) -> Result<Dispatch> {
	let marked = native::query(
		&Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("dispatched_at"), Expr::value(at))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())))
			.and_where(Expr::col("dispatched_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if marked == 1 {
		return Ok(Dispatch::First);
	}
	let record = get_invocation(tx, tenant, id)
		.await?
		.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))?;
	Ok(if record.status.is_terminal() {
		Dispatch::Ended(Box::new(record))
	} else {
		Dispatch::Repeated
	})
}

/// Whether nothing but the called script runs in the call's Run and Pod. An
/// Agent's own call shares them with the Agent, and an app's call with its server.
pub(crate) fn runs_alone(record: &InvocationRecord) -> bool {
	record.caller_kind != AGENT_CALLER && record.caller_kind != SCREEN_CALLER
}

/// The invocation a script-runner Task was made for. A Tool call an Agent
/// makes itself also names its Task, so those are left out.
pub(crate) async fn invocation_of_task(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<InvocationRecord>> {
	native::query(
		// orm-query-exception: one decoder also reads the rows `lock_order` locks
		&Query::select()
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("caller_kind").ne(Expr::value(AGENT_CALLER)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| invocation_from_row(&row))
	.transpose()
}

/// Locks the invocations of a Task's own Runs that have not ended. The Run ties
/// the row to its Tenant and Task, so a row naming another Run's Task is left.
/// It never waits: the caller already holds Task and Run locks.
pub(crate) async fn lock_running(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Vec<InvocationRecord>> {
	let (calls, runs) = (
		Alias::new("script_tool_invocations"),
		Alias::new("task_executions"),
	);
	let mut query = Query::select();
	for column in INVOCATION_COLUMNS {
		query.column((calls.clone(), Alias::new(column)));
	}
	let open = query
		.from(calls.clone())
		.inner_join(
			runs.clone(),
			Expr::col((runs.clone(), Alias::new("id")))
				.equals((calls.clone(), Alias::new("run_id")))
				.and(
					Expr::col((runs.clone(), Alias::new("tenant")))
						.equals((calls.clone(), Alias::new("tenant"))),
				)
				.and(
					Expr::col((runs, Alias::new("task_id")))
						.equals((calls.clone(), Alias::new("task_id"))),
				),
		)
		.and_where(Expr::col((calls.clone(), Alias::new("task_id"))).eq(Expr::value(task)))
		.and_where(
			Expr::col((calls.clone(), Alias::new("status")))
				.eq(Expr::value(InvocationStatus::Running.as_str())),
		)
		.order_by((calls, Alias::new("id")), Order::Asc)
		.to_owned();
	crate::database::contention::row(
		"script_tool_invocations",
		task,
		lock_order::query_all(
			tx,
			LockResource::ScriptToolInvocations,
			vec![LockKey::All],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			open,
			Some(&["script_tool_invocations"]),
			None,
		),
	)
	.await?
	.iter()
	.map(invocation_from_row)
	.collect()
}

/// The tool `from` calls and the tools of every call above it, through the
/// stored parent links (#1657 d22). A link is written once and names an older
/// row, so the walk ends.
pub(crate) async fn calls_above(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	from: Option<Uuid>,
) -> Result<Vec<EntityRef>> {
	let mut above = vec![];
	let mut next = from;
	while let Some(id) = next {
		let Some(record) = get_invocation(tx, tenant, id).await? else {
			return Err(Error::Conflict(format!(
				"script tool invocation {id} above this call is missing"
			)));
		};
		above.push(EntityRef {
			id: record.tool_id,
			version: record.tool_version,
		});
		next = record.parent_invocation_id;
	}
	Ok(above)
}

/// The Agents that work on `task` and on every Task above it, with the
/// generation depth of each. A Registry Agent has depth 0.
pub(crate) async fn agents_above(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Option<Uuid>,
) -> Result<Vec<(EntityRef, i32)>> {
	let mut above = vec![];
	let mut next = task;
	while let Some(task) = next {
		let rows = native::query(
			&Query::select()
				.columns(["agent_id", "agent_version"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for row in rows {
			let agent = EntityRef {
				id: row.try_get("agent_id")?,
				version: row.try_get("agent_version")?,
			};
			let depth: Option<Option<i32>> = native::query_scalar(
				&Query::select()
					.expr(Func::max(Expr::col("depth").into()))
					.from(Alias::new("generation_requests"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
					.and_where(Expr::col("agent_id").eq(Expr::value(agent.id.as_str())))
					.and_where(Expr::col("agent_version").eq(Expr::value(agent.version.as_str())))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			above.push((agent, depth.flatten().unwrap_or(0)));
		}
		next = task_parent(tx, tenant, task).await?;
	}
	Ok(above)
}

async fn task_parent(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<Uuid>> {
	if let Some(parent) = TaskRecord::objects()
		.filter(TaskRecord::field_tenant().eq(tenant.to_owned()))
		.filter(TaskRecord::field_id().eq(task))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.and_then(|task| task.parent_id)
	{
		return Ok(Some(parent));
	}
	// When a script inside a Subnode Thread starts an Agent or Script tool in a
	// fresh Thread, `tasks.parent_id` is None; trace back through the call rows.
	if let Some(caller) = ScriptToolAgentCallRow::objects()
		.filter(ScriptToolAgentCallRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolAgentCallRow::field_task_id().eq(task))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.and_then(|call| call.caller_task_id)
	{
		return Ok(Some(caller));
	}
	let parent_invocation = ScriptToolInvocationRow::objects()
		.filter(ScriptToolInvocationRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolInvocationRow::field_task_id().eq(Some(task)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.and_then(|call| call.parent_invocation_id);
	match parent_invocation {
		Some(id) => Ok(get_invocation(tx, tenant, id)
			.await?
			.and_then(|c| c.task_id)),
		None => Ok(None),
	}
}

/// The Script tool call a Task works under, looked up through the Tasks above
/// it. `None` when no script started any of them.
pub(crate) async fn call_of_task(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<Uuid>> {
	let mut next = Some(task);
	while let Some(task) = next {
		if let Some(call) = agent_call(tx, tenant, task).await? {
			return Ok(call.parent_invocation_id);
		}
		next = task_parent(tx, tenant, task).await?;
	}
	Ok(None)
}

/// Holds a running call open until this transaction ends, so work it starts is
/// seen by whatever ends it. `Conflict` when it has ended.
pub(crate) async fn hold_running(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<InvocationRecord> {
	let keys = vec![LockKey::Uuid(id)];
	let behavior = lock_order::late_in(tx, LockResource::ScriptToolInvocations, &keys).await?;
	lock_order::query_optional(
		tx,
		LockResource::ScriptToolInvocations,
		keys,
		LockMode::Share,
		behavior,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
		None,
	)
	.await?
	.map(|row| invocation_from_row(&row))
	.transpose()?
	.filter(|record| record.status == InvocationStatus::Running)
	.ok_or_else(|| Error::Conflict("the Script tool call that asked for this has ended".into()))
}

/// A child Agent Task a Script tool or an app started.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgentCall {
	pub task_id: Uuid,
	pub tenant: String,
	pub node: String,
	pub run_id: Option<Uuid>,
	pub parent_invocation_id: Option<Uuid>,
	/// The Task whose work includes the call.
	pub caller_task_id: Option<Uuid>,
	pub caller_subject: String,
	/// The Generation Policy and draft a Generated Agent was asked for with.
	pub draft_digest: Option<String>,
	/// All that was asked, so that a key names one request.
	pub request_digest: String,
	pub output_schema: Option<Value>,
	/// The key `agent.completed` carries; set exactly for detached calls.
	pub event_key: Option<String>,
	pub detached: bool,
	/// When its caller stopped waiting. No Agent starts on the Task after it.
	pub stopped_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
}

const AGENT_CALL_COLUMNS: [&str; 14] = [
	"task_id",
	"tenant",
	"node",
	"run_id",
	"parent_invocation_id",
	"caller_task_id",
	"caller_subject",
	"draft_digest",
	"request_digest",
	"output_schema",
	"event_key",
	"detached",
	"stopped_at",
	"created_at",
];

impl From<ScriptToolAgentCallRow> for AgentCall {
	fn from(row: ScriptToolAgentCallRow) -> Self {
		Self {
			task_id: row.task_id,
			tenant: row.tenant,
			node: row.node,
			run_id: row.run_id,
			parent_invocation_id: row.parent_invocation_id,
			caller_task_id: row.caller_task_id,
			caller_subject: row.caller_subject,
			draft_digest: row.draft_digest,
			request_digest: row.request_digest,
			event_key: row.event_key,
			detached: row.detached,
			stopped_at: row.stopped_at,
			created_at: row.created_at,
			output_schema: row.output_schema.map(|schema| schema.0),
		}
	}
}

/// Links a child Agent Task to the call that started it. False when the Task
/// already has a link: a repeated call with the same key finds the same Task.
pub(crate) async fn record_agent_call(
	tx: &mut dyn TransactionExecutor,
	call: &AgentCall,
) -> Result<bool> {
	let inserted = native::query(
		&Query::insert()
			.into_table(Alias::new("script_tool_agent_calls"))
			.columns(AGENT_CALL_COLUMNS.map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(call.task_id))
					.expr(Expr::value(call.tenant.as_str()))
					.expr(Expr::value(call.node.as_str()))
					.expr(Expr::value(call.run_id))
					.expr(Expr::value(call.parent_invocation_id))
					.expr(Expr::value(call.caller_task_id))
					.expr(Expr::value(call.caller_subject.as_str()))
					.expr(Expr::value(call.draft_digest.clone()))
					.expr(Expr::value(call.request_digest.as_str()))
					.expr(Expr::value(call.output_schema.clone()))
					.expr(Expr::value(call.event_key.clone()))
					.expr(Expr::value(call.detached))
					.expr(Expr::value(call.stopped_at))
					.expr(Expr::value(call.created_at))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::columns([Alias::new("task_id")])
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	Ok(inserted == 1)
}

/// The link of a child Agent Task, if a script or an app started it.
pub(crate) async fn agent_call(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<AgentCall>> {
	Ok(ScriptToolAgentCallRow::objects()
		.filter(ScriptToolAgentCallRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolAgentCallRow::field_task_id().eq(task))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.map(Into::into))
}

/// Refuses a Task whose caller no longer waits, and holds the link until this
/// transaction ends. A Task no script started passes.
pub(crate) async fn hold_wanted(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	let keys = vec![LockKey::Uuid(task)];
	let behavior = lock_order::late_in(tx, LockResource::ScriptToolAgentCalls, &keys).await?;
	let stopped: Option<Option<DateTime<Utc>>> = lock_order::scalar_optional(
		tx,
		LockResource::ScriptToolAgentCalls,
		keys,
		LockMode::Share,
		behavior,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column(Alias::new("stopped_at"))
			.from(Alias::new("script_tool_agent_calls"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_owned(),
	)
	.await?;
	if stopped.flatten().is_some() {
		return Err(Error::Conflict(
			"the script that asked for this Agent no longer waits for it".into(),
		));
	}
	Ok(())
}

/// Records that nobody waits for these Agents, so one still being generated
/// never starts. It does not wait for a link another transaction holds.
pub(crate) async fn stop_agent_calls(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tasks: &[Uuid],
	at: DateTime<Utc>,
) -> Result<()> {
	let Some(first) = tasks.first() else {
		return Ok(());
	};
	let wanted = || Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value));
	// orm-query-exception: `lock_order` adds the row lock to this query
	let links = Query::select()
		.column(Alias::new("task_id"))
		.from(Alias::new("script_tool_agent_calls"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(wanted())
		.order_by(Alias::new("task_id"), Order::Asc)
		.to_owned();
	crate::database::contention::row(
		"script_tool_agent_calls",
		*first,
		lock_order::scalar_all::<Uuid>(
			tx,
			LockResource::ScriptToolAgentCalls,
			tasks.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::Update,
			Some(NonBlocking::Nowait),
			links,
		),
	)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new("script_tool_agent_calls"))
			.value_expr(Alias::new("stopped_at"), Expr::value(at))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(wanted())
			.and_where(Expr::col("stopped_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// The Generated Agent an earlier call of the same Task got for the same
/// Generation Policy and draft, while it is still in service (#1657 d19).
pub(crate) async fn drafted_agent(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	caller_task: Uuid,
	draft_digest: &str,
) -> Result<Option<EntityRef>> {
	let (requests, calls) = (
		Alias::new("generation_requests"),
		Alias::new("script_tool_agent_calls"),
	);
	native::query(
		&Query::select()
			.column((requests.clone(), Alias::new("agent_id")))
			.column((requests.clone(), Alias::new("agent_version")))
			.from(requests.clone())
			.inner_join(
				calls.clone(),
				Expr::col((calls.clone(), Alias::new("task_id")))
					.equals((requests.clone(), Alias::new("local_task_id"))),
			)
			.and_where(Expr::col((calls.clone(), Alias::new("tenant"))).eq(Expr::value(tenant)))
			.and_where(
				Expr::col((calls.clone(), Alias::new("caller_task_id")))
					.eq(Expr::value(caller_task)),
			)
			.and_where(Expr::col((calls, Alias::new("draft_digest"))).eq(Expr::value(draft_digest)))
			.and_where(Expr::col((requests.clone(), Alias::new("tenant"))).eq(Expr::value(tenant)))
			.and_where(Expr::col((requests.clone(), Alias::new("status"))).eq("ACTIVE"))
			.order_by((requests, Alias::new("created_at")), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| {
		Ok(EntityRef {
			id: row.try_get("agent_id")?,
			version: row.try_get("agent_version")?,
		})
	})
	.transpose()
}

/// The Tasks an invocation waits for: Agents it runs and Script tools it calls.
/// Detached Agents go on by themselves.
pub(crate) async fn waited_tasks(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	invocation: Uuid,
) -> Result<Vec<Uuid>> {
	let mut tasks: Vec<Uuid> = ScriptToolAgentCallRow::objects()
		.filter(ScriptToolAgentCallRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolAgentCallRow::field_parent_invocation_id().eq(Some(invocation)))
		.filter(ScriptToolAgentCallRow::field_detached().eq(false))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|call| call.task_id)
		.collect();
	let commands = ScriptToolInvocationRow::objects()
		.filter(ScriptToolInvocationRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolInvocationRow::field_parent_invocation_id().eq(Some(invocation)))
		.filter(ScriptToolInvocationRow::field_status().eq(InvocationStatus::Running.as_str()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	tasks.extend(
		commands
			.into_iter()
			.filter(|call| call.caller_kind != AGENT_CALLER)
			.filter_map(|call| call.task_id),
	);
	tasks.sort_unstable();
	Ok(tasks)
}

/// Fetches a single Script tool invocation scoped to `tenant`.
pub(crate) async fn get_invocation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<InvocationRecord>> {
	native::query(
		// orm-query-exception: one decoder also reads the rows `lock_order` locks
		&Query::select()
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| invocation_from_row(&row))
	.transpose()
}

/// One page of a tool version's invocations, newest first, after `before`.
/// Callers decide per row who may see it, so this is not a page a person gets.
pub(crate) async fn invocations_before(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(tool_id, tool_version): (&str, &str),
	before: Option<(DateTime<Utc>, Uuid)>,
	limit: u64,
) -> Result<Vec<InvocationRecord>> {
	let mut query = Query::select();
	query
		.columns(INVOCATION_COLUMNS.map(Alias::new))
		.from(Alias::new("script_tool_invocations"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("tool_id").eq(Expr::value(tool_id)))
		.and_where(Expr::col("tool_version").eq(Expr::value(tool_version)))
		.order_by(Alias::new("started_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(limit);
	if let Some((started_at, id)) = before {
		query.cond_where(
			Condition::any()
				.add(Expr::col("started_at").lt(Expr::value(started_at)))
				.add(
					Condition::all()
						.add(Expr::col("started_at").eq(Expr::value(started_at)))
						.add(Expr::col("id").lt(Expr::value(id))),
				),
		);
	}
	native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *tx)
		.await?
		.iter()
		.map(invocation_from_row)
		.collect()
}

/// How an invocation ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ending<'a> {
	pub status: InvocationStatus,
	/// The checked output of a succeeded call.
	pub output: Option<&'a Value>,
	pub error: Option<&'a str>,
	/// The image the Runner reported, when it answered.
	pub image_digest: Option<&'a str>,
}

impl<'a> Ending<'a> {
	pub(crate) const fn without_output(status: InvocationStatus, error: Option<&'a str>) -> Self {
		Self {
			status,
			output: None,
			error,
			image_digest: None,
		}
	}
}

/// Moves a `running` invocation to its terminal status. `None` when it had
/// already ended: the first ending stands, so a late one changes nothing.
pub(crate) async fn finish_invocation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	ending: Ending<'_>,
	ended_at: DateTime<Utc>,
) -> Result<Option<InvocationRecord>> {
	finish(tx, tenant, id, ending, ended_at, false).await
}

/// Ends a `running` invocation as refused if nobody has sent its command.
/// `None` when it had ended, or when another worker sent it: only the Runner
/// knows how that one ends.
pub(crate) async fn refuse_unsent(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	reason: &str,
	ended_at: DateTime<Utc>,
) -> Result<Option<InvocationRecord>> {
	let refused = Ending::without_output(InvocationStatus::Refused, Some(reason));
	finish(tx, tenant, id, refused, ended_at, true).await
}

async fn finish(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	ending: Ending<'_>,
	ended_at: DateTime<Utc>,
	only_unsent: bool,
) -> Result<Option<InvocationRecord>> {
	if !ending.status.is_terminal() {
		return Err(Error::Invalid(
			"finish_invocation requires a terminal status".into(),
		));
	}
	let mut update = Query::update();
	update
		.table(Alias::new("script_tool_invocations"))
		.value_expr(Alias::new("status"), Expr::value(ending.status.as_str()))
		.value_expr(Alias::new("output"), Expr::value(ending.output.cloned()))
		.value_expr(
			Alias::new("error"),
			Expr::value(ending.error.map(str::to_owned)),
		)
		.value_expr(
			Alias::new("image_digest"),
			Expr::value(ending.image_digest.map(str::to_owned)),
		)
		.value_expr(Alias::new("ended_at"), Expr::value(ended_at))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())));
	if only_unsent {
		update.and_where(Expr::col("dispatched_at").is_null());
	}
	let affected = native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await?
		.rows_affected();
	if affected == 0 {
		return Ok(None);
	}
	get_invocation(tx, tenant, id).await
}

/// Ends the calls of screens that began before `before` and never ended, because
/// their process did. They have no Run whose end would settle them.
pub(crate) async fn end_lost_screen_calls(
	outside: &mut aidash_application::OutsideTx,
	pool: &native::Pool,
	before: DateTime<Utc>,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let lost = |status: InvocationStatus, may_have_changed: bool| {
		let unknown = Expr::col("replay")
			.eq(Expr::value(ScriptReplay::Unsafe.as_str()))
			.and(Expr::col("dispatched_at").is_not_null());
		Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("status"), Expr::value(status.as_str()))
			.value_expr(
				Alias::new("error"),
				Expr::value("Aidash stopped while the tool ran"),
			)
			.value_expr(Alias::new("ended_at"), Expr::value(Utc::now()))
			.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())))
			.and_where(Expr::col("run_id").is_null())
			.and_where(Expr::col("started_at").lt(Expr::value(before)))
			.and_where(if may_have_changed {
				unknown
			} else {
				unknown.not()
			})
			.to_string(PostgresQueryBuilder)
	};
	for statement in [
		lost(InvocationStatus::Uncertain, true),
		lost(InvocationStatus::Failed, false),
	] {
		native::query(&statement)
			.execute(pool.in_scope_with(outside, &scope))
			.await?;
	}
	Ok(())
}

/// The most log lines and bytes one call keeps.
const MAX_LOG_LINES: usize = 1_000;
const MAX_LOG_BYTES: usize = 1024 * 1024;

/// Adds `entry` to a call's log. A full log gets one last line that says so and
/// takes nothing after it. Whether `entry` was kept.
fn add_line(logs: &mut Vec<Value>, entry: Value) -> bool {
	let size = |line: &Value| line.to_string().len();
	if logs.last().is_some_and(|last| last["truncated"] == true) {
		return false;
	}
	let bytes: usize = logs.iter().map(size).sum();
	if logs.len() < MAX_LOG_LINES && bytes + size(&entry) <= MAX_LOG_BYTES {
		logs.push(entry);
		return true;
	}
	logs.push(json!({
		"ts": entry["ts"],
		"level": "warn",
		"message": "The log is full. Later lines are not kept.",
		"truncated": true,
	}));
	false
}

/// Appends one log line to a running invocation of `run`. The row lock orders
/// it against the ending, and an ended call takes no more lines. False when the
/// log is full.
pub(crate) async fn append_log(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(id, run): (Uuid, Uuid),
	entry: Value,
) -> Result<bool> {
	let current = lock_order::query_optional(
		tx,
		LockResource::ScriptToolInvocations,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		None,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.columns(["logs", "status"].map(Alias::new))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned(),
		None,
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::PolicyDenied,
	))?;
	let status: String = current.try_get("status")?;
	if InvocationStatus::parse(&status)?.is_terminal() {
		return Err(Error::Conflict(format!(
			"script tool invocation {id} has already ended"
		)));
	}
	let mut logs: Vec<Value> = current.try_get("logs")?;
	let lines = logs.len();
	let kept = add_line(&mut logs, entry);
	if logs.len() == lines {
		return Ok(false);
	}
	native::query(
		&Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("logs"), Expr::value(Value::Array(logs)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(kept)
}

#[cfg(test)]
mod tests;
