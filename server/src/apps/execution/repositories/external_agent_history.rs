//! Immutable, paged ACP reports. The service holds the execution's access transaction.

use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Condition, Expr, ExprTrait, IntoIden, IntoValue, JoinType,
	OnConflict, Order, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr, TableRef,
	types::PgBinOper,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::{
	models::{context_journal::RunContextJournal, external_agent_history::ExternalAgentExchange},
	serializers::external_agent_history::{Exchange, ExchangeDetail, Page, Record, Report},
};
use crate::{Error, Result, database::native};

const PAGE_SIZE: u64 = 25;

/// Findings tied to the precise bytes published from the original delegation.
pub(crate) async fn correction_findings(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	digests: &[&str],
) -> Result<Vec<Value>> {
	if digests.is_empty() {
		return Ok(Vec::new());
	}
	let mut matches = Condition::any();
	for digest in digests {
		matches = matches.add(Expr::col("result").binary(
			BinOper::PgOperator(PgBinOper::Contains),
			Expr::value(json!({"artifacts":[{"digest":digest}]})),
		));
	}
	let query = Query::select()
		.column("id")
		.expr_as(
			SimpleExpr::FunctionCall(
				"jsonb_extract_path_text".into_iden(),
				vec![
					Expr::col("result").into(),
					Expr::value("recovered_exchange_id").into(),
				],
			),
			"recovered_exchange_id",
		)
		.from("core_operations")
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("kind").eq(aidash_domain::external_agent::TOOL))
		.cond_where(matches)
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(4)
		.to_string(PostgresQueryBuilder);
	let mut notes = Vec::new();
	for row in native::query(&query).fetch_all(&mut **tx).await? {
		let original: Uuid = row.try_get("id")?;
		let recovered = row
			.try_get::<Option<String>>("recovered_exchange_id")?
			.and_then(|value| Uuid::parse_str(&value).ok())
			.filter(|exchange| *exchange != original);
		let mut remaining = 4;
		for exchange in [Some(original), recovered].into_iter().flatten() {
			if remaining == 0 {
				break;
			}
			match get(tx, tenant, run, exchange).await {
				Ok(report) => {
					if let Some(findings) = report.findings {
						for finding in findings.items.into_iter().take(remaining) {
							notes.push(
								json!({ "run_id":run, "exchange_id":exchange, "finding":finding }),
							);
							remaining -= 1;
						}
					}
				}
				Err(Error::NotFound(_) | Error::JournalExpired) => {}
				Err(error) => return Err(error),
			}
		}
	}
	Ok(notes)
}

