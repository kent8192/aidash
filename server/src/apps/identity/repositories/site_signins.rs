//! Saved Site Sign-in metadata (ADR 0164, ADR 0234). Every operation runs in
//! a short `Pool::scoped_with` transaction; writes serialize across processes
//! via a durable per-person claim with a monotonic fencing generation and
//! database-clock lease expiry so no DB transaction or advisory lock ever spans
//! Secret Store I/O.
use super::super::{
	models::{
		database_time,
		site_signins::{SiteSignin as Record, SiteSigninClaim as ClaimRecord},
	},
	services::secret_authority::Authority,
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
	query::{ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}
/// [`NativeRepository`] for one person's change: it happens only if that
/// person may still make it (ADR 0234).
pub(crate) struct AuthorizedRepository {
	pub native: NativeRepository,
	pub authority: Authority,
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
	let current = lock_claim_row(tx, tenant, subject).await?;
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
	crate::database::lock_order::queries::query_optional_model::<ClaimRecord>(
		tx,
		crate::database::lock_order::LockResource::SiteSigninClaims,
		vec![crate::database::lock_order::LockKey::Text(key.clone())],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("site_signin_claims")
			.and_where(Expr::col("owner_key").eq(Expr::value(key)))
			.to_owned(),
	)
	.await
}
async fn run_scoped<T: Send + 'static>(
	pool: &crate::database::native::Pool,
	tenant: &str,
	work: impl for<'t> FnOnce(
		&'t mut crate::database::native::Transaction,
	) -> futures_util::future::BoxFuture<'t, crate::Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	let pool = pool.clone();
	let scope = TenancyScope::tenant(tenant)?;
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			pool.scoped_boxed(outside, &scope, move |tx, _within| work(tx))
				.await
		})
	})
	.await
	.map_err(|error| crate::Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}
impl NativeRepository {
	async fn upsert_fenced_with(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		row: &SiteSignin,
		authority: Option<Authority>,
	) -> Result<()> {
		if row.tenant != tenant || row.subject != subject {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		let row = row.clone();
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				// Re-check authority before taking claim/row locks so lock order
				// matches DashboardIdentities -> site_signin_claims -> SiteSignins.
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
				let exists = list_in(tx.as_mut(), &tenant_owned, &subject_owned)
					.await
					.map_err(crate::Error::from)?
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
		})
		.await
	}
	async fn mark_deleted_fenced_with(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		ids: &[Uuid],
		authority: Option<Authority>,
	) -> Result<()> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		let ids = ids.to_vec();
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
				let rows = list_in(tx.as_mut(), &tenant_owned, &subject_owned)
					.await
					.map_err(crate::Error::from)?;
				for id in ids {
					let Some(row) = rows.iter().find(|r| r.id == id) else {
						return Err(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					};
					let record = Record::build()
						.id(row.id)
						.tenant(row.tenant.clone())
						.subject(row.subject.clone())
						.domain(row.domain.clone())
						.secret_resource(row.secret_resource.clone())
						.pinned_version(String::new())
						.size_bytes(0)
						.saved_at(row.saved_at)
						.finish();
					Record::objects()
						.save_with_executor(tx.as_mut(), &record)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
				}
				Ok(())
			})
		})
		.await
	}
}

#[async_trait]
impl Repository for AuthorizedRepository {
	async fn list(&self, tenant: &str, subject: &str) -> Result<Vec<SiteSignin>> {
		self.native.list(tenant, subject).await
	}
	async fn acquire_claim(
		&self,
		tenant: &str,
		subject: &str,
		lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		self.native
			.acquire_claim(tenant, subject, lease_seconds)
			.await
	}
	async fn release_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()> {
		self.native.release_claim(tenant, subject, claim).await
	}
	async fn list_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
	) -> Result<Vec<SiteSignin>> {
		self.native.list_fenced(tenant, subject, claim).await
	}
	async fn upsert_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		row: &SiteSignin,
	) -> Result<()> {
		self.native
			.upsert_fenced_with(tenant, subject, claim, row, Some(self.authority.clone()))
			.await
	}
	async fn mark_deleted_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		ids: &[Uuid],
	) -> Result<()> {
		self.native
			.mark_deleted_fenced_with(tenant, subject, claim, ids, Some(self.authority.clone()))
			.await
	}
	async fn remove_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<()> {
		self.native.remove_fenced(tenant, subject, claim, id).await
	}
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>> {
		self.native.subjects(tenant).await
	}
}

#[async_trait]
impl Repository for NativeRepository {
	async fn list(&self, tenant: &str, subject: &str) -> Result<Vec<SiteSignin>> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				list_in(tx.as_mut(), &tenant_owned, &subject_owned)
					.await
					.map_err(crate::Error::from)
			})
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
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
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
					let generation = existing.generation.checked_add(1).ok_or_else(|| {
						crate::Error::Conflict("claim generation overflow".into())
					})?;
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
					.values_panic::<_, reinhardt::query::Value>([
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
		})
		.await
	}
	async fn release_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()> {
		let tenant_owned = tenant.to_owned();
		let subject_owned = subject.to_owned();
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				let Some(mut row) =
					lock_claim_row(tx.as_mut(), &tenant_owned, &subject_owned).await?
				else {
					return Ok(());
				};
				if row.generation == claim.generation && row.owner_token == Some(claim.owner_token)
				{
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
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
				list_in(tx.as_mut(), &tenant_owned, &subject_owned)
					.await
					.map_err(crate::Error::from)
			})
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
		self.upsert_fenced_with(tenant, subject, claim, row, None)
			.await
	}
	async fn mark_deleted_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		ids: &[Uuid],
	) -> Result<()> {
		self.mark_deleted_fenced_with(tenant, subject, claim, ids, None)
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
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
				require_claim(tx.as_mut(), &tenant_owned, &subject_owned, claim).await?;
				let rows = list_in(tx.as_mut(), &tenant_owned, &subject_owned)
					.await
					.map_err(crate::Error::from)?;
				let Some(row) = rows.iter().find(|r| r.id == id) else {
					return Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				};
				// Only tombstones marked through mark_deleted_fenced (which checks
				// authority) may be deleted here.
				if !row.pinned_version.is_empty() {
					return Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				Record::objects()
					.delete_with_executor(tx.as_mut(), id)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>> {
		let tenant_owned = tenant.to_owned();
		run_scoped(&self.pool, tenant, move |tx| {
			Box::pin(async move {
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
		})
		.await
	}
}
