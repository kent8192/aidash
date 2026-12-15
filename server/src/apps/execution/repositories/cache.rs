//! Attempt-level prompt-cache evidence. Never write in the usage transaction.
use crate::{Error, Result, database::native, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	model_call::Purpose,
	provider::{
		cache::{Baseline, DAILY_DAYS, DETAIL_DAYS, Diagnostic, MemoryRole, Previous, Totals},
		usage::UsagePurpose,
	},
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Json, Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, JoinType, LockBehavior, LockType, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr, TableRef,
};
use std::collections::BTreeMap;
use uuid::Uuid;

use super::super::models::cache::{CacheDaily, CacheDiagnostic, cache_purpose};

mod observation;
pub(crate) use observation::{Observation, model_call_scope};

/// Work outside a Run can compare retries within its own logical Model Call.
/// Two independent Node-owned calls never inherit each other's prefix.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Chain {
	Run(Uuid),
	Call(Uuid),
}

impl Chain {
	fn predicate(self) -> SimpleExpr {
		match self {
			Self::Run(id) => Expr::col(("u", "run_id")).eq(Expr::value(id)),
			Self::Call(id) => Expr::col(("u", "run_id"))
				.is_null()
				.and(Expr::col(("u", "model_call_id")).eq(Expr::value(id))),
		}
	}

	fn columns(self) -> (Option<Uuid>, Option<Uuid>) {
		match self {
			Self::Run(id) => (Some(id), None),
			Self::Call(id) => (None, Some(id)),
		}
	}
}

/// Read the owning Usage Record through RLS and bind the timestamp to dispatch.
/// A mismatched Run, Tenant or attempt never creates a row.
async fn owner(
	scope: &TenancyScope,
	tx: &mut dyn TransactionExecutor,
	chain: Chain,
	attempt: Uuid,
) -> Result<(String, DateTime<Utc>)> {
	let tenant = scope
		.tenant_name()
		.ok_or_else(|| Error::Invalid("cache evidence requires a Tenant".into()))?;
	let row = native::query(
		&Query::select()
			.columns(["tenant", "created_at"].map(Alias::new))
			.from_as(Alias::new("inference_usage"), Alias::new("u"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_ref())))
			.and_where(chain.predicate())
			.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	Ok((row.try_get("tenant")?, row.try_get("created_at")?))
}

impl Store {
	pub async fn previous_cache_request(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		attempt: Uuid,
		purpose: UsagePurpose,
		role: Option<Purpose>,
	) -> Result<Previous> {
		self.previous_request(scope, Chain::Run(run), attempt, purpose, role, None)
			.await
	}

	pub async fn previous_memory_request(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		attempt: Uuid,
		memory_role: MemoryRole,
	) -> Result<Previous> {
		self.previous_request(
			scope,
			Chain::Run(run),
			attempt,
			UsagePurpose::Auxiliary,
			Some(Purpose::MemoryRole),
			Some(memory_role),
		)
		.await
	}

