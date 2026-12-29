//! The names of deleted secrets of a Secret Store outside this database
//! (ADR 0234).
//!
//! PostgreSQL refuses a late write under the resource's row lock. A remote Store
//! cannot: a write that was sent, or decided, before a deletion can arrive after
//! it and leave a secret that no record names. The name of every deleted secret
//! is therefore recorded before its deletion. A later write of that name is
//! refused here, and a sweep deletes again what still arrived. Names carry no
//! Tenant and outlive its purge, because a write can too.
use super::super::models::secret_store::RetiredSecretName;
use crate::database::native::{Pool, Transaction};
use aidash_application::{
	Error, OutsideTx, Result,
	duties::ManagedWebhookSecrets,
	provider_credentials::{ClientBinding, Store, retired},
	tenancy::TenancyScope,
};
use async_trait::async_trait;
use reinhardt::{
	db::orm::{Model, execution::convert_values},
	query::{
		Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
	},
};
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

/// A request to the Store ends within its 20 second timeout. The first sweep
/// comes after that; each later one waits as long as the name is retired
/// already, so the work for one name grows only with the logarithm of its age.
const FIRST_SWEEP: &str = "interval '1 minute'";
/// The pause after a failed sweep of one name.
const RETRY_SWEEP: &str = "interval '10 minutes'";
/// Names swept in one pass.
const SWEEP_LIMIT: u64 = 25;

fn failed(error: impl Into<reinhardt::core::exception::Error>) -> crate::Error {
	crate::Error::from(error.into())
}

#[derive(Clone)]
struct RetiredNames(Pool);
impl RetiredNames {
	/// Records `resource` as deleted for good. Repeating it changes nothing.
	async fn retire(
		&self,
		outside: &mut aidash_application::OutsideTx,
		resource: &str,
	) -> Result<()> {
		let (sql, values) = Query::insert()
			.into_table(Alias::new(RetiredSecretName::table_name()))
			.columns(["resource", "retired_at", "sweep_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(resource))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust(format!("clock_timestamp() + {FIRST_SWEEP}")))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("resource"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		self.0
			.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
				tx.as_mut()
					.execute(&sql, convert_values(values))
					.await
					.map_err(failed)?;
				Ok(())
			})
			.await
			.map_err(Error::from)
	}
	/// Refuses a name that was deleted before this write began.
	async fn require_live(
		&self,
		outside: &mut aidash_application::OutsideTx,
		resource: &str,
	) -> Result<()> {
		let row = self
			.0
			.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
				RetiredSecretName::objects()
					.filter(RetiredSecretName::field_resource().eq(resource))
					.all_with_executor(tx.as_mut())
					.await
					.map_err(failed)
			})
			.await?;
		if row.is_empty() {
			Ok(())
		} else {
			Err(retired())
		}
	}
	async fn due(tx: &mut Transaction) -> crate::Result<Vec<String>> {
		let (sql, values) = Query::select()
			.column(Alias::new("resource"))
			.from(Alias::new(RetiredSecretName::table_name()))
			.and_where(Expr::cust("sweep_at <= clock_timestamp()"))
			.order_by(Alias::new("sweep_at"), reinhardt::query::Order::Asc)
			.limit(SWEEP_LIMIT)
			.build(PostgresQueryBuilder);
		tx.as_mut()
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(failed)?
			.iter()
			.map(|row| row.get("resource").map_err(failed))
			.collect()
	}
	/// Sets the next sweep of `resource`. A name whose deletion failed comes back
	/// soon, but behind the names that are due already, so that names the Store
	/// keeps refusing do not hold up the others.
	async fn swept(tx: &mut Transaction, resource: &str, deleted: bool) -> crate::Result<()> {
		let pause = if deleted {
			format!("GREATEST(clock_timestamp() - retired_at, {FIRST_SWEEP})")
		} else {
			RETRY_SWEEP.to_owned()
		};
		let (sql, values) = Query::update()
			.table(Alias::new(RetiredSecretName::table_name()))
			.value_expr(
				Alias::new("sweep_at"),
				Expr::cust(format!("clock_timestamp() + {pause}")),
			)
			.and_where(Expr::col("resource").eq(Expr::value(resource)))
			.build(PostgresQueryBuilder);
		tx.as_mut()
			.execute(&sql, convert_values(values))
			.await
			.map_err(failed)?;
		Ok(())
	}
}

