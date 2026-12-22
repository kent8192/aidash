//! Community Secret Store: independent transactions and pinned AEAD reads.
mod crypto;
use super::super::models::secret_store::{RegisteredKey, Resource, Version};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Error, Result, provider_access::KeyMaterialReader, provider_credentials::Store,
};
use async_trait::async_trait;
use chrono::Utc;
use crypto::{ALGORITHM, Key, version_aad};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
use uuid::Uuid;

pub struct PostgresStore {
	pool: crate::database::native::Pool,
	current: String,
	keys: BTreeMap<String, Key>,
}
pub(crate) struct RecoveryInventory {
	pub versions: Vec<(String, i64)>,
	pub keys: Vec<String>,
}
fn native_db_error(error: crate::Error) -> Error {
	tracing::error!(
		reason = "database operation failed",
		"Secret Store operation failed"
	);
	// Only a temporary failure stays typed, so callers wait; the rest stays redacted.
	if error.is_transient_database() {
		error.into()
	} else {
		Error::upstream(
			aidash_application::upstream::Service::SecretStore,
			"use store",
			"Secret Store is unavailable",
		)
	}
}
fn db_error(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	let error: reinhardt::core::exception::Error = error.into();
	native_db_error(crate::Error::from(error))
}

fn invalid(reason: &str) -> Error {
	Error::Invalid(reason.into())
}
/// Recovery reads and removes every Tenant's versions that no configured
/// Master Key can open.
fn recovery() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::SecretStoreRecovery)
}

async fn lock(tx: &mut dyn TransactionExecutor, identity: &str) -> Result<()> {
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisorySecretStore,
		crate::database::lock_order::LockKey::Text(identity.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(identity).into(), Expr::value(157001_i64).into()],
		)],
	)
	.await
	.map_err(native_db_error)
}
async fn delete_version(
	tx: &mut dyn TransactionExecutor,
	resource: &str,
	version: i64,
) -> Result<()> {
	// The pinned Manager primary-key delete binds only one column. Build the
	// composite predicate with the ORM QuerySet, then use the native executor.
	let query = Version::objects()
		.filter(Version::field_resource().eq(resource))
		.filter(Version::field_version().eq(version))
		.delete_query()
		.map_err(db_error)?;
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(db_error)?;
	Ok(())
}
/// Key Material, Plan Tokens, Tenant Secret values and Saved Site Sign-ins share
/// the Store under their own namespaces (ADR 0008, ADR 0051, ADR 0164); each resource is named by its
/// record's version 7 UUID.
fn resource_id(resource: &str) -> Result<()> {
	let id = resource
		.strip_prefix("aidash-store/provider-credentials/")
		.or_else(|| resource.strip_prefix("aidash-store/plan-connections/"))
		.or_else(|| resource.strip_prefix("aidash-store/oauth-connections/"))
		.or_else(|| resource.strip_prefix("aidash-store/tenant-secrets/"))
		.or_else(|| resource.strip_prefix("aidash-store/oauth-clients/"))
		.or_else(|| resource.strip_prefix("aidash-store/site-signins/"))
		.or_else(|| resource.strip_prefix("aidash-store/duty-webhooks/"))
		.and_then(|s| Uuid::parse_str(s).ok())
		.filter(|id| id.get_version_num() == 7);
	if id.is_none() {
		return Err(invalid("invalid Secret Store resource"));
	}
	Ok(())
}
fn version_id(value: &str) -> Result<(&str, i64)> {
	let (resource, number) = value
		.rsplit_once("/versions/")
		.ok_or_else(|| invalid("invalid Secret Store version"))?;
	resource_id(resource)?;
	let n = number
		.parse::<i64>()
		.ok()
		.filter(|n| *n > 0 && n.to_string() == number)
		.ok_or_else(|| invalid("invalid Secret Store version"))?;
	Ok((resource, n))
}
fn webhook_resource(trigger: Uuid) -> String {
	format!("aidash-store/duty-webhooks/{trigger}")
}

