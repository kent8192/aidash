//! Community Secret Store: independent short transactions and pinned AEAD
//! reads (ADR 0170, ADR 0234). Every operation opens and closes its own
//! database transaction via `Pool::scoped` / `Pool::scoped_with` so no
//! transaction ever spans an OIDC or provider HTTP call.
mod crypto;
use super::super::models::secret_store::{RegisteredKey, Resource, Version};
use crate::database::native::Transaction;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Error, OutsideTx, Result,
	provider_access::KeyMaterialReader,
	provider_credentials::{Store, not_empty, retired},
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
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use uuid::Uuid;

#[derive(Clone)]
pub struct PostgresStore {
	pool: crate::database::native::Pool,
	current: String,
	keys: Arc<BTreeMap<String, Key>>,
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

async fn run_scoped<T, E: Send>(
	pool: &crate::database::native::Pool,
	outside: &mut OutsideTx,
	scope: &TenancyScope,
	on_db_error: fn(crate::Error) -> E,
	work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
	let inner_error: Mutex<Option<E>> = Mutex::new(None);
	// Any error makes the scope roll back; the caller gets the exact one kept here.
	let roll_back = |error| {
		*inner_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
		crate::Error::Internal("the scoped work was rolled back".into())
	};
	let result = pool
		.scoped_with(outside, scope, async |tx| match work(tx).await {
			Ok(value) => Ok(value),
			Err(error) => Err(roll_back(error)),
		})
		.await;
	match result {
		Ok(value) => Ok(value),
		Err(error) => {
			if let Some(inner) = inner_error
				.into_inner()
				.unwrap_or_else(PoisonError::into_inner)
			{
				Err(inner)
			} else {
				Err(on_db_error(error))
			}
		}
	}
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
	async fn scoped_with<T>(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T>,
	) -> Result<T> {
		run_scoped(&self.pool, outside, scope, native_db_error, work).await
	}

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

	/// Which of these triggers have a signing secret in this Store.
	pub(crate) async fn issued_webhooks(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		triggers: &[Uuid],
	) -> Result<BTreeSet<Uuid>> {
		let resources: Vec<String> = triggers.iter().copied().map(webhook_resource).collect();
		let held: BTreeSet<String> = Resource::objects()
			.filter(Resource::field_tenant().eq(tenant.to_owned()))
			.filter(Resource::field_resource().is_in(resources))
			.all_with_executor(tx)
			.await
			.map_err(db_error)?
			.into_iter()
			.map(|row| row.resource)
			.collect();
		Ok(triggers
			.iter()
			.copied()
			.filter(|trigger| held.contains(&webhook_resource(*trigger)))
			.collect())
	}

	pub(crate) async fn verify_webhook(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool> {
		let resource = webhook_resource(trigger);
		match self
			.read_pinned(
				outside,
				tenant,
				&resource,
				&format!("{resource}/versions/1"),
			)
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
	async fn create_resource(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: String,
	) -> Result<()> {
		resource_id(&resource)?;
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, outside, &scope, native_db_error, async |tx| {
			Self::insert_resource(tx.as_mut(), tenant, resource).await
		})
		.await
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
			.retired_at(None)
			.finish();
		Resource::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(db_error)?;
		Ok(())
	}
	/// Registers `resource` unless its name is already taken, then locks the
	/// row. A name of another Tenant is refused.
	async fn ensure_resource(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		resource: &str,
	) -> Result<Resource> {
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
		Self::locked_resource(tx, tenant, resource)
			.await?
			.ok_or_else(|| invalid("Secret Store Tenant mismatch"))
	}

	/// Locks the resource's row. The row orders every write and deletion of
	/// the resource, so a check made here holds until the transaction ends.
	async fn locked_resource(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		resource: &str,
	) -> Result<Option<Resource>> {
		// A Duty's secret is written once the Duty itself is locked.
		let keys = vec![crate::database::lock_order::LockKey::Text(
			resource.to_owned(),
		)];
		let behavior = crate::database::lock_order::late_in(
			&mut *tx,
			crate::database::lock_order::LockResource::CredentialStoreResources,
			&keys,
		)
		.await
		.map_err(native_db_error)?;
		let row = crate::database::lock_order::queries::query_optional_model::<Resource>(
			tx,
			crate::database::lock_order::LockResource::CredentialStoreResources,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Resource::table_name()))
				.and_where(Expr::col("resource").eq(Expr::value(resource)))
				.to_owned(),
		)
		.await
		.map_err(native_db_error)?;
		if row.as_ref().is_some_and(|row| row.tenant != tenant) {
			return Err(invalid("Secret Store Tenant mismatch"));
		}
		Ok(row)
	}

