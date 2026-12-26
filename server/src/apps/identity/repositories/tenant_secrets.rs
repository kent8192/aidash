//! Native Tenant Secret metadata persistence and metadata-only lifecycle
//! events (ADR 0051, ADR 0234). Every call runs in a short `Pool::scoped_with`
//! transaction; mutations and reconciliation serialize via durable rows in
//! `tenant_secret_claims` so no DB transaction or advisory lock ever spans
//! Secret Store I/O. A Tenant Secret's value is never read here.
use super::super::{
	models::{
		database_time,
		tenant_secrets::{TenantSecret as Record, TenantSecretClaim as ClaimRecord},
	},
	services::secret_authority::{Authority, Hold},
};
use aidash_application::{
	Error, Result,
	tenant_secrets::{Claim, ClaimOutcome, RECONCILIATION_BATCH_SIZE, Repository},
};
use aidash_domain::tenant_secrets::TenantSecret;
use async_trait::async_trait;
use chrono::Duration;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	ColumnRef, Expr, ExprTrait, IntoIden, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}
/// [`NativeRepository`] for one person's change: each record commits only if
/// that person may still make the change (ADR 0234).
pub(crate) struct AuthorizedRepository {
	pub native: NativeRepository,
	pub authority: Authority,
}
fn contract(row: Record) -> Result<TenantSecret> {
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}
fn failed(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	crate::Error::from(error.into()).into()
}
async fn run_scoped<T: Send + 'static>(
	pool: &crate::database::native::Pool,
	scope: aidash_application::tenancy::TenancyScope,
	work: impl for<'t> FnOnce(
		&'t mut crate::database::native::Transaction,
	) -> futures_util::future::BoxFuture<'t, crate::Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	let pool = pool.clone();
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
async fn lock_claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> crate::Result<Option<ClaimRecord>> {
	crate::database::lock_order::queries::query_optional_model::<ClaimRecord>(
		tx,
		crate::database::lock_order::LockResource::TenantSecretClaims,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("tenant_secret_claims")
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.to_owned(),
	)
	.await
}
/// The Tenant Secret `id`, locked for a change.
async fn lock_secret(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> crate::Result<Option<Record>> {
	crate::database::lock_order::queries::query_optional_model::<Record>(
		tx,
		crate::database::lock_order::LockResource::TenantSecrets,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Record::table_name())
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
	.await
}
/// Takes the claim, and the Tenant Secret that is changed, before the authority reads the Run
/// and Thread of a Setting Request, which rank after them (ADR 0256).
fn hold_change(tenant: &str, secret: Option<Uuid>) -> Hold {
	let tenant = tenant.to_owned();
	Box::new(move |tx| {
		Box::pin(async move {
			lock_claim(tx.as_mut(), &tenant).await?;
			if let Some(id) = secret {
				lock_secret(tx.as_mut(), &tenant, id).await?;
			}
			Ok(())
		})
	})
}
async fn require_claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	claim: Claim,
) -> crate::Result<()> {
	let now = database_time(tx).await?;
	let valid = lock_claim(tx, tenant).await?.is_some_and(|row| {
		row.tenant == tenant
			&& row.generation == claim.generation
			&& row.owner_token == Some(claim.owner_token)
			&& row.lease_until.is_some_and(|until| until > now)
	});
	if !valid {
		return Err(crate::Error::Conflict("Tenant Secret claim lost".into()));
	}
	Ok(())
}
async fn named_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	name: &str,
) -> crate::Result<Option<TenantSecret>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_name().eq(name))
		.filter(Record::field_owner().is_null())
		.filter(Record::field_state().ne("deleted"))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	rows.into_iter()
		.next()
		.map(|r| contract(r).map_err(crate::Error::from))
		.transpose()
}
async fn list_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> crate::Result<Vec<TenantSecret>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_state().ne("deleted"))
		.order_by(&["name"])
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	rows.into_iter()
		.map(|r| contract(r).map_err(crate::Error::from))
		.collect()
}
async fn by_id_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> crate::Result<Option<TenantSecret>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	rows.into_iter()
		.next()
		.map(|r| contract(r).map_err(crate::Error::from))
		.transpose()
}
async fn owned_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	owner: Option<&str>,
	name: &str,
) -> crate::Result<Option<TenantSecret>> {
	Ok(list_in(tx, tenant)
		.await?
		.into_iter()
		.find(|row| row.owner.as_deref() == owner && row.name == name))
}
async fn answer_setting_in(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	name: &str,
	actor: &str,
) -> crate::Result<()> {
	use crate::apps::execution::models::HumanRequest;
	let request =
		HumanRequest::read_in(tx, id, false)
			.await?
			.ok_or(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
	let request = HumanRequest::lock_setting(tx, id, request.run_id).await?;
	let form: aidash_domain::setting_requests::Form = serde_json::from_str(&request.prompt)?;
	if !matches!(&form, aidash_domain::setting_requests::Form::Secret{name:target,oauth_client:None,..} if target==name)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	HumanRequest::record_answer(
		tx,
		id,
		form.outcome("saved"),
		actor,
		Some(request.thread_id),
	)
	.await?;
	Ok(())
}
impl NativeRepository {
	async fn insert_fenced_with(
		&self,
		tenant: &str,
		claim: Claim,
		max_per_tenant: usize,
		value: &TenantSecret,
		authority: Option<Authority>,
	) -> Result<()> {
		if value.tenant != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let value = value.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: DashboardIdentities -> tenant_secret_claims -> TenantSecrets ->
				// what the check reads.
				if let Some(authority) = &authority {
					authority
						.require_with(tx, Some(hold_change(&tenant, None)))
						.await?;
				}
				require_claim(tx.as_mut(), &tenant, claim).await?;
				let count = Record::objects()
					.filter(Record::field_tenant().eq(tenant.as_str()))
					.filter(Record::field_state().ne("deleted"))
					.count_with_executor(tx.as_mut())
					.await
					.map_err(reinhardt::core::exception::Error::from)? as usize;
				if count >= max_per_tenant {
					return Err(crate::Error::Conflict("Tenant Secret quota reached".into()));
				}
				let row: Record = serde_json::from_value(serde_json::to_value(&value)?)?;
				Record::objects()
					.insert_with_executor(tx.as_mut(), &row)
					.await
					.map_err(|_| {
						crate::Error::Conflict("a Tenant Secret of that name exists".into())
					})?;
				Ok(())
			})
		})
		.await
	}
	#[allow(clippy::too_many_arguments)]
	async fn save_fenced_with(
		&self,
		tenant: &str,
		claim: Claim,
		expected_revision: i64,
		value: &TenantSecret,
		event: &str,
		actor: &str,
		setting_request: Option<(Uuid, &str)>,
		authority: Option<Authority>,
	) -> Result<()> {
		if value.tenant != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let value = value.clone();
		let event = event.to_owned();
		let actor = actor.to_owned();
		let setting_request = setting_request.map(|(id, name)| (id, name.to_owned()));
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				if let Some(authority) = &authority {
					authority
						.require_with(tx, Some(hold_change(&tenant, Some(value.id))))
						.await?;
				}
				require_claim(tx.as_mut(), &tenant, claim).await?;
				let existing = lock_secret(tx.as_mut(), &tenant, value.id)
					.await?
					.ok_or_else(|| crate::Error::NotFound("Tenant Secret".into()))?;
				if existing.revision != expected_revision {
					return Err(crate::Error::Conflict(
						"stale Tenant Secret revision".into(),
					));
				}
				if let Some((request_id, name)) = setting_request {
					answer_setting_in(tx.as_mut(), request_id, &name, &actor).await?;
				}
				let row: Record = serde_json::from_value(serde_json::to_value(&value)?)?;
				Record::objects()
					.save_with_executor(tx.as_mut(), &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				// Metadata only: never the value, its Fingerprint or its last characters.
				crate::apps::execution::models::event_records::append(
					tx.as_mut(),
					None,
					&event,
					json!({
						"tenant": value.tenant,
						"id": value.id,
						"name": value.name,
						"owner": value.owner,
						"hosts": value.hosts,
						"state": value.state,
						"revision": value.revision,
						"actor": actor,
					}),
				)
				.await?;
				Ok(())
			})
		})
		.await
	}
}