impl PostgresStore {
	/// Replace one trigger's secret on the transaction holding the trigger.
	pub(crate) async fn replace_webhook(
		&self,
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		trigger: Uuid,
		secret: &SecretString,
	) -> Result<()> {
		let resource = webhook_resource(trigger);
		Self::delete_webhook(tx, trigger).await?;
		Self::insert_resource(tx, tenant, resource.clone()).await?;
		self.add_version_in(tx, tenant, &resource, secret).await?;
		Ok(())
	}

	pub(crate) async fn delete_webhook(
		tx: &mut dyn TransactionExecutor,
		trigger: Uuid,
	) -> Result<()> {
		Resource::objects()
			.delete_with_executor(tx, webhook_resource(trigger))
			.await
			.map_err(db_error)?;
		Ok(())
	}

	pub(crate) async fn verify_webhook(
		&self,
		tenant: &str,
		trigger: Uuid,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool> {
		let resource = webhook_resource(trigger);
		match self
			.read_pinned(tenant, &resource, &format!("{resource}/versions/1"))
			.await
		{
			Ok(secret) => Ok(aidash_capability::webhook::signature_valid(
				secret.expose_secret(),
				body,
				signature,
			)),
			Err(ReadFailure::Rejected("missing version")) => Ok(false),
			Err(_) => Err(Error::upstream(
				aidash_application::upstream::Service::SecretStore,
				"verify a Duty webhook",
				"Secret Store is unavailable",
			)),
		}
	}
	/// Registers one empty resource of any namespace for `tenant`.
	async fn create_resource(&self, tenant: &str, resource: String) -> Result<()> {
		resource_id(&resource)?;
		let mut tx = self.begin_tenant(tenant).await?;
		Self::insert_resource(tx.as_mut(), tenant, resource).await?;
		tx.commit().await.map_err(db_error)
	}

	async fn insert_resource(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		resource: String,
	) -> Result<()> {
		let row = Resource::build()
			.resource(resource)
			.tenant(tenant.to_owned())
			.next_version(1)
			.created_at(Utc::now())
			.finish();
		Resource::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(db_error)?;
		Ok(())
	}
	async fn add_version_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		resource: &str,
		key_material: &SecretString,
	) -> Result<String> {
		let mut row = crate::database::lock_order::queries::query_optional_model::<Resource>(
			tx,
			crate::database::lock_order::LockResource::CredentialStoreResources,
			vec![crate::database::lock_order::LockKey::Text(
				resource.to_owned(),
			)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Resource::table_name()))
				.and_where(Expr::col("resource").eq(Expr::value(resource)))
				.to_owned(),
		)
		.await
		.map_err(native_db_error)?
		.ok_or_else(|| invalid("Secret Store resource is missing"))?;
		if row.tenant != tenant {
			return Err(invalid("Secret Store Tenant mismatch"));
		}
		let n = row.next_version;
		row.next_version = n
			.checked_add(1)
			.ok_or_else(|| invalid("Secret Store version counter exhausted"))?;
		Resource::objects()
			.save_with_executor(tx, &row)
			.await
			.map_err(db_error)?;
		let (nonce, ciphertext) = self.keys[&self.current]
			.seal(
				key_material.expose_secret().as_bytes(),
				&version_aad(tenant, resource, n),
			)
			.map_err(|_| invalid("Secret Store encryption failed"))?;
		let row = Version::build()
			.resource(resource.to_owned())
			.version(n)
			.tenant(tenant.to_owned())
			.key_id(self.current.clone())
			.algorithm(ALGORITHM)
			.nonce(nonce)
			.ciphertext(ciphertext)
			.state("enabled")
			.created_at(Utc::now())
			.disabled_at(None)
			.finish();
		Version::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(db_error)?;
		Ok(format!("{resource}/versions/{n}"))
	}
	pub async fn new(
		pool: crate::database::native::Pool,
		current: SecretString,
		retired: Vec<SecretString>,
	) -> Result<Self> {
		let store = Self::from_keys(pool, current, retired)?;
		store.verify_registry().await?;
		Ok(store)
	}
	fn from_keys(
		pool: crate::database::native::Pool,
		current: SecretString,
		retired: Vec<SecretString>,
	) -> Result<Self> {
		let key = Key::parse(&current).map_err(|e| invalid(&e.to_string()))?;
		let current = key.id.clone();
		let mut keys = BTreeMap::from([(current.clone(), key)]);
		for value in retired {
			let key = Key::parse(&value).map_err(|e| invalid(&e.to_string()))?;
			keys.insert(key.id.clone(), key);
		}
		Ok(Self {
			pool,
			current,
			keys,
		})
	}
	/// Offline recovery checks known keys without registering a replacement key.
	pub(crate) async fn for_recovery(
		pool: crate::database::native::Pool,
		current: SecretString,
		retired: Vec<SecretString>,
	) -> Result<Self> {
		let store = Self::from_keys(pool, current, retired)?;
		// The key registry is Deployment-wide.
		let mut tx = store.begin(&TenancyScope::NoTenant).await?;
		let registered = RegisteredKey::objects()
			.all()
			.all_with_executor(tx.as_mut())
			.await
			.map_err(db_error)?;
		store.verify_configured_keys(&registered)?;
		tx.commit().await.map_err(db_error)?;
		Ok(store)
	}
	fn verify_configured_keys(&self, registered: &[RegisteredKey]) -> Result<()> {
		for row in registered {
			if let Some(key) = self.keys.get(&row.key_id) {
				key.verify(&row.check_nonce, &row.check_ciphertext)
					.map_err(|_| invalid("Secret Store Master Key check failed"))?;
			}
		}
		Ok(())
	}
	pub(crate) async fn recovery_inventory(&self) -> Result<RecoveryInventory> {
		let mut tx = self.begin(&recovery()).await?;
		// Recovery inspects references only, never encrypted version payloads.
		let (sql, values) = Query::select()
			.columns(["resource", "version", "key_id"].map(Alias::new))
			.from(Alias::new("credential_store_versions"))
			.build(PostgresQueryBuilder);
		let mut versions = Vec::new();
		for row in tx
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(db_error)?
		{
			let key_id: String = row.get("key_id").map_err(db_error)?;
			if !self.keys.contains_key(&key_id) {
				let resource: String = row.get("resource").map_err(db_error)?;
				// Each namespace has its own lifecycle adapter: Provider Credentials
				// are revoked, Plan Connections ask for reconnection and a Tenant
				// Secret fails with `secret_unavailable` until its value is replaced.
				resource_id(&resource)?;
				versions.push((resource, row.get("version").map_err(db_error)?));
			}
		}
		let (sql, values) = Query::select()
			.column(Alias::new("key_id"))
			.from(Alias::new("credential_store_keys"))
			.build(PostgresQueryBuilder);
		let mut keys = Vec::new();
		for row in tx
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(db_error)?
		{
			let key_id: String = row.get("key_id").map_err(db_error)?;
			if !self.keys.contains_key(&key_id) {
				keys.push(key_id);
			}
		}
		tx.commit().await.map_err(db_error)?;
		Ok(RecoveryInventory { versions, keys })
	}
	pub(crate) async fn remove_unavailable(&self, inventory: &RecoveryInventory) -> Result<()> {
		let mut tx = self.begin(&recovery()).await?;
		let mut versions = inventory.versions.clone();
		versions.sort();
		versions.dedup();
		for (resource, version) in &versions {
			let row = crate::database::lock_order::queries::query_optional_model::<Version>(
				tx.as_mut(),
				crate::database::lock_order::LockResource::CredentialStoreVersions,
				vec![crate::database::lock_order::LockKey::Text(format!(
					"{resource}@{version}"
				))],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Version::table_name()))
					.and_where(Expr::col("resource").eq(Expr::value(resource.as_str())))
					.and_where(Expr::col("version").eq(Expr::value(*version)))
					.to_owned(),
			)
			.await
			.map_err(native_db_error)?;
			if let Some(row) = row
				&& !self.keys.contains_key(&row.key_id)
			{
				delete_version(tx.as_mut(), resource, *version).await?;
			}
		}
		for key_id in &inventory.keys {
			if !self.keys.contains_key(key_id) {
				RegisteredKey::objects()
					.delete_with_executor(tx.as_mut(), key_id.clone())
					.await
					.map_err(db_error)?;
			}
		}
		tx.commit().await.map_err(db_error)
	}
	async fn begin(&self, scope: &TenancyScope) -> Result<Box<dyn TransactionExecutor>> {
		self.pool
			.begin(scope)
			.await?
			.into_executor()
			.await
			.map_err(native_db_error)
	}
	/// Key Material of one Tenant.
	async fn begin_tenant(&self, tenant: &str) -> Result<Box<dyn TransactionExecutor>> {
		self.begin(&TenancyScope::tenant(tenant)?).await
	}
	async fn verify_registry(&self) -> Result<()> {
		let mut tx = self.begin(&TenancyScope::NoTenant).await?;
		// Serialize the empty-registry decision as well as concurrent first boot/rotation.
		lock(
			tx.as_mut(),
			"aidash-provider-credential-store/key-registry/v1",
		)
		.await?;
		let registered = RegisteredKey::objects()
			.all()
			.all_with_executor(tx.as_mut())
			.await
			.map_err(db_error)?;
		if !registered.is_empty() && !registered.iter().any(|r| self.keys.contains_key(&r.key_id)) {
			return Err(invalid(
				"Secret Store Master Key does not match any registered key identifier; stop server and worker and use manage secret-store-recovery with the node settings",
			));
		}
		self.verify_configured_keys(&registered)?;
		let key = &self.keys[&self.current];
		let (nonce, ciphertext) = key
			.check()
			.map_err(|_| invalid("Secret Store key check encryption failed"))?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("credential_store_keys"))
			.columns([
				Alias::new("key_id"),
				Alias::new("check_nonce"),
				Alias::new("check_ciphertext"),
				Alias::new("created_at"),
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(key.id.clone()))
					.expr(Expr::value(nonce))
					.expr(Expr::value(ciphertext))
					.expr(Expr::value(Utc::now()))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("key_id"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values))
			.await
			.map_err(db_error)?;
		let stored = RegisteredKey::objects()
			.filter(RegisteredKey::field_key_id().eq(&self.current))
			.all_with_executor(tx.as_mut())
			.await
			.map_err(db_error)?;
		let stored = stored
			.first()
			.ok_or_else(|| invalid("Secret Store key registration failed"))?;
		key.verify(&stored.check_nonce, &stored.check_ciphertext)
			.map_err(|_| invalid("Secret Store Master Key check failed"))?;
		tx.commit().await.map_err(db_error)?;

		// Count unavailable key identifiers without loading every encrypted payload.
		// Versions belong to Tenants, so the count reads in a Deployment Scope.
		let mut tx = self
			.begin(&TenancyScope::Deployment(
				DeploymentScopeReason::CredentialReconcile,
			))
			.await?;
		let (sql, values) = Query::select()
			.column(Alias::new("key_id"))
			.expr_as(
				reinhardt::query::Func::count(Expr::col(Alias::new("resource")).into()),
				Alias::new("count"),
			)
			.from(Alias::new("credential_store_versions"))
			.group_by_col(Alias::new("key_id"))
			.build(PostgresQueryBuilder);
		let rows = tx
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(db_error)?;
		let mut unavailable = BTreeMap::<String, i64>::new();
		for row in rows {
			let key_id = row.get::<String>("key_id").map_err(db_error)?;
			if !self.keys.contains_key(&key_id) {
				unavailable.insert(key_id, row.get::<i64>("count").map_err(db_error)?);
			}
		}
		tx.commit().await.map_err(db_error)?;
		for (key_id, count) in unavailable {
			tracing::warn!(
				key_id,
				count,
				"Secret Store versions use an unconfigured Master Key"
			);
		}
		Ok(())
	}
	async fn read_pinned(
		&self,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> std::result::Result<SecretString, ReadFailure> {
		resource_id(resource).map_err(|_| "invalid resource")?;
		let (pinned, n) = version_id(version).map_err(|_| "invalid version")?;
		if pinned != resource {
			return Err("resource mismatch".into());
		}
		let mut tx = self
			.begin_tenant(tenant)
			.await
			.map_err(|_| ReadFailure::Unavailable)?;
		let rows = Version::objects()
			.filter(Version::field_resource().eq(resource))
			.filter(Version::field_version().eq(n))
			.all_with_executor(tx.as_mut())
			.await
			.map_err(|_| ReadFailure::Unavailable)?;
		let row = rows.first().ok_or("missing version")?;
		if row.tenant != tenant {
			return Err("Tenant mismatch".into());
		}
		if row.state != "enabled" {
			return Err("disabled version".into());
		}
		if row.algorithm != ALGORITHM {
			return Err("unsupported algorithm".into());
		}
		let key = self.keys.get(&row.key_id).ok_or("unknown key identifier")?;
		let plaintext = key
			.open(
				&row.nonce,
				&row.ciphertext,
				&version_aad(tenant, resource, n),
			)
			.map_err(|_| "decryption failure")?;
		let value = std::str::from_utf8(&plaintext).map_err(|_| "invalid plaintext encoding")?;
		let secret = SecretString::from(value.to_owned());
		tx.commit().await.map_err(|_| ReadFailure::Unavailable)?;
		Ok(secret)
	}
}
/// Transient database failures stay retryable; rejected pins are permanent.
enum ReadFailure {
	Unavailable,
	Rejected(&'static str),
}
impl From<&'static str> for ReadFailure {
	fn from(reason: &'static str) -> Self {
		Self::Rejected(reason)
	}
}
#[async_trait]
impl KeyMaterialReader for PostgresStore {
	async fn read(&self, tenant: &str, resource: &str, version: &str) -> Result<SecretString> {
		self.read_pinned(tenant, resource, version)
			.await
			.map_err(|failure| match failure {
				ReadFailure::Unavailable => {
					tracing::warn!(
						reason = "database unavailable",
						"Secret Store cannot read the pinned version"
					);
					Error::upstream(
						aidash_application::upstream::Service::SecretStore,
						"use store",
						"Secret Store is unavailable",
					)
				}
				ReadFailure::Rejected(reason) => {
					tracing::warn!(reason, "Secret Store cannot read the pinned version");
					invalid("Secret Store cannot read the pinned version")
				}
			})
	}
}
#[async_trait]
impl Store for PostgresStore {
	fn supports_oauth_client_secrets(&self) -> bool {
		true
	}
	fn resource(&self, id: Uuid) -> String {
		format!("aidash-store/provider-credentials/{id}")
	}
	async fn create(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(tenant, self.resource(id)).await
	}
	async fn create_connection(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(tenant, self.connection_resource(id))
			.await
	}
	async fn create_plan(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(tenant, self.plan_resource(id)).await
	}
	async fn create_oauth_client(&self, tenant: &str, id: Uuid) -> Result<()> {
		// A replacement or interrupted write reuses the resource and its
		// version counter. Other namespaces keep their existing create rules.
		let resource = self.oauth_client_resource(id);
		resource_id(&resource)?;
		let mut tx = self.begin_tenant(tenant).await?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("credential_store_resources"))
			.columns(["resource", "tenant", "next_version", "created_at"])
			.from_subquery(
				Query::select()
					.expr(Expr::value(resource))
					.expr(Expr::value(tenant))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(Utc::now()))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("resource"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values))
			.await
			.map_err(db_error)?;
		tx.commit().await.map_err(db_error)
	}
	async fn create_secret(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(tenant, self.secret_resource(id)).await
	}
	async fn create_site_signin(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(tenant, self.site_signin_resource(id))
			.await
	}
	async fn add_version(
		&self,
		tenant: &str,
		resource: &str,
		key_material: &SecretString,
	) -> Result<String> {
		resource_id(resource)?;
		let mut tx = self.begin_tenant(tenant).await?;
		let version = self
			.add_version_in(tx.as_mut(), tenant, resource, key_material)
			.await?;
		tx.commit().await.map_err(db_error)?;
		Ok(version)
	}
	async fn versions(&self, tenant: &str, resource: &str) -> Result<Vec<String>> {
		resource_id(resource)?;
		let mut tx = self.begin_tenant(tenant).await?;
		let rows = Version::objects()
			.filter(Version::field_resource().eq(resource))
			.order_by(&["version"])
			.all_with_executor(tx.as_mut())
			.await
			.map_err(db_error)?;
		tx.commit().await.map_err(db_error)?;
		Ok(rows
			.into_iter()
			.map(|v| format!("{resource}/versions/{}", v.version))
			.collect())
	}
	async fn disable(&self, tenant: &str, version: &str) -> Result<()> {
		let (resource, n) = version_id(version)?;
		let mut tx = self.begin_tenant(tenant).await?;
		if let Some(mut row) =
			crate::database::lock_order::queries::query_optional_model::<Version>(
				tx.as_mut(),
				crate::database::lock_order::LockResource::CredentialStoreVersions,
				vec![crate::database::lock_order::LockKey::Text(format!(
					"{resource}@{n}"
				))],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Version::table_name()))
					.and_where(Expr::col("resource").eq(Expr::value(resource)))
					.and_where(Expr::col("version").eq(Expr::value(n)))
					.to_owned(),
			)
			.await
			.map_err(native_db_error)?
			&& row.state != "disabled"
		{
			row.state = "disabled".into();
			row.disabled_at = Some(Utc::now());
			Version::objects()
				.save_with_executor(tx.as_mut(), &row)
				.await
				.map_err(db_error)?;
		}
		tx.commit().await.map_err(db_error)
	}
	async fn destroy(&self, tenant: &str, version: &str) -> Result<()> {
		let (resource, n) = version_id(version)?;
		let mut tx = self.begin_tenant(tenant).await?;
		delete_version(tx.as_mut(), resource, n).await?;
		tx.commit().await.map_err(db_error)
	}
	async fn delete(&self, tenant: &str, resource: &str) -> Result<()> {
		resource_id(resource)?;
		let mut tx = self.begin_tenant(tenant).await?;
		Resource::objects()
			.delete_with_executor(tx.as_mut(), resource.to_owned())
			.await
			.map_err(db_error)?;
		tx.commit().await.map_err(db_error)
	}
}

#[cfg(test)]
mod database_failure_tests {
	use super::*;

	#[test]
	fn temporary_database_errors_remain_typed_and_non_database_errors_stay_redacted() {
		let timeout = reinhardt::core::exception::DatabaseError::new(
			reinhardt::core::exception::DatabaseErrorKind::Timeout,
			"database timed out",
		);
		assert!(matches!(db_error(timeout), Error::TemporaryDatabase(_)));
		let other = native_db_error(crate::Error::Invalid("sensitive detail".into()));
		assert!(
			matches!(other, Error::Upstream(failure) if failure.to_string() == "Secret Store is unavailable")
		);
	}
}
