//! Execute only through Tenant administration or a read-only operator connection
//! in an existing Tenant scope. CLI exports never change database scope.
use crate::{Error, Result};
use aidash_domain::provider::cache::{
	DAILY_DAYS, DETAIL_DAYS,
	report::{Builder, Report},
};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use futures_util::TryStreamExt;
use reinhardt::{
	db::backends::{QueryValue, TransactionExecutor},
	query::{
		Alias, Expr, ExprTrait, IntoIden, JoinType, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SelectStatement, SimpleExpr, TableRef,
	},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Default, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "NativeCacheFilters")]
pub struct Filters {
	pub model: Option<String>,
	pub version: Option<String>,
	pub agent: Option<String>,
	pub run: Option<Uuid>,
	pub purpose: Option<String>,
	/// Inclusive UTC dates. A daily group cannot answer a sub-day filter.
	pub from: Option<NaiveDate>,
	pub through: Option<NaiveDate>,
}

fn extract(field: &str) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"jsonb_extract_path".into_iden(),
		vec![Expr::col(("d", "body")).into(), Expr::value(field).into()],
	)
}

fn rows(statement: SelectStatement) -> SelectStatement {
	Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"row_to_json".into_iden(),
				vec![Expr::col(Alias::new("item")).into()],
			),
			Alias::new("observation"),
		)
		.from_subquery(statement, Alias::new("item"))
		.to_owned()
}

impl Filters {
	/// Export inside the operator connection's existing Tenant scope.
	pub(crate) fn scoped_export(&self) -> Result<String> {
		self.sql(None, Utc::now())
	}

	fn statement(
		&self,
		tenant: Option<&str>,
		now: DateTime<Utc>,
		daily: bool,
	) -> Result<SelectStatement> {
		let today = now.date_naive();
		let earliest = today - Duration::days(DAILY_DAYS - 1);
		let start = self.from.unwrap_or(today - Duration::days(DETAIL_DAYS - 1));
		let end = self.through.unwrap_or(today);
		if start < earliest
			|| start > end
			|| end > today
			|| self
				.purpose
				.as_deref()
				.is_some_and(|s| !matches!(s, "main" | "summary" | "auxiliary"))
			|| [&self.model, &self.agent, &self.version]
				.into_iter()
				.flatten()
				.any(|s| s.is_empty() || s.len() > 256 || s.contains('\0'))
		{
			return Err(Error::Invalid(
				"invalid cache diagnostic filter or UTC date range".into(),
			));
		}
		let purpose = if daily {
			Expr::col(("u", "purpose")).into()
		} else {
			crate::apps::execution::models::cache::cache_purpose()
		};
		let mut query = Query::select();
		query
			.columns(["run_id", "model_id", "model_version"].map(|c| ("u", c)))
			.expr_as(purpose.clone(), Alias::new("purpose"))
			.column(("r", "agent_id"))
			.from_as(
				Alias::new(if daily {
					"cache_daily"
				} else {
					"inference_usage"
				}),
				Alias::new("u"),
			)
			.join(
				// Memory and Workbench calls may belong to a Node alone.
				// Keep their usage in Tenant, purpose and model totals.
				JoinType::LeftJoin,
				TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
				Expr::col(("u", "run_id"))
					.equals(("r", "id"))
					.and(Expr::col(("u", "tenant")).equals(("r", "tenant"))),
			)
			.and_where(Expr::col(("u", "created_at")).gte(Expr::value(
				start.and_time(chrono::NaiveTime::MIN).and_utc(),
			)))
			.and_where(
				Expr::col(("u", "created_at")).lt(Expr::value(
					(end + Duration::days(1))
						.and_time(chrono::NaiveTime::MIN)
						.and_utc(),
				)),
			);
		match tenant {
			Some(tenant) => query.and_where(Expr::col(("u", "tenant")).eq(Expr::value(tenant))),
			None => query.and_where(Expr::col(("u", "tenant")).eq(SimpleExpr::FunctionCall(
				"aidash_scope_tenant".into_iden(),
				vec![],
			))),
		};
		if daily {
			query.expr_as(Expr::col(("u", "body")), Alias::new("daily"));
		} else {
			query
				.columns(
					[
						"input_tokens",
						"cache_read_tokens",
						"outcome",
						"rejection_class",
					]
					.map(|c| ("u", c)),
				)
				.expr_as(extract("evidence"), Alias::new("evidence"))
				.expr_as(
					SimpleExpr::FunctionCall(
						"jsonb_extract_path".into_iden(),
						vec![
							Expr::col(("d", "body")).into(),
							Expr::value("snapshot").into(),
							Expr::value("summary_bytes").into(),
						],
					),
					Alias::new("summary_bytes"),
				)
				.join(
					JoinType::LeftJoin,
					TableRef::table_alias(Alias::new("cache_diagnostics"), Alias::new("d")),
					Expr::col(("u", "attempt_id"))
						.equals(("d", "attempt_id"))
						.and(Expr::col(("u", "tenant")).equals(("d", "tenant")))
						.and(
							Expr::col(("d", "created_at"))
								.gt(Expr::value(now - Duration::days(DETAIL_DAYS))),
						),
				);
		}
		for (column, value) in [("model_id", &self.model), ("model_version", &self.version)] {
			if let Some(value) = value {
				query.and_where(Expr::col(("u", column)).eq(Expr::value(value.clone())));
			}
		}
		if let Some(value) = &self.purpose {
			query.and_where(purpose.eq(Expr::value(value.clone())));
		}
		if let Some(agent) = &self.agent {
			query.and_where(Expr::col(("r", "agent_id")).eq(Expr::value(agent.clone())));
		}
		if let Some(run) = self.run {
			query.and_where(Expr::col(("u", "run_id")).eq(Expr::value(run)));
		}
		Ok(rows(query))
	}
	fn sql(&self, tenant: Option<&str>, now: DateTime<Utc>) -> Result<String> {
		// One statement sees either side of a concurrent retention transaction.
		Ok(self
			.statement(tenant, now, false)?
			.union_all(self.statement(tenant, now, true)?)
			.to_string(PostgresQueryBuilder))
	}
}