#[async_trait]
impl Repository for AuthorizedRepository {
	async fn named(&self, tenant: &str, name: &str) -> Result<Option<TenantSecret>> {
		self.native.named(tenant, name).await
	}
	async fn owned(
		&self,
		tenant: &str,
		owner: Option<&str>,
		name: &str,
	) -> Result<Option<TenantSecret>> {
		self.native.owned(tenant, owner, name).await
	}
	async fn by_id(&self, tenant: &str, id: Uuid) -> Result<Option<TenantSecret>> {
		self.native.by_id(tenant, id).await
	}
	async fn list(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		self.native.list(tenant).await
	}
	async fn acquire_claim(&self, tenant: &str, lease_seconds: i64) -> Result<ClaimOutcome> {
		self.native.acquire_claim(tenant, lease_seconds).await
	}
	async fn release_claim(&self, tenant: &str, claim: Claim) -> Result<()> {
		self.native.release_claim(tenant, claim).await
	}
	async fn owned_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		owner: Option<&str>,
		name: &str,
	) -> Result<Option<TenantSecret>> {
		self.native.owned_fenced(tenant, claim, owner, name).await
	}
	async fn by_id_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<Option<TenantSecret>> {
		self.native.by_id_fenced(tenant, claim, id).await
	}
	async fn insert_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		max_per_tenant: usize,
		value: &TenantSecret,
	) -> Result<()> {
		self.native
			.insert_fenced_with(
				tenant,
				claim,
				max_per_tenant,
				value,
				Some(self.authority.clone()),
			)
			.await
	}
	async fn save_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		expected_revision: i64,
		value: &TenantSecret,
		event: &str,
		actor: &str,
		setting_request: Option<(Uuid, &str)>,
	) -> Result<()> {
		self.native
			.save_fenced_with(
				tenant,
				claim,
				expected_revision,
				value,
				event,
				actor,
				setting_request,
				Some(self.authority.clone()),
			)
			.await
	}
	async fn remove_fenced(&self, tenant: &str, claim: Claim, id: Uuid) -> Result<()> {
		self.native.remove_fenced(tenant, claim, id).await
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<TenantSecret>> {
		self.native.reconciliation_candidates(after, limit).await
	}
	async fn all(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		self.native.all(tenant).await
	}
}