pub(crate) async fn page(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	before: Option<Uuid>,
) -> Result<Page> {
	if RunContextJournal::erased(&mut **tx, run).await? {
		return Ok(Page {
			exchanges: Vec::new(),
			next_before: None,
		});
	}
	let history = Alias::new("history");
	let operation = Alias::new("operation");
	let entry = Alias::new("entry");
	let cursor = Alias::new("cursor_entry");
	let column = |name: &str| Expr::col((history.clone(), Alias::new(name)));
	let op = |name: &str| Expr::col((operation.clone(), Alias::new(name)));
	let e = |name: &str| Expr::col((entry.clone(), Alias::new(name)));
	let c = |name: &str| Expr::col((cursor.clone(), Alias::new(name)));
	let field = |source: Expr, path: &[&str]| {
		let args = std::iter::once(source.into())
			.chain(path.iter().map(|key| Expr::value((*key).to_owned()).into()))
			.collect();
		SimpleExpr::FunctionCall("jsonb_extract_path_text".into_iden(), args)
	};
	let coalesce = |left: SimpleExpr, right: SimpleExpr| {
		SimpleExpr::FunctionCall("coalesce".into_iden(), vec![left, right])
	};
	let op_field = |name: &str, path: &[&str]| field(op(name), path);

	let transcript = Query::select()
		.columns(["id", "exchange_id", "captured_at", "record_count"])
		.from(ExternalAgentExchange::table_name())
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.to_owned();
	let operations = || {
		Query::select()
			.columns(["id", "created_at", "state", "input", "result"])
			.from("core_operations")
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("kind").eq(aidash_domain::external_agent::TOOL))
			.to_owned()
	};
	let replay_link = field(Expr::col("result"), &["recovered_exchange_id"]);
	let replay = operations()
		.expr_as(replay_link.clone(), "exchange_link")
		.expr_as(Expr::value(true), "recovered")
		.and_where(replay_link.is_not_null())
		.to_owned();
	let linked = operations()
		.expr_as(Expr::col("id").cast_as_text(), "exchange_link")
		.expr_as(Expr::value(false), "recovered")
		.union_all(replay)
		.to_owned();

	// An operation keeps the same cursor position when its report arrives.
	// Standalone reports and replay exchanges retain their archive position.
	let managed = || op("id").is_not_null().and(op("recovered").eq(false));
	let joined = Query::select()
		.expr_as(
			Expr::case()
				.when(managed(), op("id"))
				.else_result(column("id")),
			"id",
		)
		.expr_as(column("id"), "archive_cursor")
		.expr_as(
			Expr::case()
				.when(managed(), op("created_at"))
				.else_result(column("captured_at")),
			"ordered_at",
		)
		.expr_as(
			coalesce(column("exchange_id").into(), op("id").into()),
			"exchange_id",
		)
		.expr_as(
			coalesce(column("captured_at").into(), op("created_at").into()),
			"captured_at",
		)
		.expr_as(
			coalesce(column("record_count").into(), Expr::value(0).into()),
			"record_count",
		)
		.expr_as(op_field("input", &["delegation_id"]), "delegation_id")
		.expr_as(
			op_field("input", &["continuation_of"]),
			"previous_exchange_id",
		)
		.expr_as(op_field("input", &["job", "harness"]), "harness")
		.expr_as(
			coalesce(op_field("result", &["status"]), op("state").into()),
			"status",
		)
		.expr_as(op_field("result", &["model"]), "model")
		.expr_as(op_field("result", &["agent_version"]), "adapter_version")
		.expr_as(op_field("result", &["stop_reason"]), "stop_reason")
		.expr_as(
			op_field("result", &["turn_observation", "first_response_ms"]),
			"first_response_ms",
		)
		.expr_as(
			op_field("result", &["turn_observation", "turn_ms"]),
			"turn_ms",
		)
		.expr_as(
			op_field("result", &["history_recovery"]),
			"history_recovery",
		)
		.expr_as(
			op_field("result", &["history_truncated"]),
			"history_truncated",
		)
		.expr_as(op("id"), "operation_id")
		.expr_as(op("recovered"), "recovered")
		.from_subquery(transcript, history.clone())
		.join(
			JoinType::FullOuterJoin,
			TableRef::SubQuery(Box::new(linked), operation.clone().into_iden()),
			column("exchange_id").cast_as_text().eq(op("exchange_link")),
		)
		.and_where(column("id").is_not_null().or(op("recovered").eq(false)))
		.to_owned();

	let mut select = Query::select();
	select
		.with_cte(entry.clone(), joined)
		.from(entry.clone())
		.column(ColumnRef::table_asterisk(entry.clone()))
		.order_by_expr(e("ordered_at"), Order::Desc)
		.order_by_expr(e("id"), Order::Desc)
		.limit(PAGE_SIZE + 1);
	if let Some(before) = before {
		let prior = Query::select()
			.columns(["id", "ordered_at"])
			.from(entry.clone())
			.and_where(
				Expr::col("id")
					.eq(Expr::value(before))
					.or(Expr::col("archive_cursor").eq(Expr::value(before))),
			)
			.limit(1)
			.to_owned();
		select.with_cte(cursor.clone(), prior).join(
			JoinType::InnerJoin,
			cursor.clone(),
			e("ordered_at")
				.lt(c("ordered_at"))
				.or(e("ordered_at").eq(c("ordered_at")).and(e("id").lt(c("id")))),
		);
	}
	let mut rows = native::query(&select.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **tx)
		.await?;
	let next_before = if rows.len() > PAGE_SIZE as usize {
		rows.pop();
		Some(rows.last().expect("nonempty history page").try_get("id")?)
	} else {
		None
	};
	let exchanges = rows
		.into_iter()
		.map(|row| {
			let delegation: Option<String> = row.try_get("delegation_id")?;
			let previous: Option<String> = row.try_get("previous_exchange_id")?;
			let operation_id: Option<Uuid> = row.try_get("operation_id")?;
			let recovered = row
				.try_get::<Option<bool>>("recovered")?
				.unwrap_or_default();
			let live_duration = |field: &str| -> Result<Option<u64>> {
				if recovered {
					return Ok(None);
				}
				Ok(row
					.try_get::<Option<String>>(field)?
					.and_then(|value| value.parse().ok()))
			};
			Ok(Exchange {
				exchange_id: row.try_get("exchange_id")?,
				captured_at: row.try_get("captured_at")?,
				started_at: if operation_id.is_some() && !recovered {
					Some(row.try_get("ordered_at")?)
				} else {
					None
				},
				record_count: row.try_get("record_count")?,
				delegation_id: delegation
					.and_then(|value| Uuid::parse_str(&value).ok())
					.or(operation_id),
				previous_exchange_id: if recovered {
					operation_id
				} else {
					previous.and_then(|value| Uuid::parse_str(&value).ok())
				},
				harness: row.try_get("harness")?,
				status: row.try_get("status")?,
				history_recovery: row.try_get("history_recovery")?,
				history_truncated: !recovered
					&& row
						.try_get::<Option<String>>("history_truncated")?
						.as_deref() == Some("true"),
				model: row.try_get("model")?,
				adapter_version: row.try_get("adapter_version")?,
				stop_reason: if recovered {
					None
				} else {
					row.try_get("stop_reason")?
				},
				first_response_ms: live_duration("first_response_ms")?,
				turn_ms: live_duration("turn_ms")?,
				recovered,
			})
		})
		.collect::<Result<_>>()?;
	Ok(Page {
		exchanges,
		next_before,
	})
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredReport {
	Detailed(ExchangeDetail),
	Original(Vec<Record>),
}