/// A Secret Store outside this database whose deleted names stay deleted. It
/// must forward every method of [`Store`] that the inner Store may override.
pub struct RetiringStore {
	inner: Arc<dyn Store>,
	names: RetiredNames,
}
impl RetiringStore {
	pub fn new(pool: Pool, inner: Arc<dyn Store>) -> Self {
		Self {
			inner,
			names: RetiredNames(pool),
		}
	}
}
#[async_trait]
impl Store for RetiringStore {
	fn resource(&self, id: Uuid) -> String {
		self.inner.resource(id)
	}
	async fn create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names.require_live(outside, &self.resource(id)).await?;
		self.inner.create(outside, tenant, id).await
	}
	async fn add_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		self.names.require_live(outside, resource).await?;
		self.inner.add_version(outside, tenant, resource, key).await
	}
	async fn versions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		self.inner.versions(outside, tenant, resource).await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.disable(outside, tenant, version).await
	}
	async fn destroy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.destroy(outside, tenant, version).await
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		self.names.retire(outside, resource).await?;
		self.inner.delete(outside, tenant, resource).await
	}
	async fn sweep_retired(&self, outside: &mut OutsideTx) -> Result<usize> {
		let due = self
			.names
			.0
			.scoped_with(outside, &TenancyScope::NoTenant, RetiredNames::due)
			.await?;
		let mut failures = 0;
		for resource in due {
			// The name selects the secret; an external Store ignores the Tenant.
			let deleted = self.inner.delete(outside, "", &resource).await.is_ok();
			failures += usize::from(!deleted);
			self.names
				.0
				.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
					RetiredNames::swept(tx, &resource, deleted).await
				})
				.await?;
		}
		Ok(failures)
	}
	fn supports_oauth_client_secrets(&self) -> bool {
		self.inner.supports_oauth_client_secrets()
	}
	fn oauth_client_resource(&self, id: Uuid) -> String {
		self.inner.oauth_client_resource(id)
	}
	async fn create_oauth_client(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names
			.require_live(outside, &self.oauth_client_resource(id))
			.await?;
		self.inner.create_oauth_client(outside, tenant, id).await
	}
	fn connection_resource(&self, id: Uuid) -> String {
		self.inner.connection_resource(id)
	}
	async fn create_connection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names
			.require_live(outside, &self.connection_resource(id))
			.await?;
		self.inner.create_connection(outside, tenant, id).await
	}
	async fn add_client_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		binding: ClientBinding,
		secret: &SecretString,
	) -> Result<String> {
		self.names.require_live(outside, resource).await?;
		self.inner
			.add_client_version(outside, tenant, resource, binding, secret)
			.await
	}
	fn plan_resource(&self, id: Uuid) -> String {
		self.inner.plan_resource(id)
	}
	async fn create_plan(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names
			.require_live(outside, &self.plan_resource(id))
			.await?;
		self.inner.create_plan(outside, tenant, id).await
	}
	fn secret_resource(&self, id: Uuid) -> String {
		self.inner.secret_resource(id)
	}
	fn seals_secret_hosts(&self) -> bool {
		self.inner.seals_secret_hosts()
	}
	async fn create_secret(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names
			.require_live(outside, &self.secret_resource(id))
			.await?;
		self.inner.create_secret(outside, tenant, id).await
	}
	async fn add_secret_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		hosts: &[String],
		value: &SecretString,
	) -> Result<String> {
		self.names.require_live(outside, resource).await?;
		self.inner
			.add_secret_version(outside, tenant, resource, hosts, value)
			.await
	}
	fn site_signin_resource(&self, id: Uuid) -> String {
		self.inner.site_signin_resource(id)
	}
	async fn create_site_signin(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.names
			.require_live(outside, &self.site_signin_resource(id))
			.await?;
		self.inner.create_site_signin(outside, tenant, id).await
	}
}

/// The webhook secrets of the same Store, under the same rule.
pub(crate) struct RetiringWebhookSecrets {
	inner: Arc<dyn ManagedWebhookSecrets>,
	names: RetiredNames,
}
impl RetiringWebhookSecrets {
	pub(crate) fn new(pool: Pool, inner: Arc<dyn ManagedWebhookSecrets>) -> Self {
		Self {
			inner,
			names: RetiredNames(pool),
		}
	}
}
#[async_trait]
impl ManagedWebhookSecrets for RetiringWebhookSecrets {
	fn resource(&self, trigger: Uuid) -> String {
		self.inner.resource(trigger)
	}
	async fn add_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		secret: &SecretString,
	) -> Result<String> {
		self.names
			.require_live(outside, &self.resource(trigger))
			.await?;
		self.inner
			.add_version(outside, tenant, trigger, secret)
			.await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()> {
		self.inner.disable(outside, tenant, trigger, version).await
	}
	async fn destroy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()> {
		self.inner.destroy(outside, tenant, trigger, version).await
	}
	async fn retire_older(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		previous: Option<&str>,
	) -> Result<()> {
		self.inner
			.retire_older(outside, tenant, trigger, version, previous)
			.await
	}
	async fn verify(
		&self,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool> {
		self.inner
			.verify(tenant, trigger, version, body, signature)
			.await
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
	) -> Result<()> {
		self.names.retire(outside, &self.resource(trigger)).await?;
		self.inner.delete(outside, tenant, trigger).await
	}
}