#[async_trait]
impl Repository for NativeRepository {
	async fn named(&self, tenant: &str, name: &str) -> Result<Option<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let name = name.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move { named_in(tx.as_mut(), &tenant, &name).await })
		})
		.await
	}
	async fn owned(
		&self,
		tenant: &str,
		owner: Option<&str>,
		name: &str,
	) -> Result<Option<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let owner = owner.map(str::to_owned);
		let name = name.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move { owned_in(tx.as_mut(), &tenant, owner.as_deref(), &name).await })
		})
		.await
	}
	async fn by_id(&self, tenant: &str, id: Uuid) -> Result<Option<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move { by_id_in(tx.as_mut(), &tenant, id).await })
		})
		.await
	}
	async fn list(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move { list_in(tx.as_mut(), &tenant).await })
		})
		.await
	}
	async fn acquire_claim(&self, tenant: &str, lease_seconds: i64) -> Result<ClaimOutcome> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let lease = Duration::seconds(lease_seconds.max(1));
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let now = database_time(tx.as_mut()).await?;
				if let Some(mut existing) = lock_claim(tx.as_mut(), &tenant).await? {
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
				let (sql, values) = Query::insert()
					.into_table("tenant_secret_claims")
					.columns([
						"tenant",
						"generation",
						"owner_token",
						"lease_until",
						"updated_at",
					])
					.values_panic::<_, reinhardt::query::Value>([
						tenant.into(),
						1_i64.into(),
						token.into(),
						lease_until.into(),
						now.into(),
					])
					.on_conflict(OnConflict::column("tenant").do_nothing().to_owned())
					.build(PostgresQueryBuilder);
				let inserted = tx.execute(&sql, convert_values(values)).await?;
				if inserted.rows_affected == 1 {
					Ok(ClaimOutcome::Acquired(Claim {
						owner_token: token,
						generation: 1,
					}))
				} else {
					Ok(ClaimOutcome::Busy)
				}
			})
		})
		.await
	}
	async fn release_claim(&self, tenant: &str, claim: Claim) -> Result<()> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let Some(mut row) = lock_claim(tx.as_mut(), &tenant).await? else {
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
	async fn owned_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		owner: Option<&str>,
		name: &str,
	) -> Result<Option<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let owner = owner.map(str::to_owned);
		let name = name.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				require_claim(tx.as_mut(), &tenant, claim).await?;
				owned_in(tx.as_mut(), &tenant, owner.as_deref(), &name).await
			})
		})
		.await
	}
	async fn by_id_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<Option<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				require_claim(tx.as_mut(), &tenant, claim).await?;
				by_id_in(tx.as_mut(), &tenant, id).await
			})
		})
		.await
	}
	async fn insert_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		max_per_tenant: usize,
		value: &TenantSecret,
	) -> Result<()> {
		self.insert_fenced_with(tenant, claim, max_per_tenant, value, None)
			.await
	}
	#[allow(clippy::too_many_arguments)]
	async fn save_fenced(
		&self,
		tenant: &str,
		claim: Claim,
		expected_revision: i64,
		value: &TenantSecret,
		event: &str,
		actor: &str,
		setting_request: Option<(Uuid, &str)>,
	) -> Result<()> {
		self.save_fenced_with(
			tenant,
			claim,
			expected_revision,
			value,
			event,
			actor,
			setting_request,
			None,
		)
		.await
	}
	async fn remove_fenced(&self, tenant: &str, claim: Claim, id: Uuid) -> Result<()> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				require_claim(tx.as_mut(), &tenant, claim).await?;
				Record::objects()
					.delete_with_executor(tx.as_mut(), id)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<TenantSecret>> {
		// Cleanup reads every Tenant's rows.
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::CredentialReconcile,
		);
		let rows = run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let mut query = Record::objects()
					.filter(
						Record::field_state()
							.ne("deleted")
							.or(Record::field_pinned_version().is_not_null()),
					)
					.order_by(&["id"])
					.limit(limit.clamp(1, RECONCILIATION_BATCH_SIZE));
				if let Some(after) = after {
					query = query.filter(Record::field_id().gt(after));
				}
				query
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)
			})
		})
		.await?;
		rows.into_iter().map(contract).collect()
	}
	async fn all(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let rows = run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				Record::objects()
					.filter(Record::field_tenant().eq(tenant.as_str()))
					.order_by(&["id"])
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)
			})
		})
		.await?;
		rows.into_iter().map(contract).collect()
	}
}