/// A managed exchange can be visible before it produces its first ACP record.
pub(crate) async fn has_managed_exchange(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
) -> Result<bool> {
	let query = Query::select()
		.column("id")
		.from("core_operations")
		.and_where(Expr::col("id").eq(Expr::value(exchange)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("kind").eq(aidash_domain::external_agent::TOOL))
		.to_string(PostgresQueryBuilder);
	Ok(native::query_scalar::<Uuid>(&query)
		.scalar_optional(&mut **tx)
		.await?
		.is_some())
}

pub(crate) async fn get(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
) -> Result<ExchangeDetail> {
	load(tx, tenant, run, exchange, false).await
}

async fn load(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
	lock: bool,
) -> Result<ExchangeDetail> {
	if RunContextJournal::erased(&mut **tx, run).await? {
		return Err(Error::JournalExpired);
	}
	let mut query = Query::select();
	query
		.column(Alias::new("records"))
		.from(Alias::new(ExternalAgentExchange::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("exchange_id").eq(Expr::value(exchange)));
	let payload = if lock {
		crate::database::lock_order::scalar_optional::<String>(
			tx.as_mut(),
			crate::database::lock_order::LockResource::ExternalAgentExchanges,
			vec![crate::database::lock_order::LockKey::Text(format!(
				"{tenant}:{run}:{exchange}"
			))],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	} else {
		native::query_scalar::<String>(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **tx)
			.await?
	}
	.ok_or_else(|| Error::NotFound("ACP history report".into()))?;
	Ok(match serde_json::from_str(&payload)? {
		StoredReport::Detailed(report) => report,
		StoredReport::Original(records) => ExchangeDetail {
			records,
			findings: None,
		},
	})
}

pub(crate) fn findings_input(
	report: ExchangeDetail,
) -> aidash_application::ports::execution::ExternalAgentFindingsInput {
	aidash_application::ports::execution::ExternalAgentFindingsInput {
		saved: report.findings,
		evidence: aidash_application::external_agent::findings::evidence(
			report
				.records
				.iter()
				.map(|record| (record.sequence, record.method.as_str(), &record.payload)),
		),
	}
}

pub(crate) async fn save_findings(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
	findings: aidash_application::external_agent::findings::Findings,
) -> Result<aidash_application::external_agent::findings::Findings> {
	let mut report = load(tx, tenant, run, exchange, true).await?;
	if let Some(saved) = report.findings {
		return Ok(saved);
	}
	let evidence = aidash_application::external_agent::findings::evidence(
		report
			.records
			.iter()
			.map(|record| (record.sequence, record.method.as_str(), &record.payload)),
	);
	let checked = findings.checked(&evidence)?;
	report.findings = Some(checked.clone());
	let payload = serde_json::to_string(&report)?;
	let (sql, values) = Query::update()
		.table(Alias::new(ExternalAgentExchange::table_name()))
		.value(Alias::new("records"), payload)
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("exchange_id").eq(Expr::value(exchange)))
		.build(PostgresQueryBuilder);
	TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
	Ok(checked)
}

pub(crate) async fn capture(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
	records: Vec<serde_json::Value>,
) -> Result<()> {
	let report: Report = serde_json::from_value(serde_json::json!({"records": records}))?;
	report.validate()?;
	match insert(tx, tenant, run, exchange, &report).await {
		// The Runner delivers its records once, and then forgets the job. Those
		// of an erased Run are dropped, so that the job can still end.
		Err(Error::JournalExpired) => Ok(()),
		inserted => inserted,
	}
}

/// Append newly streamed ACP records from a live trusted ACP Pod (ADR 0279).
/// Merges monotonically by `sequence` so repeated retries and cross-replica
/// deliveries are idempotent and crash-durable.
pub(crate) async fn append_streamed(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
	incoming: Vec<serde_json::Value>,
) -> Result<()> {
	if incoming.is_empty() {
		return Ok(());
	}
	if RunContextJournal::erased(&mut **tx, run).await? {
		return Ok(());
	}
	let mut merged = match load(tx, tenant, run, exchange, true).await {
		Ok(detail) => detail.records,
		Err(Error::NotFound(_)) => Vec::new(),
		Err(Error::JournalExpired) => return Ok(()),
		Err(error) => return Err(error),
	};
	let last_sequence = merged.last().map_or(0, |record| record.sequence);
	for value in incoming {
		let record: Record = serde_json::from_value(value)?;
		if record.sequence > last_sequence {
			merged.push(record);
		}
	}
	if merged.is_empty() {
		return Ok(());
	}
	let report = Report { records: merged };
	report.validate()?;
	match insert(tx, tenant, run, exchange, &report).await {
		Err(Error::JournalExpired) => Ok(()),
		inserted => inserted,
	}
}

/// Delete the reports of an erased Run. No later one is stored.
pub(crate) async fn erase(tx: &mut native::Transaction, run: Uuid) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockResource};
	lock_order::execute_delete_for(
		tx.as_mut(),
		LockResource::ExternalAgentExchanges,
		vec![LockKey::Uuid(run)],
		true,
		|delete| {
			delete.and_where(Expr::col("run_id").eq(Expr::value(run)));
		},
	)
	.await?;
	Ok(())
}