pub(crate) async fn read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	filters: &Filters,
) -> Result<Report> {
	let mut builder = Builder::default();
	// Keep one statement snapshot across retention and consume observations
	// as they arrive. Only the grouped counters survive the current row.
	let sql = filters.sql(Some(tenant), Utc::now())?;
	let mut rows = tx.fetch_stream(sql, Vec::new(), 128)?;
	while let Some(mut row) = rows.try_next().await? {
		let Some(QueryValue::Json(Some(observation))) = row.data.remove("observation") else {
			return Err(Error::Invalid("missing cache observation".into()));
		};
		builder.add(serde_json::from_value(*observation)?);
	}
	Ok(builder.finish())
}

/// Every prompt-free Usage Record column, excluding leases. Estimation error is
/// `estimated_tokens - output_reservation - input_tokens`.
const USAGE_COLUMNS: &[&str] = &[
	"attempt_id",
	"run_id",
	"model_call_id",
	"response_epoch",
	"model_id",
	"model_version",
	"projection_version",
	"harness_contract",
	"purpose",
	"requested_route",
	"provider_identity",
	"shadow_estimates",
	"cache_identity",
	"input_tokens",
	"output_tokens",
	"cache_read_tokens",
	"cache_write_tokens",
	"reasoning_tokens",
	"cost_nanocredits",
	"upstream_cost_nanocredits",
	"estimated_tokens",
	"estimator",
	"estimator_version",
	"estimate_confidence",
	"upstream_model",
	"byte_basis",
	"output_reservation",
	"estimate_ratio_ppm",
	"calibration_sample",
	"outcome",
	"rejection_class",
	"created_at",
	"completed_at",
];

/// Prompt-free evaluation export for an existing read-only Tenant scope.
pub(crate) fn evaluation_usage(single_run: bool) -> SelectStatement {
	let mut row = Query::select();
	for name in USAGE_COLUMNS {
		if *name == "purpose" {
			row.expr_as(
				crate::apps::execution::models::cache::cache_purpose(),
				Alias::new("purpose"),
			);
		} else {
			row.column((Alias::new("u"), Alias::new(*name)));
		}
	}
	// Preserve the full attempt inventory, including gaps. Export only the
	// measurement fields, never the HMAC witnesses used by the next request.
	row.expr_as(
		SimpleExpr::FunctionCall(
			"jsonb_extract_path".into_iden(),
			vec![
				Expr::col(("d", "body")).into(),
				Expr::value("evidence").into(),
			],
		),
		Alias::new("cache_diagnostic"),
	)
	.from_as(Alias::new("inference_usage"), Alias::new("u"))
	.join(
		JoinType::LeftJoin,
		TableRef::table_alias(Alias::new("cache_diagnostics"), Alias::new("d")),
		Expr::col(("d", "attempt_id")).equals(("u", "attempt_id")),
	)
	.order_by(("u", "created_at"), Order::Asc)
	.order_by(("u", "attempt_id"), Order::Asc);
	if single_run {
		row.and_where(Expr::col(("u", "run_id")).eq(Expr::value(uuid::Uuid::nil())));
	}
	row.to_owned()
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	fn cache_report_filters_are_shared_and_witnesses_stay_local() {
		let now = Utc::now();
		let run = Uuid::new_v4();
		let filters = Filters {
			model: Some("luna".into()),
			version: Some("1".into()),
			agent: Some("reader".into()),
			run: Some(run),
			purpose: Some("summary".into()),
			from: Some(now.date_naive()),
			through: Some(now.date_naive()),
		};
		let cli = filters.sql(None, now).unwrap();
		let api = filters.sql(Some("acme"), now).unwrap();
		assert!(cli.contains("aidash_scope_tenant"));
		assert!(api.contains("'acme'"));
		for sql in [&cli, &api] {
			for selector in ["luna", "reader", "summary", &run.to_string()] {
				assert!(sql.contains(selector));
			}
			for secret in [
				"lease_token",
				"cache_identity",
				"routing_run",
				"instructions",
				"tool_calls",
				"provider_identity",
				"api_key",
			] {
				assert!(!sql.contains(secret));
			}
			assert!(sql.contains("UNION ALL") && sql.contains("LEFT JOIN"));
		}
		assert!(
			Filters {
				from: Some(now.date_naive() - Duration::days(181)),
				..Default::default()
			}
			.sql(None, now)
			.is_err()
		);
	}
}
