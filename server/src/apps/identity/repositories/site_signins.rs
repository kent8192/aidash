//! Saved Site Sign-in metadata (ADR 0164, ADR 0234). Every operation runs in
//! a short `Pool::scoped_with` transaction; writes serialize across processes
//! via a durable per-person claim with a monotonic fencing generation and
//! database-clock lease expiry so no DB transaction or advisory lock ever spans
//! Secret Store I/O.
use super::super::models::{
	database_time,
	site_signins::{SiteSignin as Record, SiteSigninClaim as ClaimRecord},
};
use aidash_application::{
	Error, Result,
	site_signins::{Claim, ClaimOutcome, Repository},
	tenancy::TenancyScope,
};
use aidash_domain::site_signins::SiteSignin;
use async_trait::async_trait;
use chrono::Duration;
use reinhardt::{
	db::{backends::TransactionExecutor, orm::Model},
	query::{Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}

fn framework(e: impl Into<reinhardt::core::exception::Error>) -> Error {
	crate::Error::from(e.into()).into()
}
fn contract(r: Record) -> SiteSignin {
	SiteSignin {
		id: r.id,
		tenant: r.tenant,
		subject: r.subject,
		domain: r.domain,
		secret_resource: r.secret_resource,
		pinned_version: r.pinned_version,
		size_bytes: r.size_bytes,
		saved_at: r.saved_at,
	}
}
fn owner_key(tenant: &str, subject: &str) -> String {
	serde_json::json!([tenant, subject]).to_string()
}
async fn list_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> Result<Vec<SiteSignin>> {
	Ok(Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_subject().eq(subject))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(contract)
		.collect())
}
async fn require_claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	claim: Claim,
) -> crate::Result<()> {
	let now = database_time(tx).await?;
	let key = owner_key(tenant, subject);
	let current = ClaimRecord::objects()
		.filter(ClaimRecord::field_owner_key().eq(key.as_str()))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop();
	let valid = current.is_some_and(|row| {
		row.tenant == tenant
			&& row.subject == subject
			&& row.generation == claim.generation
			&& row.owner_token == Some(claim.owner_token)
			&& row.lease_until.is_some_and(|until| until > now)
	});
	if !valid {
		return Err(crate::Error::Conflict(
			"Saved Site Sign-in claim lost".into(),
		));
	}
	Ok(())
}
async fn lock_claim_row(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> crate::Result<Option<ClaimRecord>> {
	let key = owner_key(tenant, subject);
	let row = crate::database::native::query_as::<ClaimRecord>(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from("site_signin_claims")
			.and_where(Expr::col("owner_key").eq(Expr::value(key)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	Ok(row)
}
async fn run_scoped<T: Send + 'static>(
	pool: &crate::database::native::Pool,
	tenant: &str,
	work: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> crate::Result<T>
	+ Send
	+ 'static,
) -> Result<T> {
	let pool = pool.clone();
	let scope = TenancyScope::tenant(tenant)?;
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move { pool.scoped_with(outside, &scope, work).await })
	})
	.await
	.map_err(|error| crate::Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}

#[async_trait]
impl Repository for NativeRepository {
	async fn list(&self, tenant: &str, subject: &str) -> Result<Vec<SiteSignin>> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, async move |tx| {
			list_in(tx.as_mut(), &tenant_owned, &subject_owned)
				.await
				.map_err(|e| crate::Error::Conflict(e.to_string()))
		})
		.await
	}
	async fn acquire_claim(
		&self,
		tenant: &str,
		subject: &str,
		lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		let lease = Duration::seconds(lease_seconds.max(1));
		run_scoped(&self.pool, tenant, async move |tx| {
			let now = database_time(tx.as_mut()).await?;
			let key = owner_key(&tenant_owned, &subject_owned);
			// Serialize row creation/updates on the unique owner_key.
			if let Some(mut existing) =
				lock_claim_row(tx.as_mut(), &tenant_owned, &subject_owned).await?
			{
				if existing.owner_token.is_some()
					&& existing.lease_until.is_some_and(|until| until > now)
				{
					return Ok(ClaimOutcome::Busy);
				}
				let generation = existing
					.generation
					.checked_add(1)
					.ok_or_else(|| crate::Error::Conflict("claim generation overflow".into()))?;
				let token = Uuid::new_v4();
				existing.generation = generation;
				existing.owner_token = Some(token);
				existing.lease_until = Some(now + lease);
				existing.updated_at = now;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &existing)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				return Ok(ClaimOutcome::Acquired(Claim {
					owner_token: token,
					generation,
				}));
			}
			let token = Uuid::new_v4();
			let lease_until = now + lease;
			let record = ClaimRecord::build()
				.owner_key(key.clone())
				.tenant(tenant_owned.clone())
				.subject(subject_owned.clone())
				.generation(1_i64)
				.owner_token(Some(token))
				.lease_until(Some(lease_until))
				.updated_at(now)
				.finish();
			// Single conflict-safe insert so concurrent first writers never abort the transaction.
			let (sql, values) = Query::insert()
				.into_table("site_signin_claims")
				.columns([
					"owner_key",
					"tenant",
					"subject",
					"generation",
					"owner_token",
					"lease_until",
					"updated_at",
				])
				.values_panic([
					key.clone().into(),
					record.tenant.into(),
					record.subject.into(),
					1_i64.into(),
					token.into(),
					lease_until.into(),
					now.into(),
				])
				.on_conflict(
					reinhardt::query::OnConflict::column("owner_key")
						.do_nothing()
						.to_owned(),
				)
				.build(PostgresQueryBuilder);
			let inserted = tx
				.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
				.await
				.map_err(crate::Error::from)?;
			if inserted.rows_affected == 1 {
				return Ok(ClaimOutcome::Acquired(Claim {
					owner_token: token,
					generation: 1,
				}));
			}
			Ok(ClaimOutcome::Busy)
		})
		.await
	}
	async fn release_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, async move |tx| {
			let Some(mut row) = lock_claim_row(tx.as_mut(), &tenant_owned, &subject_owned).await?
			else {
				return Ok(());
			};
			if row.generation == claim.generation && row.owner_token == Some(claim.owner_token) {
				row.owner_token = None;
				row.lease_until = None;
				row.updated_at = database_time(tx.as_mut()).await?;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			}
			Ok(())
		})
		.await
	}
	async fn list_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
	) -> Result<Vec<SiteSignin>> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, async move |tx| {
			require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
			list_in(tx.as_mut(), &tenant_owned, &subject_owned)
				.await
				.map_err(|e| crate::Error::Conflict(e.to_string()))
		})
		.await
	}
	async fn upsert_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		row: &SiteSignin,
	) -> Result<()> {
		if row.tenant != tenant || row.subject != subject {
			return Err(Error::Forbidden);
		}
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		let row = row.clone();
		run_scoped(&self.pool, tenant, async move |tx| {
			require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
			let exists = list_in(tx.as_mut(), &tenant_owned, &subject_owned)
				.await
				.map_err(|e| crate::Error::Conflict(e.to_string()))?
				.iter()
				.any(|r| r.id == row.id);
			let record = Record::build()
				.id(row.id)
				.tenant(row.tenant)
				.subject(row.subject)
				.domain(row.domain)
				.secret_resource(row.secret_resource)
				.pinned_version(row.pinned_version)
				.size_bytes(row.size_bytes)
				.saved_at(row.saved_at)
				.finish();
			if exists {
				Record::objects()
					.save_with_executor(tx.as_mut(), &record)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			} else {
				Record::objects()
					.insert_with_executor(tx.as_mut(), &record)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			}
			Ok(())
		})
		.await
	}
	async fn remove_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<()> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, async move |tx| {
			require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
			if !list_in(tx.as_mut(), &tenant_owned, &subject_owned)
				.await
				.map_err(|e| crate::Error::Conflict(e.to_string()))?
				.iter()
				.any(|r| r.id == id)
			{
				return Err(crate::Error::Forbidden);
			}
			Record::objects()
				.delete_with_executor(tx.as_mut(), id)
				.await
				.map_err(reinhardt::core::exception::Error::from)?;
			Ok(())
		})
		.await
	}
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>> {
		let tenant_owned = tenant.to_owned();
		run_scoped(&self.pool, tenant, async move |tx| {
			let mut subjects: Vec<_> = Record::objects()
				.filter(Record::field_tenant().eq(tenant_owned.as_str()))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.into_iter()
				.map(|r| r.subject)
				.collect();
			subjects.sort();
			subjects.dedup();
			Ok(subjects)
		})
		.await
	}
}
