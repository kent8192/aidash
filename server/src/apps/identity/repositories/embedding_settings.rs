use crate::{Error, Result, apps::knowledge::repositories::paid, database::native};
use aidash_application::embedding::{
	EmbeddingRef, EmbeddingSettingsPort, default_embedding, tenant_embedding,
};
use aidash_domain::semantic::EmbeddingConfig;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const TABLE: &str = "tenant_embedding_settings";

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TenantEmbeddingSelection")]
pub struct Settings {
	pub active: EmbeddingRef,
	pub pending: Option<EmbeddingRef>,
	pub revision: i64,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			active: default_embedding(),
			pending: None,
			revision: 0,
		}
	}
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TenantEmbeddingSettingsUpdate")]
pub struct Update {
	pub embedding: EmbeddingRef,
	pub expected_revision: i64,
	#[serde(default)]
	pub confirm: bool,
	pub retry: Option<paid::Answer>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TenantReembeddingEstimate")]
pub struct Estimate {
	pub thread_indexes: i64,
	pub thread_entries: i64,
	/// Live Drive files selected for indexing, before passage extraction.
	pub drive_files: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TenantEmbeddingSettingsResponse")]
pub struct Response {
	pub settings: Settings,
	pub embeddings: Vec<EmbeddingRef>,
	pub estimate: Option<Estimate>,
	pub retry: Option<paid::Retry>,
}

pub(crate) struct EmbeddingSettings<'a>(pub tokio::sync::Mutex<&'a mut dyn TransactionExecutor>);

#[async_trait::async_trait]
impl EmbeddingSettingsPort for EmbeddingSettings<'_> {
	async fn active_embedding(
		&self,
		tenant: &str,
	) -> aidash_application::Result<Option<EmbeddingRef>> {
		let mut tx = self.0.lock().await;
		Ok(Some(read(&mut **tx, tenant).await?.active))
	}
}

pub(crate) async fn read(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<Settings> {
	let sql = Query::select()
		.columns(["active", "pending", "revision"].map(Alias::new))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.to_string(PostgresQueryBuilder);
	let Some(row) = native::query(&sql).fetch_optional(tx).await? else {
		return Ok(Settings::default());
	};
	let pending = row.try_get::<Option<Value>>("pending")?;
	Ok(Settings {
		active: serde_json::from_value(row.try_get::<Value>("active")?)?,
		pending: pending.map(serde_json::from_value).transpose()?,
		revision: row.try_get("revision")?,
	})
}

pub(crate) async fn embeddings(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Vec<EmbeddingRef>> {
	let sql = Query::select()
		.columns(["id", "version"].map(Alias::new))
		.from(Alias::new("registry"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("kind").eq("embedding"))
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.order_by(Alias::new("version"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	native::query(&sql)
		.fetch_all(tx)
		.await?
		.into_iter()
		.map(|row| {
			Ok(EmbeddingRef {
				id: row.try_get("id")?,
				version: row.try_get("version")?,
			})
		})
		.collect()
}

async fn count(tx: &mut dyn TransactionExecutor, table: &'static str, tenant: &str) -> Result<i64> {
	let mut query = Query::select();
	query
		.expr(Func::count(Expr::col("thread_id").into()))
		.from(Alias::new(table))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(live_thread(table));
	if table == "semantic_entries" {
		query.and_where(Expr::col("deleted").eq(false));
	}
	native::query_scalar(&query.to_string(PostgresQueryBuilder))
		.scalar_one(tx)
		.await
}

pub(crate) fn live_thread(index_table: &'static str) -> reinhardt::query::SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("threads"))
			.and_where(
				Expr::col((Alias::new("threads"), Alias::new("id"))).eq(Expr::col((
					Alias::new(index_table),
					Alias::new("thread_id"),
				))),
			)
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned(),
	)
	.into()
}

pub(crate) async fn lock_tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	lock: crate::database::lock_order::LockMode,
) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant))
		.to_owned();
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	let keys = vec![LockKey::Text(tenant.to_owned())];
	// A reader's key share conflicts only with a settings change, so it may
	// come late. A change takes the row before it needs anything later.
	let behavior = match lock {
		LockMode::KeyShare => lock_order::late_in(tx, LockResource::Tenants, &keys).await?,
		_ => None,
	};
	lock_order::query_optional(tx, LockResource::Tenants, keys, lock, behavior, query, None)
		.await?
		.ok_or_else(|| Error::NotFound("tenant not found".into()))?;
	Ok(())
}

/// The activation transaction can already hold source locks and foreign-key
/// references. Yield on contention rather than queueing for a lock upgrade.
pub(crate) async fn try_lock_switch(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant))
		.to_owned();
	crate::database::lock_order::query_one(
		tx,
		crate::database::lock_order::LockResource::Tenants,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
	)
	.await?;
	Ok(())
}