	/// Ends the resource for good. The name stays behind, also when nothing
	/// was ever stored under it: a create or a write that was decided before
	/// this deletion and arrives after it must be refused.
	async fn retire_resource(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		resource: &str,
		only_empty: bool,
	) -> Result<()> {
		let mut row = Self::ensure_resource(&mut *tx, tenant, resource).await?;
		if row.retired_at.is_some() {
			return Ok(());
		}
		let versions = Version::objects()
			.filter(Version::field_resource().eq(resource))
			.all_with_executor(&mut *tx)
			.await
			.map_err(db_error)?;
		if only_empty && !versions.is_empty() {
			return Err(not_empty());
		}
		for version in versions {
			delete_version(&mut *tx, resource, version.version).await?;
		}
		row.retired_at = Some(Utc::now());
		Resource::objects()
			.save_with_executor(tx, &row)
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
		let mut row = Self::locked_resource(&mut *tx, tenant, resource)
			.await?
			.ok_or_else(|| invalid("Secret Store resource is missing"))?;
		if row.retired_at.is_some() {
			return Err(retired());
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
		outside: &mut aidash_application::OutsideTx,
		pool: crate::database::native::Pool,
		current: SecretString,
		retired: Vec<SecretString>,
	) -> Result<Self> {
		let store = Self::from_keys(pool, current, retired)?;
		store.verify_registry(outside).await?;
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
			keys: Arc::new(keys),
		})
	}
	/// Offline recovery checks known keys without registering a replacement key.
	pub(crate) async fn for_recovery(
		outside: &mut aidash_application::OutsideTx,
		pool: crate::database::native::Pool,
		current: SecretString,
		retired: Vec<SecretString>,
	) -> Result<Self> {
		let store = Self::from_keys(pool, current, retired)?;
		// The key registry is Deployment-wide.
		store
			.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
				let registered = RegisteredKey::objects()
					.all()
					.all_with_executor(tx.as_mut())
					.await
					.map_err(db_error)?;
				store.verify_configured_keys(&registered)
			})
			.await?;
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
	pub(crate) async fn recovery_inventory(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<RecoveryInventory> {
		self.scoped_with(outside, &recovery(), async |tx| {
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
			Ok(RecoveryInventory { versions, keys })
		})
		.await
	}
	pub(crate) async fn remove_unavailable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		inventory: &RecoveryInventory,
	) -> Result<()> {
		self.scoped_with(outside, &recovery(), async |tx| {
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
			Ok(())
		})
		.await
	}
	async fn verify_registry(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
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
			if !registered.is_empty()
				&& !registered.iter().any(|r| self.keys.contains_key(&r.key_id))
			{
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
			Ok(())
		})
		.await?;

		// Count unavailable key identifiers without loading every encrypted payload.
		// Versions belong to Tenants, so the count reads in a Deployment Scope.
		let unavailable = self
			.scoped_with(
				outside,
				&TenancyScope::Deployment(DeploymentScopeReason::CredentialReconcile),
				async |tx| {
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
					Ok(unavailable)
				},
			)
			.await?;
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
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> std::result::Result<SecretString, ReadFailure> {
		resource_id(resource).map_err(|_| "invalid resource")?;
		let (pinned, n) = version_id(version).map_err(|_| "invalid version")?;
		if pinned != resource {
			return Err("resource mismatch".into());
		}
		let scope = TenancyScope::tenant(tenant).map_err(|_| "invalid resource")?;
		run_scoped(
			&self.pool,
			outside,
			&scope,
			|_| ReadFailure::Unavailable,
			async |tx| {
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
				let value =
					std::str::from_utf8(&plaintext).map_err(|_| "invalid plaintext encoding")?;
				Ok(SecretString::from(value.to_owned()))
			},
		)
		.await
	}

	async fn add_version_scoped(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		key_material: &SecretString,
	) -> Result<String> {
		resource_id(resource)?;
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, outside, &scope, native_db_error, async |tx| {
			self.add_version_in(tx.as_mut(), tenant, resource, key_material)
				.await
		})
		.await
	}

	async fn versions_scoped(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		resource_id(resource)?;
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, outside, &scope, native_db_error, async |tx| {
			let rows = Version::objects()
				.filter(Version::field_resource().eq(resource))
				.order_by(&["version"])
				.all_with_executor(tx.as_mut())
				.await
				.map_err(db_error)?;
			Ok(rows
				.into_iter()
				.map(|v| format!("{resource}/versions/{}", v.version))
				.collect())
		})
		.await
	}

	async fn destroy_scoped(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		let (resource, n) = version_id(version)?;
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, outside, &scope, native_db_error, async |tx| {
			delete_version(tx.as_mut(), resource, n).await
		})
		.await
	}

	async fn delete_scoped(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		only_empty: bool,
	) -> Result<()> {
		resource_id(resource)?;
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, outside, &scope, native_db_error, async |tx| {
			Self::retire_resource(tx.as_mut(), tenant, resource, only_empty).await
		})
		.await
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
fn map_read_failure(failure: ReadFailure) -> Error {
	match failure {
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
	}
}
#[async_trait]
impl KeyMaterialReader for PostgresStore {
	async fn read(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_pinned(outside, tenant, resource, version)
			.await
			.map_err(map_read_failure)
	}
	async fn read_isolated(
		&self,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		let store = self.clone();
		let (tenant, resource, version) =
			(tenant.to_owned(), resource.to_owned(), version.to_owned());
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move { store.read(outside, &tenant, &resource, &version).await })
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value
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
	async fn create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.create_resource(outside, tenant, self.resource(id))
			.await
	}
	async fn create_connection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.create_resource(outside, tenant, self.connection_resource(id))
			.await
	}
	async fn create_plan(&self, outside: &mut OutsideTx, tenant: &str, id: Uuid) -> Result<()> {
		self.create_resource(outside, tenant, self.plan_resource(id))
			.await
	}
	async fn create_oauth_client(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		// A replacement or interrupted write reuses the resource and its
		// version counter. Other namespaces keep their existing create rules.
		let resource = self.oauth_client_resource(id);
		resource_id(&resource)?;
		self.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			let row = Self::ensure_resource(tx.as_mut(), tenant, &resource).await?;
			if row.retired_at.is_some() {
				return Err(retired());
			}
			Ok(())
		})
		.await
	}
	async fn create_secret(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.create_resource(outside, tenant, self.secret_resource(id))
			.await
	}
	async fn create_site_signin(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.create_resource(outside, tenant, self.site_signin_resource(id))
			.await
	}
	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		key_material: &SecretString,
	) -> Result<String> {
		self.add_version_scoped(outside, tenant, resource, key_material)
			.await
	}
	async fn versions(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		self.versions_scoped(outside, tenant, resource).await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		let (resource, n) = version_id(version)?;
		self.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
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
			Ok(())
		})
		.await
	}
	async fn destroy(&self, outside: &mut OutsideTx, tenant: &str, version: &str) -> Result<()> {
		self.destroy_scoped(outside, tenant, version).await
	}
	async fn delete(&self, outside: &mut OutsideTx, tenant: &str, resource: &str) -> Result<()> {
		self.delete_scoped(outside, tenant, resource, false).await
	}
	async fn delete_emptied(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		self.delete_scoped(outside, tenant, resource, true).await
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
