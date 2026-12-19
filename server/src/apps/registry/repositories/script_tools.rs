//! Persistence for Script tool dependencies, example test receipts, and
//! invocation audit records (#1657).
//!
//! Covers `script_tool_dependencies`, `script_tool_tests`, and
//! `script_tool_invocations` created by `registry/0132_script_tools.rs`.
//! Uses `pg_advisory_xact_lock` + `reinhardt::query` to serialize idempotency
//! checks per `(tenant, tool_id, tool_version, idempotency_key)` and enforce
//! ADR 0106 replay semantics without raw SQL.

use crate::database::native;
use crate::{Error, Result};
use aidash_domain::tool::script::ScriptReplay;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const DEFAULT_INVOCATION_LIMIT: u64 = 50;
const MAX_INVOCATION_LIMIT: u64 = 200;

/// Pinned dependency lock bundle stored at registration time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScriptToolDependency {
	pub tenant: String,
	pub tool_id: String,
	pub tool_version: String,
	pub ecosystem: String,
	pub lock_digest: String,
	pub bundle_blob_ref: String,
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
	pub ran_at: DateTime<Utc>,
}

/// Lifecycle state of one Script tool invocation (ADR 0106).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InvocationStatus {
	Running,
	Succeeded,
	Failed,
	Cancelled,
	Uncertain,
}