	async fn previous_request(
		&self,
		scope: &TenancyScope,
		chain: Chain,
		attempt: Uuid,
		purpose: UsagePurpose,
		role: Option<Purpose>,
		memory_role: Option<MemoryRole>,
	) -> Result<Previous> {
		let mut tx = self.pool.begin(scope).await?.into_executor().await?;
		let (tenant, now) = owner(scope, tx.as_mut(), chain, attempt).await?;
		let mut select = Query::select();
		select
			.columns(
				["attempt_id", "created_at", "input_tokens", "output_tokens"].map(|c| ("u", c)),
			)
			.column(("d", "body"))
			.from_as(Alias::new("inference_usage"), Alias::new("u"))
			.join(
				JoinType::LeftJoin,
				TableRef::table_alias(Alias::new("cache_diagnostics"), Alias::new("d")),
				Expr::col(("d", "attempt_id")).equals(("u", "attempt_id")),
			)
			.and_where(Expr::col(("u", "tenant")).eq(Expr::value(tenant)))
			.and_where(chain.predicate())
			.and_where(cache_purpose().eq(Expr::value(purpose.as_str())))
			.and_where(
				Expr::col(("u", "rejection_class")).is_null().or(Expr::col((
					"u",
					"rejection_class",
				))
				.ne(Expr::value("not_dispatched"))),
			)
			.and_where(Expr::col(("u", "attempt_id")).ne(Expr::value(attempt)))
			.and_where(Expr::col(("u", "created_at")).lte(Expr::value(now)))
			.order_by(("u", "created_at"), Order::Desc)
			.order_by(("u", "attempt_id"), Order::Desc)
			.limit(1);
		if let Some(role) = role {
			select
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("model_calls"), Alias::new("m")),
					Expr::col(("m", "id")).equals(("u", "model_call_id")),
				)
				.and_where(Expr::col(("m", "purpose")).eq(Expr::value(role.as_str())));
		}
		if let Some(memory_role) = memory_role {
			// A missing role cannot prove the previous request belonged to
			// another chain. Keep the row so a lost witness yields a gap.
			let stored = SimpleExpr::FunctionCall(
				"jsonb_extract_path_text".into_iden(),
				vec![
					Expr::col(("d", "body")).into(),
					Expr::value("snapshot").into(),
					Expr::value("memory_role").into(),
				],
			);
			let name = serde_json::to_value(memory_role)?;
			let name = name.as_str().expect("a Memory role serializes as a string");
			select.and_where(stored.clone().is_null().or(stored.eq(Expr::value(name))));
		}
		let row = native::query(&select.to_string(PostgresQueryBuilder))
			.fetch_optional(tx.as_mut())
			.await?;
		tx.commit().await?;
		let Some(row) = row else {
			return Ok(Previous::First);
		};
		let created_at: DateTime<Utc> = row.try_get("created_at")?;
		let Some(body) = row.try_get::<Option<serde_json::Value>>("body")? else {
			return Ok(Previous::Gap);
		};
		if created_at <= now - Duration::days(DETAIL_DAYS) {
			return Ok(Previous::Gap);
		}
		let diagnostic: Diagnostic = serde_json::from_value(body)?;
		if diagnostic.snapshot.memory_role != memory_role {
			return Ok(Previous::Gap);
		}
		Ok(Previous::Known(Box::new(Baseline {
			attempt: row.try_get("attempt_id")?,
			elapsed_ms: (now - created_at).num_milliseconds().unsigned_abs(),
			snapshot: diagnostic.snapshot,
			input: row
				.try_get::<Option<i64>>("input_tokens")?
				.and_then(|n| u64::try_from(n).ok()),
			output: row
				.try_get::<Option<i64>>("output_tokens")?
				.and_then(|n| u64::try_from(n).ok()),
		})))
	}

	pub async fn record_cache_diagnostic(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		attempt: Uuid,
		diagnostic: &Diagnostic,
	) -> Result<()> {
		self.record_attempt_diagnostic(scope, Chain::Run(run), attempt, diagnostic)
			.await
	}

	async fn record_attempt_diagnostic(
		&self,
		scope: &TenancyScope,
		chain: Chain,
		attempt: Uuid,
		diagnostic: &Diagnostic,
	) -> Result<()> {
		let mut tx = self.pool.begin(scope).await?.into_executor().await?;
		let (tenant, created_at) = owner(scope, tx.as_mut(), chain, attempt).await?;
		let (run, call) = chain.columns();
		if created_at <= Utc::now() - Duration::days(DETAIL_DAYS) {
			return Err(Error::Invalid("expired prompt cache evidence".into()));
		}
		let item = CacheDiagnostic::build()
			.attempt_id(attempt)
			.tenant(tenant)
			.run_id(run)
			.model_call_id(call)
			.created_at(created_at)
			.body(Json(serde_json::to_value(diagnostic)?))
			.finish();
		CacheDiagnostic::objects()
			.insert_with_executor(tx.as_mut(), &item)
			.await
			.map_err(FrameworkError::from)?;
		tx.commit().await?;
		Ok(())
	}

	/// Daily groups are additive. Two workers can drain disjoint batches of
	/// the same day without read-modify-write races. Deleting the detail and
	/// inserting its group commit atomically. No digests survive this step.
	pub async fn prune_cache_diagnostics(&self, now: DateTime<Utc>) -> Result<u64> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		let mut tx = self.pool.begin(&scope).await?.into_executor().await?;
		let daily_cutoff = now - Duration::days(DAILY_DAYS);
		let (sql, values) = Query::delete()
			.from_table(Alias::new("cache_daily"))
			.and_where(Expr::col("created_at").lte(Expr::value(daily_cutoff)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		let due = native::query(
			&Query::select()
				.columns(
					[
						"attempt_id",
						"run_id",
						"model_call_id",
						"tenant",
						"created_at",
						"body",
					]
					.map(|c| ("d", c)),
				)
				.columns(
					[
						"model_id",
						"model_version",
						"outcome",
						"rejection_class",
						"input_tokens",
						"cache_read_tokens",
					]
					.map(|c| ("u", c)),
				)
				.expr_as(cache_purpose(), Alias::new("purpose"))
				.from_as(Alias::new("cache_diagnostics"), Alias::new("d"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("inference_usage"), Alias::new("u")),
					Expr::col(("d", "attempt_id")).equals(("u", "attempt_id")),
				)
				.and_where(
					Expr::col(("d", "created_at"))
						.lte(Expr::value(now - Duration::days(DETAIL_DAYS))),
				)
				.order_by(("d", "created_at"), Order::Asc)
				.limit(512)
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::SkipLocked)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(tx.as_mut())
		.await?;
		let mut groups = BTreeMap::new();
		let mut ids = Vec::<Uuid>::new();
		for row in &due {
			ids.push(row.try_get("attempt_id")?);
			let created_at: DateTime<Utc> = row.try_get("created_at")?;
			let day = created_at
				.date_naive()
				.and_time(chrono::NaiveTime::MIN)
				.and_utc();
			let outcome: String = row.try_get("outcome")?;
			let class: Option<String> = row.try_get("rejection_class")?;
			let input = row
				.try_get::<Option<i64>>("input_tokens")?
				.and_then(|n| u64::try_from(n).ok());
			let read = row
				.try_get::<Option<i64>>("cache_read_tokens")?
				.and_then(|n| u64::try_from(n).ok());
			if day <= daily_cutoff
				|| (outcome == "rejected"
					&& class.as_deref() == Some("not_dispatched")
					&& input.is_none()
					&& read.is_none())
			{
				continue;
			}
			let chain = match row.try_get::<Option<Uuid>>("run_id")? {
				Some(run) => Chain::Run(run),
				None => Chain::Call(row.try_get("model_call_id")?),
			};
			let key: (String, Chain, DateTime<Utc>, String, String, String) = (
				row.try_get("tenant")?,
				chain,
				day,
				row.try_get("model_id")?,
				row.try_get("model_version")?,
				row.try_get("purpose")?,
			);
			let totals = groups.entry(key).or_insert_with(Totals::default);
			// A bad witness is an evidence gap, never a retention blocker.
			let d = serde_json::from_value::<Diagnostic>(row.try_get("body")?)
				.ok()
				.filter(|d| {
					d.evidence
						.agrees_with_dispatch(Some(&outcome), class.as_deref(), input, read)
				});
			totals.observe(
				input,
				read,
				d.as_ref().map(|d| &d.evidence),
				d.as_ref().map(|d| d.snapshot.summary_bytes),
			);
		}
		for ((tenant, chain, day, model, version, purpose), totals) in groups {
			let (run, call) = chain.columns();
			let item = CacheDaily::build()
				.id(Uuid::now_v7())
				.tenant(tenant)
				.run_id(run)
				.model_call_id(call)
				.created_at(day)
				.model_id(model)
				.model_version(version)
				.purpose(purpose)
				.body(Json(serde_json::to_value(totals)?))
				.finish();
			CacheDaily::objects()
				.insert_with_executor(tx.as_mut(), &item)
				.await
				.map_err(FrameworkError::from)?;
		}
		if !ids.is_empty() {
			let (sql, values) = Query::delete()
				.from_table(Alias::new("cache_diagnostics"))
				.and_where(Expr::col("attempt_id").is_in(ids.iter().copied().map(Expr::value)))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
		tx.commit().await?;
		Ok(ids.len() as u64)
	}
}