pub(crate) async fn insert(
	tx: &mut native::Transaction,
	tenant: &str,
	run: Uuid,
	exchange: Uuid,
	report: &Report,
) -> Result<()> {
	if RunContextJournal::erased(&mut **tx, run).await? {
		return Err(Error::JournalExpired);
	}
	let payload = serde_json::to_string(&report.records)?;
	let count = i32::try_from(report.records.len())
		.map_err(|_| Error::Invalid("too many ACP records".into()))?;
	let now = chrono::Utc::now();
	let (sql, values) = Query::insert()
		.into_table(Alias::new(ExternalAgentExchange::table_name()))
		.columns(
			[
				"id",
				"tenant",
				"run_id",
				"exchange_id",
				"captured_at",
				"record_count",
				"records",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(Uuid::now_v7()),
			IntoValue::into_value(tenant),
			IntoValue::into_value(run),
			IntoValue::into_value(exchange),
			IntoValue::into_value(now),
			IntoValue::into_value(count),
			IntoValue::into_value(payload.clone()),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "run_id", "exchange_id"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	let inserted = TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
	if inserted.rows_affected == 0 {
		let existing = get(tx, tenant, run, exchange).await?.records;
		if existing == report.records {
			return Ok(());
		}
		// Allow a final or later streamed snapshot to monotonically extend an
		// already-saved prefix without overwriting or mutating prior records.
		if existing.len() < report.records.len() && report.records.starts_with(&existing) {
			let mut row = ExternalAgentExchange::objects()
				.filter(ExternalAgentExchange::field_tenant().eq(tenant))
				.filter(ExternalAgentExchange::field_run_id().eq(run))
				.filter(ExternalAgentExchange::field_exchange_id().eq(exchange))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("ACP history report".into()))?;
			row.captured_at = now;
			row.record_count = count;
			row.records = payload;
			ExternalAgentExchange::objects()
				.save_with_executor(&mut **tx, &row)
				.await
				.map_err(reinhardt::core::exception::Error::from)?;
			return Ok(());
		}
		return Err(Error::Conflict(
			"ACP history report differs from the saved exchange".into(),
		));
	}
	Ok(())
}