impl InvocationStatus {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Running => "running",
			Self::Succeeded => "succeeded",
			Self::Failed => "failed",
			Self::Cancelled => "cancelled",
			Self::Uncertain => "uncertain",
		}
	}

	pub fn parse(raw: &str) -> Result<Self> {
		match raw {
			"running" => Ok(Self::Running),
			"succeeded" => Ok(Self::Succeeded),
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
	pub image_digest: &'a str,
	pub idempotency_key: Option<&'a str>,
	pub replay: ScriptReplay,
	pub started_at: DateTime<Utc>,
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
	pub image_digest: String,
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
	/// An existing invocation matched `(tenant, idempotency_key, tool_id, tool_version)`.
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

fn dependency_from_row(row: &native::Row) -> Result<ScriptToolDependency> {
	Ok(ScriptToolDependency {
		tenant: row.try_get("tenant")?,
		tool_id: row.try_get("tool_id")?,
		tool_version: row.try_get("tool_version")?,
		ecosystem: row.try_get("ecosystem")?,
		lock_digest: row.try_get("lock_digest")?,
		bundle_blob_ref: row.try_get("bundle_blob_ref")?,
		created_at: row.try_get("created_at")?,
	})
}

fn test_from_row(row: &native::Row) -> Result<ScriptToolTestReceipt> {
	Ok(ScriptToolTestReceipt {
		tenant: row.try_get("tenant")?,
		tool_id: row.try_get("tool_id")?,
		tool_version: row.try_get("tool_version")?,
		name: row.try_get("name")?,
		passed: row.try_get("passed")?,
		output_digest: row.try_get("output_digest")?,
		error: row.try_get("error")?,
		ran_at: row.try_get("ran_at")?,
	})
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
	"bundle_blob_ref",
	"created_at",
];

const TEST_COLUMNS: [&str; 8] = [
	"tenant",
	"tool_id",
	"tool_version",
	"name",
	"passed",
	"output_digest",
	"error",
	"ran_at",
];

const INVOCATION_COLUMNS: [&str; 17] = [
	"id",
	"tenant",
	"node",
	"tool_id",
	"tool_version",
	"run_id",
	"task_id",
	"duty_id",
	"caller_kind",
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
/// identical bytes is idempotent; conflicting digests or blob refs fail.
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
					.expr(Expr::value(dep.bundle_blob_ref.as_str()))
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
	let existing = native::query(
		&Query::select()
			.columns(DEP_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_dependencies"))
			.and_where(Expr::col("tenant").eq(Expr::value(dep.tenant.as_str())))
			.and_where(Expr::col("tool_id").eq(Expr::value(dep.tool_id.as_str())))
			.and_where(Expr::col("tool_version").eq(Expr::value(dep.tool_version.as_str())))
			.and_where(Expr::col("ecosystem").eq(Expr::value(dep.ecosystem.as_str())))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| dependency_from_row(&row))
	.transpose()?
	.ok_or_else(|| Error::Conflict("script tool dependency row vanished".into()))?;
	if existing.lock_digest != dep.lock_digest || existing.bundle_blob_ref != dep.bundle_blob_ref {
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
	native::query(
		&Query::select()
			.columns(DEP_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_dependencies"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("tool_id").eq(Expr::value(tool_id)))
			.and_where(Expr::col("tool_version").eq(Expr::value(tool_version)))
			.order_by(Alias::new("ecosystem"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?
	.iter()
	.map(dependency_from_row)
	.collect()
}

/// Inserts one deterministic example test receipt for a Script tool version.
/// Re-recording an identical receipt is idempotent; changing a stored receipt
/// fails because registered versions are immutable.
pub(crate) async fn record_test_receipt(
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
	let existing = native::query(
		&Query::select()
			.columns(TEST_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_tests"))
			.and_where(Expr::col("tenant").eq(Expr::value(receipt.tenant.as_str())))
			.and_where(Expr::col("tool_id").eq(Expr::value(receipt.tool_id.as_str())))
			.and_where(Expr::col("tool_version").eq(Expr::value(receipt.tool_version.as_str())))
			.and_where(Expr::col("name").eq(Expr::value(receipt.name.as_str())))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| test_from_row(&row))
	.transpose()?
	.ok_or_else(|| Error::Conflict("script tool test receipt row vanished".into()))?;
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
	native::query(
		&Query::select()
			.columns(TEST_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_tests"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("tool_id").eq(Expr::value(tool_id)))
			.and_where(Expr::col("tool_version").eq(Expr::value(tool_version)))
			.order_by(Alias::new("name"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?
	.iter()
	.map(test_from_row)
	.collect()
}

/// Returns true only when at least one example test receipt exists and all passed.
pub(crate) async fn all_tests_passed(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
) -> Result<bool> {
	let receipts = list_tests(tx, tenant, tool_id, tool_version).await?;
	Ok(!receipts.is_empty() && receipts.iter().all(|receipt| receipt.passed))
}

async fn lock_idempotency_key(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
	key: &str,
) -> Result<()> {
	let lock_key = format!("script_tool_invocation:{tenant}:{tool_id}@{tool_version}:{key}");
	native::query(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"(pg_advisory_xact_lock(hashtextextended(?, 0)))".to_owned(),
				vec![Expr::value(lock_key).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// Starts a new Script tool invocation or deduplicates against an existing
/// record sharing `(tenant, idempotency_key, tool_id, tool_version)`.
///
/// Follows ADR 0106: an `uncertain` prior record (or a failed/cancelled `unsafe`
/// invocation whose side effect is not proven absent) returns
/// [`StartInvocationOutcome::UncertainConflict`] so callers never silently replay.
pub(crate) async fn start_invocation(
	tx: &mut dyn TransactionExecutor,
	input: NewInvocation<'_>,
) -> Result<StartInvocationOutcome> {
	if let Some(key) = input.idempotency_key {
		if key.trim().is_empty() || key.contains('\0') || key.len() > 256 {
			return Err(Error::Invalid(
				"idempotency_key must be 1..=256 bytes without NUL".into(),
			));
		}
		lock_idempotency_key(tx, input.tenant, input.tool_id, input.tool_version, key).await?;
		let existing = native::query(
			&Query::select()
				.columns(INVOCATION_COLUMNS.map(Alias::new))
				.from(Alias::new("script_tool_invocations"))
				.and_where(Expr::col("tenant").eq(Expr::value(input.tenant)))
				.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
				.and_where(Expr::col("tool_id").eq(Expr::value(input.tool_id)))
				.and_where(Expr::col("tool_version").eq(Expr::value(input.tool_version)))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.map(|row| invocation_from_row(&row))
		.transpose()?;
		if let Some(record) = existing {
			if record.status == InvocationStatus::Uncertain
				|| (record.replay == ScriptReplay::Unsafe
					&& matches!(
						record.status,
						InvocationStatus::Failed | InvocationStatus::Cancelled
					)) {
				return Ok(StartInvocationOutcome::UncertainConflict(record));
			}
			return Ok(StartInvocationOutcome::Deduplicated(record));
		}
	}

	let logs = json!([]);
	native::query(
		&Query::insert()
			.into_table(Alias::new("script_tool_invocations"))
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(input.id))
					.expr(Expr::value(input.tenant))
					.expr(Expr::value(input.node))
					.expr(Expr::value(input.tool_id))
					.expr(Expr::value(input.tool_version))
					.expr(Expr::value(input.run_id))
					.expr(Expr::value(input.task_id))
					.expr(Expr::value(input.duty_id))
					.expr(Expr::value(input.caller_kind))
					.expr(Expr::value(input.image_digest))
					.expr(Expr::value(input.idempotency_key.map(str::to_owned)))
					.expr(Expr::value(input.replay.as_str()))
					.expr(Expr::value(InvocationStatus::Running.as_str()))
					.expr(Expr::value(Option::<String>::None))
					.expr(Expr::value(logs.clone()))
					.expr(Expr::value(input.started_at))
					.expr(Expr::value(Option::<DateTime<Utc>>::None))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;

	Ok(StartInvocationOutcome::Started(InvocationRecord {
		id: input.id,
		tenant: input.tenant.to_owned(),
		node: input.node.to_owned(),
		tool_id: input.tool_id.to_owned(),
		tool_version: input.tool_version.to_owned(),
		run_id: input.run_id,
		task_id: input.task_id,
		duty_id: input.duty_id,
		caller_kind: input.caller_kind.to_owned(),
		image_digest: input.image_digest.to_owned(),
		idempotency_key: input.idempotency_key.map(str::to_owned),
		replay: input.replay,
		status: InvocationStatus::Running,
		error: None,
		logs,
		started_at: input.started_at,
		ended_at: None,
	}))
}

/// Fetches a single Script tool invocation scoped to `tenant`.
pub(crate) async fn get_invocation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<InvocationRecord>> {
	native::query(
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

/// Lists invocation audit records for a Script tool version, newest first.
pub(crate) async fn list_invocations(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
	limit: Option<u64>,
	offset: u64,
) -> Result<Vec<InvocationRecord>> {
	let clamped_limit = limit
		.unwrap_or(DEFAULT_INVOCATION_LIMIT)
		.clamp(1, MAX_INVOCATION_LIMIT);
	native::query(
		&Query::select()
			.columns(INVOCATION_COLUMNS.map(Alias::new))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("tool_id").eq(Expr::value(tool_id)))
			.and_where(Expr::col("tool_version").eq(Expr::value(tool_version)))
			.order_by(Alias::new("started_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(clamped_limit)
			.offset(offset)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?
	.iter()
	.map(invocation_from_row)
	.collect()
}

/// Updates the recorded runtime `image_digest` for an active invocation before
/// or as execution begins (for example, once the Execution Pod reports its digest).
pub(crate) async fn update_image_digest(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	image_digest: &str,
) -> Result<InvocationRecord> {
	if image_digest.trim().is_empty() || image_digest.contains('\0') {
		return Err(Error::Invalid(
			"image_digest must be non-empty without NUL".into(),
		));
	}
	let affected = native::query(
		&Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("image_digest"), Expr::value(image_digest))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if affected == 0 {
		return Err(Error::Conflict(format!(
			"invocation {id} is missing or no longer running"
		)));
	}
	get_invocation(tx, tenant, id)
		.await?
		.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))
}

/// Transitions a `running` invocation into a terminal status (`succeeded`,
/// `failed`, `cancelled`, or `uncertain`).
pub(crate) async fn finish_invocation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	status: InvocationStatus,
	error: Option<&str>,
	image_digest: Option<&str>,
	ended_at: DateTime<Utc>,
) -> Result<InvocationRecord> {
	if !status.is_terminal() {
		return Err(Error::Invalid(
			"finish_invocation requires a terminal status".into(),
		));
	}
	let mut update = Query::update();
	update
		.table(Alias::new("script_tool_invocations"))
		.value_expr(Alias::new("status"), Expr::value(status.as_str()))
		.value_expr(Alias::new("error"), Expr::value(error.map(str::to_owned)))
		.value_expr(Alias::new("ended_at"), Expr::value(ended_at))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("status").eq(Expr::value(InvocationStatus::Running.as_str())));
	if let Some(digest) = image_digest {
		if digest.trim().is_empty() || digest.contains('\0') {
			return Err(Error::Invalid(
				"image_digest must be non-empty without NUL".into(),
			));
		}
		update.value_expr(Alias::new("image_digest"), Expr::value(digest));
	}
	let affected = native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await?
		.rows_affected();
	if affected == 0 {
		let existing = get_invocation(tx, tenant, id)
			.await?
			.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))?;
		return Err(Error::Conflict(format!(
			"invocation {id} already transitioned to '{}'",
			existing.status.as_str()
		)));
	}
	get_invocation(tx, tenant, id)
		.await?
		.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))
}

/// Explicitly marks an invocation `uncertain` when its outcome cannot be proven
/// after a transport loss, timeout, or crash (ADR 0106).
pub(crate) async fn mark_uncertain(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	error: &str,
	ended_at: DateTime<Utc>,
) -> Result<InvocationRecord> {
	finish_invocation(
		tx,
		tenant,
		id,
		InvocationStatus::Uncertain,
		Some(error),
		None,
		ended_at,
	)
	.await
}

/// Appends one structured log entry to an invocation's `logs` JSON array.
pub(crate) async fn append_log(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	entry: Value,
) -> Result<()> {
	let current = native::query(
		&Query::select()
			.column(Alias::new("logs"))
			.from(Alias::new("script_tool_invocations"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))?;
	let mut logs: Value = current.try_get("logs")?;
	match &mut logs {
		Value::Array(items) => items.push(entry),
		other => *other = Value::Array(vec![entry]),
	}
	native::query(
		&Query::update()
			.table(Alias::new("script_tool_invocations"))
			.value_expr(Alias::new("logs"), Expr::value(logs))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}