pub(crate) async fn lock_active_config(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<EmbeddingConfig> {
	lock_tenant(tx, tenant, crate::database::lock_order::LockMode::KeyShare).await?;
	let reference = tenant_embedding(
		&EmbeddingSettings(tokio::sync::Mutex::new(&mut *tx)),
		tenant,
	)
	.await?;
	embedding_config(tx, tenant, &reference).await
}

pub(crate) async fn embedding_config(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	reference: &EmbeddingRef,
) -> Result<EmbeddingConfig> {
	let entry = crate::apps::registry::models::Definition::read_of(
		tx,
		tenant,
		&reference.id,
		&reference.version,
	)
	.await?;
	if entry.kind != "embedding" {
		return Err(Error::Invalid(
			"choose a registered embedding definition".into(),
		));
	}
	Ok(serde_json::from_value(entry.config)?)
}

async fn drive_files(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<i64> {
	let sql = Query::select()
		.expr(Func::count(Expr::col("path").into()))
		.from(Alias::new("drive_entries"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("indexed").eq(true))
		.and_where(Expr::col("removed_in_version").is_null())
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&sql).scalar_one(tx).await
}

pub(crate) async fn drive_reembedding_ready(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	pending: &EmbeddingRef,
) -> Result<bool> {
	crate::apps::drives::index::reembedding_ready(tx, tenant, pending).await
}

/// A separate decision bound to the visible target, settings revision and
/// specific attempt. An ordinary update, including Host Access, cannot enter it.
pub(crate) async fn decide_retry(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	actor: &str,
	update: &Update,
	answer: &paid::Answer,
) -> Result<()> {
	if update.confirm {
		return Err(Error::Invalid(
			"decide a retry separately from confirming a model".into(),
		));
	}
	lock_tenant(tx, tenant, crate::database::lock_order::LockMode::Update).await?;
	let current = read(tx, tenant).await?;
	if current.revision != update.expected_revision
		|| current.pending.as_ref() != Some(&update.embedding)
	{
		return Err(Error::Conflict("embedding switch changed".into()));
	}
	paid::decide(
		tx,
		tenant,
		paid::Build::Switch(current.revision),
		actor,
		answer,
	)
	.await?;
	let mut query = Query::update();
	query
		.table(Alias::new(TABLE))
		.value_expr(Alias::new("next_attempt"), Expr::cust("clock_timestamp()"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("revision").eq(current.revision))
		.and_where(Expr::col("pending").is_not_null());
	if answer.decision == paid::Decision::Decline {
		query
			.value_expr(Alias::new("pending"), Expr::null())
			.value_expr(Alias::new("revision"), Expr::col("revision").add(1_i64));
	}
	if native::query(&query.to_string(PostgresQueryBuilder))
		.execute(tx)
		.await?
		.rows_affected()
		!= 1
	{
		return Err(Error::Conflict("embedding switch changed".into()));
	}
	Ok(())
}

pub(crate) async fn change(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	update: Update,
) -> Result<Option<Estimate>> {
	lock_tenant(tx, tenant, crate::database::lock_order::LockMode::Update).await?;
	let current = read(tx, tenant).await?;
	if update.retry.is_some() {
		return Err(Error::Invalid(
			"use a separate embedding retry decision".into(),
		));
	}
	if current.revision != update.expected_revision {
		return Err(Error::Conflict(
			"embedding settings revision changed".into(),
		));
	}
	embedding_config(tx, tenant, &update.embedding).await?;
	let thread_indexes = count(tx, "semantic_indexes", tenant).await?;
	let drive_files = drive_files(tx, tenant).await?;
	if !update.confirm {
		return Ok(Some(Estimate {
			thread_indexes,
			thread_entries: count(tx, "semantic_entries", tenant).await?,
			drive_files,
		}));
	}
	if current.pending.as_ref() == Some(&update.embedding)
		|| current.active == update.embedding && current.pending.is_none()
	{
		return Ok(None);
	}

	if current.pending.is_some()
		&& paid::blocked(tx, tenant, paid::Build::Switch(current.revision)).await?
	{
		return Err(Error::Conflict(
			"resolve the outstanding embedding attempt before replacing this switch".into(),
		));
	}
	let (active, pending) = if thread_indexes == 0 && drive_files == 0 {
		(update.embedding, None)
	} else {
		// Keep queries on the active generation until all replacement indexes
		// have been built and activated.
		let pending = (current.active != update.embedding)
			.then(|| serde_json::to_value(update.embedding))
			.transpose()?;
		(current.active, pending)
	};
	let sql = Query::insert()
		.into_table(Alias::new(TABLE))
		.columns(["tenant", "active", "pending", "revision", "next_attempt"].map(Alias::new))
		.values_expr(vec![
			Expr::value(tenant).into(),
			Expr::value(serde_json::to_value(active)?).into(),
			Expr::value(pending).into(),
			Expr::value(
				current.revision.checked_add(1).ok_or_else(|| {
					Error::Conflict("embedding settings revision exhausted".into())
				})?,
			)
			.into(),
			Expr::current_timestamp().into(),
		])
		.expect("one value per settings column")
		.on_conflict(
			OnConflict::column(Alias::new("tenant"))
				.update_columns(["active", "pending", "revision", "next_attempt"].map(Alias::new))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(tx).await?;
	Ok(None)
}

/// The exact retry deadline returned by PostgreSQL is also the lease token.
/// Reclaim only a due row, and never extend a lease after it has expired.
/// A retry decision resets the deadline, fencing even a still-running owner.
#[derive(Clone)]
pub(crate) struct SwitchClaim {
	pub tenant: String,
	pub revision: i64,
	pub target: EmbeddingRef,
	until: DateTime<Utc>,
}

fn changed() -> Error {
	Error::Conflict("embedding switch claim expired or changed".into())
}

pub(crate) async fn claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	revision: i64,
) -> Result<Option<SwitchClaim>> {
	let query = Query::select()
		.column(Alias::new("pending"))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("revision").eq(revision))
		.and_where(Expr::col("pending").is_not_null())
		.and_where(Expr::col("next_attempt").lte(Expr::cust("clock_timestamp()")))
		.to_owned();
	let Some(target) = crate::database::lock_order::scalar_optional::<EmbeddingRef>(
		&mut *tx,
		crate::database::lock_order::LockResource::TenantEmbeddingSettings,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		query,
	)
	.await?
	else {
		return Ok(None);
	};
	let until = schedule(tx, tenant, revision, None).await?;
	Ok(Some(SwitchClaim {
		tenant: tenant.into(),
		revision,
		target,
		until,
	}))
}

async fn schedule(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	revision: i64,
	previous: Option<&SwitchClaim>,
) -> Result<DateTime<Utc>> {
	let mut update = Query::update();
	update
		.table(Alias::new(TABLE))
		.value_expr(
			Alias::new("next_attempt"),
			Expr::cust("clock_timestamp() + INTERVAL '5 minutes'"),
		)
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("revision").eq(revision))
		.and_where(Expr::col("pending").is_not_null());
	if let Some(previous) = previous {
		update.and_where(previous.live()?);
	}
	let sql = update.returning_all().to_string(PostgresQueryBuilder);
	native::query(&sql)
		.fetch_optional(tx)
		.await?
		.ok_or_else(changed)?
		.try_get("next_attempt")
}

impl SwitchClaim {
	pub(crate) fn key(&self) -> String {
		format!("{}@{}", self.target.id, self.target.version)
	}

	fn live(&self) -> Result<reinhardt::query::SimpleExpr> {
		// Keep the database's microseconds even when rendering a literal.
		Ok(Expr::col("tenant")
			.eq(self.tenant.as_str())
			.and(Expr::col("revision").eq(self.revision))
			.and(Expr::col("pending").eq(Expr::value(serde_json::to_value(&self.target)?)))
			.and(Expr::col("next_attempt").eq(Expr::value(self.until.to_rfc3339())))
			.and(Expr::col("next_attempt").gt(Expr::cust("clock_timestamp()"))))
	}

	pub(crate) async fn renew(&self, tx: &mut dyn TransactionExecutor) -> Result<Self> {
		let until = schedule(tx, &self.tenant, self.revision, Some(self)).await?;
		Ok(Self {
			until,
			..self.clone()
		})
	}

	/// Admission already owns the settings row. Activation must acquire it
	/// after the Tenant fence, including when no Thread indexes exist.
	pub(crate) async fn require(&self, tx: &mut dyn TransactionExecutor, lock: bool) -> Result<()> {
		let mut query = Query::select();
		query
			.column(Alias::new("tenant"))
			.from(Alias::new(TABLE))
			.and_where(self.live()?);
		if lock {
			crate::database::lock_order::query_optional(
				tx,
				crate::database::lock_order::LockResource::TenantEmbeddingSettings,
				vec![crate::database::lock_order::LockKey::Text(
					self.tenant.clone(),
				)],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::Nowait),
				query,
				None,
			)
			.await?
		} else {
			native::query(&query.to_string(PostgresQueryBuilder))
				.fetch_optional(tx)
				.await?
				.map(native::Row::from)
		}
		.ok_or_else(changed)?;
		Ok(())
	}

	pub(crate) async fn activate(&self, tx: &mut dyn TransactionExecutor) -> Result<()> {
		let sql = Query::update()
			.table(Alias::new(TABLE))
			.value_expr(Alias::new("active"), Expr::col("pending"))
			.value_expr(Alias::new("pending"), Expr::null())
			.value_expr(Alias::new("revision"), Expr::col("revision").add(1_i64))
			.and_where(self.live()?)
			.to_string(PostgresQueryBuilder);
		if native::query(&sql).execute(tx).await?.rows_affected() != 1 {
			return Err(changed());
		}
		Ok(())
	}
}
