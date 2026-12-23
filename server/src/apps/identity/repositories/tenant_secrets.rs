//! Native Tenant locks, Tenant Secret metadata persistence and metadata-only
//! lifecycle events. A Tenant Secret's value is never read here.
use super::super::{
	models::tenant_secrets::TenantSecret as Record,
	services::secret_authority::{self, Authority},
};
use crate::database::native::Transaction;
use aidash_application::{
	Error, Result,
	tenant_secrets::{RECONCILIATION_BATCH_SIZE, Repository, Scope},
};
use aidash_domain::tenant_secrets::TenantSecret;
use async_trait::async_trait;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}
struct NativeScope {
	tx: Transaction,
	tenant: String,
	/// Who changes the secrets in this scope, if a person asked for it.
	authority: Option<Authority>,
	changed: bool,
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
impl NativeRepository {
	async fn open(&self, tenant: &str, authority: Option<Authority>) -> Result<Box<dyn Scope>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		if let Err(error) = crate::database::lock_order::advisory_xact(
			tx.as_mut(),
			crate::database::lock_order::LockResource::AdvisoryTenantSecret,
			crate::database::lock_order::LockKey::Text(tenant.to_owned()),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(tenant).into(), Expr::value(71003237_i64).into()],
			)],
		)
		.await
		{
			return Err(tx.abandon(error.into()).await.into());
		}
		Ok(Box::new(NativeScope {
			tx,
			tenant: tenant.into(),
			authority,
			changed: false,
		}))
	}
}
#[async_trait]
impl Repository for AuthorizedRepository {
	async fn begin(&self, tenant: &str) -> Result<Box<dyn Scope>> {
		self.native.open(tenant, Some(self.authority.clone())).await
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
	async fn begin(&self, tenant: &str) -> Result<Box<dyn Scope>> {
		self.open(tenant, None).await
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<TenantSecret>> {
		// Cleanup reads every Tenant's rows.
		let pool = self.pool.clone();
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::CredentialReconcile,
		);
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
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
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?.into_iter().map(contract).collect()
	}
	async fn all(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					Record::objects()
						.filter(Record::field_tenant().eq(tenant.as_str()))
						.order_by(&["id"])
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?.into_iter().map(contract).collect()
	}
}
#[async_trait]
impl Scope for NativeScope {
	async fn named(&mut self, name: &str) -> Result<Option<TenantSecret>> {
		let rows = Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_name().eq(name))
			.filter(Record::field_owner().is_null())
			.filter(Record::field_state().ne("deleted"))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(failed)?;
		rows.into_iter().next().map(contract).transpose()
	}
	async fn by_id(&mut self, id: Uuid) -> Result<Option<TenantSecret>> {
		let rows = Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_id().eq(id))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(failed)?;
		rows.into_iter().next().map(contract).transpose()
	}
	async fn list(&mut self) -> Result<Vec<TenantSecret>> {
		let rows = Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_state().ne("deleted"))
			.order_by(&["name"])
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(failed)?;
		rows.into_iter().map(contract).collect()
	}
	async fn count(&mut self) -> Result<usize> {
		Ok(Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_state().ne("deleted"))
			.count_with_executor(self.tx.as_mut())
			.await
			.map_err(failed)? as usize)
	}
	async fn insert(&mut self, value: &TenantSecret) -> Result<()> {
		if value.tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let row: Record = serde_json::from_value(serde_json::to_value(value)?)?;
		self.changed = true;
		// A concurrent writer of the same name loses to the unique index.
		Record::objects()
			.insert_with_executor(self.tx.as_mut(), &row)
			.await
			.map_err(|_| Error::Conflict("a Tenant Secret of that name exists".into()))?;
		Ok(())
	}
	async fn save(&mut self, value: &TenantSecret, event: &str, actor: &str) -> Result<()> {
		if value.tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		self.changed = true;
		let row: Record = serde_json::from_value(serde_json::to_value(value)?)?;
		Record::objects()
			.save_with_executor(self.tx.as_mut(), &row)
			.await
			.map_err(failed)?;
		// Metadata only: never the value, its Fingerprint or its last characters.
		crate::apps::execution::models::event_records::append(
			self.tx.as_mut(),
			None,
			event,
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
	}
	async fn answer_setting(&mut self, id: Uuid, name: &str, actor: &str) -> Result<()> {
		use crate::apps::execution::models::HumanRequest;
		let tx = self.tx.as_mut();
		let request =
			HumanRequest::read_in(tx, id, false)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
		let request = HumanRequest::lock_setting(tx, id, request.run_id).await?;
		let form: aidash_domain::setting_requests::Form = serde_json::from_str(&request.prompt)?;
		if !matches!(&form,aidash_domain::setting_requests::Form::Secret{name:target,oauth_client:None,..} if target==name)
		{
			return Err(Error::ForbiddenBecause(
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
	async fn remove(&mut self, id: Uuid) -> Result<()> {
		Record::objects()
			.delete_with_executor(self.tx.as_mut(), id)
			.await
			.map_err(failed)?;
		Ok(())
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		let Self {
			tx,
			authority,
			changed,
			..
		} = *self;
		Ok(secret_authority::commit(tx, authority.filter(|_| changed).as_ref()).await?)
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