/// The active shared Tenant Secrets of `tenant`, read inside the caller's
/// transaction. A pending or deleted name is not usable, so it is left out.
pub(crate) async fn active_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Vec<aidash_application::tenant_secrets::Metadata>> {
	Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_owner().is_null())
		.filter(Record::field_state().eq("active"))
		.order_by(&["name"])
		.all_with_executor(tx)
		.await
		.map_err(failed)?
		.into_iter()
		.map(|row| contract(row).map(Into::into))
		.collect()
}

/// The hosts of the active Tenant Secret `name` of `tenant`, read inside the
/// caller's transaction so definition admission sees what the Tenant sees.
pub(crate) async fn active_hosts_in<E: reinhardt::db::orm::OrmExecutor>(
	db: &mut E,
	tenant: &str,
	name: &str,
) -> Result<Option<Vec<String>>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_name().eq(name))
		.filter(Record::field_owner().is_null())
		.filter(Record::field_state().eq("active"))
		.all_with_db(db)
		.await
		.map_err(failed)?;
	Ok(rows.into_iter().next().map(|row| row.hosts))
}

/// The same, for the Tenant of the transaction's own scope.
pub(crate) async fn active_hosts(
	tx: &mut dyn TransactionExecutor,
	name: &str,
) -> Result<Option<Vec<String>>> {
	let (sql, values) = Query::select()
		.expr_as(crate::database::scope::tenant(), "tenant".into_iden())
		.build(PostgresQueryBuilder);
	let row = tx
		.fetch_one(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?;
	let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
	let tenant = data["tenant"].as_str().unwrap_or_default().to_owned();
	if tenant.is_empty() {
		return Ok(None);
	}
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(&tenant))
		.filter(Record::field_name().eq(name))
		.filter(Record::field_owner().is_null())
		.filter(Record::field_state().eq("active"))
		.all_with_executor(tx)
		.await
		.map_err(failed)?;
	Ok(rows.into_iter().next().map(|row| row.hosts))
}
