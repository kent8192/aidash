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
		Alias, Expr, ExprTrait, IntoIden, JoinType, PostgresQueryBuilder, Query,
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

/// CLI follows the existing diagnostics profiles. A second invocation with
/// --reduce accepts the authorized psql -At output on stdin and no credentials.
pub(super) fn document(
	matches: &clap::ArgMatches,
) -> reinhardt::commands::CommandResult<serde_json::Value> {
	use reinhardt::commands::CommandError::InvalidArguments;
	if matches.get_flag("reduce") {
		let mut builder = Builder::default();
		for line in std::io::stdin().lines() {
			let line =
				line.map_err(|_| InvalidArguments("could not read cache observations".into()))?;
			if line.trim().is_empty() {
				continue;
			}
			builder.add(
				serde_json::from_str(&line)
					.map_err(|_| InvalidArguments("invalid cache observation".into()))?,
			);
		}
		return Ok(serde_json::json!(builder.finish()));
	}
	let filters: Filters = matches
		.get_one::<String>("filter")
		.map(|s| serde_json::from_str(s))
		.transpose()
		.map_err(|_| InvalidArguments("invalid cache filter".into()))?
		.unwrap_or_default();
	let sql = filters
		.sql(None, Utc::now())
		.map_err(|_| InvalidArguments("invalid cache filter or UTC date range".into()))?;
	Ok(serde_json::json!({"cache":sql}))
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
