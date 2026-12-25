//! OAuth persistence (ADR 0100, ADR 0234). Every repository call runs in a
//! short `Pool::scoped_with` transaction. Cross-worker token refresh
//! serialization uses durable rows in `oauth_connection_refresh_claims` with a
//! monotonic fencing generation, owner token, database-clock lease expiry,
//! dispatch phase, and intent version; no transaction or advisory lock ever
//! spans OAuth HTTP, broker, or Secret Store I/O.
use super::super::{
	models::{
		database_time,
		oauth_connections::{
			OAuthAuthorization, OAuthConnection as Record,
			OAuthConnectionRefreshClaim as ClaimRecord, OAuthDynamicClient,
		},
	},
	services::secret_authority::Authority,
};
use aidash_application::{
	Error, Result,
	oauth_connections::{ClaimOutcome, DynamicClient, Owner, RefreshClaim, Repository},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::oauth_connections::{ConnectionState, OAuthConnection};
use async_trait::async_trait;
use chrono::Duration;
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{FieldAssignment, Model, execution::convert_values},
	},
	query::{
		Alias, ColumnRef, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SimpleExpr,
	},
};
use uuid::Uuid;

const CLAIM_IDLE: &str = "idle";
const CLAIM_CLAIMED: &str = "claimed";
const CLAIM_DISPATCHED: &str = "dispatched";
const CLAIM_UNCERTAIN: &str = "uncertain";
/// The connection's secrets are being destroyed. It lasts until the row, and
/// this claim with it, is deleted.
const CLAIM_DISCONNECTING: &str = "disconnecting";

/// Service subjects, remote Runs and calls without a durable Run grant have no person owner.
pub async fn owner_of_run(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &aidash_domain::Run,
) -> Result<Option<Owner>> {
	if !run.is_local(store.deployment.as_str()) {
		return Ok(None);
	}
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	let grants = super::execution::Grants { store };
	let Some(grant) = grants.grant(outside, run.id).await? else {
		return Ok(None);
	};
	let snapshot = crate::apps::identity::services::core::Authorization {
		pool: store.pool.clone(),
	}
	.snapshot(outside, &grant.tenant)
	.await?;
	if !super::approval_preferences::is_person(&snapshot.bundle, &grant.root_subject) {
		return Ok(None);
	}
	Ok(Some(Owner {
		tenant: grant.tenant,
		subject: grant.root_subject,
	}))
}

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
	pub execution: crate::database::native::Pool,
}
/// [`NativeRepository`] for one person's change: each record commits only if
/// that person may still make the change (ADR 0234). A deletion is decided
/// where it closes the connection. Destroying the closed grant only finishes
/// it, so that is not decided again.
pub(crate) struct AuthorizedRepository {
	pub native: NativeRepository,
	pub authority: Authority,
}
fn contract(r: Record) -> Result<OAuthConnection> {
	Ok(serde_json::from_value(serde_json::to_value(r)?)?)
}
fn validate_owner(owner: &Owner) -> Result<TenancyScope> {
	if owner.subject.is_empty() || owner.subject.len() > 256 {
		return Err(Error::Invalid("invalid OAuth Connection owner".into()));
	}
	Ok(TenancyScope::tenant(&owner.tenant)?)
}
/// What an advisory lock of this module orders.
#[derive(Clone, Copy)]
enum Ordered {
	/// The connections of one person.
	Connections,
	/// The authorizations that wait for their callback.
	PendingAuthorizations,
	/// The registrations of one server and redirect.
	Registrations,
}
async fn lock(tx: &mut dyn TransactionExecutor, key: String, ordered: Ordered) -> Result<()> {
	use crate::database::lock_order::LockResource;
	let (resource, namespace) = match ordered {
		Ordered::Connections => (LockResource::AdvisoryOauthConnection, 554_001_i64),
		Ordered::PendingAuthorizations => (LockResource::AdvisoryOauthClient, 554_002),
		Ordered::Registrations => (LockResource::AdvisoryOauthDynamic, 554_003),
	};
	crate::database::lock_order::advisory_xact(
		tx,
		resource,
		crate::database::lock_order::LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(key).into(), Expr::value(namespace).into()],
		)],
	)
	.await
	.map_err(Into::into)
}
/// Orders the registrations of one server and redirect for the rest of `tx`.
async fn lock_registrations(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	issuer: &str,
	redirect_uri: &str,
) -> Result<()> {
	let key = serde_json::json!([tenant, issuer, redirect_uri]).to_string();
	lock(tx, key, Ordered::Registrations).await
}
async fn run_scoped<T: Send + 'static>(
	pool: &crate::database::native::Pool,
	scope: TenancyScope,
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
async fn list_in(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
) -> crate::Result<Vec<OAuthConnection>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(owner.tenant.as_str()))
		.filter(Record::field_subject().eq(owner.subject.as_str()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	rows.into_iter()
		.map(|r| contract(r).map_err(crate::Error::from))
		.collect()
}
async fn cancel_attempts_in(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
	resource: Option<&str>,
) -> crate::Result<()> {
	let mut query = Query::delete();
	query
		.from_table(Alias::new("oauth_authorizations"))
		.and_where(Expr::col("tenant").eq(Expr::value(owner.tenant.clone())))
		.and_where(Expr::col("subject").eq(Expr::value(owner.subject.clone())));
	if let Some(resource) = resource {
		query.and_where(Expr::col("resource").eq(Expr::value(resource)));
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}
async fn lock_connection(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
	id: Uuid,
) -> crate::Result<Option<Record>> {
	crate::database::lock_order::queries::query_optional_model::<Record>(
		tx,
		crate::database::lock_order::LockResource::OauthConnections,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Record::table_name())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(owner.tenant.as_str())))
			.and_where(Expr::col("subject").eq(Expr::value(owner.subject.as_str())))
			.to_owned(),
	)
	.await
}
async fn save_refresh_fields(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
	row: &OAuthConnection,
) -> crate::Result<()> {
	let record: Record = serde_json::from_value(serde_json::to_value(row)?)?;
	let fields: [FieldAssignment; 6] = [
		(Record::field_pinned_version(), record.pinned_version).into(),
		(Record::field_scopes(), record.scopes).into(),
		(Record::field_access_expires_at(), record.access_expires_at).into(),
		(Record::field_state(), record.state).into(),
		(Record::field_updated_at(), record.updated_at).into(),
		(Record::field_revision(), record.revision).into(),
	];
	let update = Record::objects()
		.filter(Record::field_id().eq(row.id))
		.filter(Record::field_tenant().eq(owner.tenant.as_str()))
		.filter(Record::field_subject().eq(owner.subject.as_str()))
		.update_fields_query(fields)
		.map_err(reinhardt::core::exception::Error::from)?;
	let result = tx
		.execute_generated(update.build(PostgresQueryBuilder), None)
		.await?;
	if result.rows_affected != 1 {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(())
}
async fn ensure_claim_for_update(
	tx: &mut dyn TransactionExecutor,
	row: &Record,
	now: chrono::DateTime<chrono::Utc>,
) -> crate::Result<ClaimRecord> {
	let (sql, values) = Query::insert()
		.into_table("oauth_connection_refresh_claims")
		.columns([
			"oauth_connection_id",
			"tenant",
			"subject",
			"state",
			"generation",
			"updated_at",
		])
		.values_panic::<_, reinhardt::query::Value>([
			row.id.into(),
			row.tenant.clone().into(),
			row.subject.clone().into(),
			CLAIM_IDLE.into(),
			1_i64.into(),
			now.into(),
		])
		.on_conflict(
			reinhardt::query::OnConflict::column("oauth_connection_id")
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let claim = crate::database::lock_order::queries::query_optional_model::<ClaimRecord>(
		tx,
		crate::database::lock_order::LockResource::OauthConnectionRefreshClaims,
		vec![crate::database::lock_order::LockKey::Uuid(row.id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("oauth_connection_refresh_claims")
			.and_where(Expr::col("oauth_connection_id").eq(Expr::value(row.id)))
			.to_owned(),
	)
	.await?
	.ok_or_else(|| crate::Error::Internal("OAuth refresh claim row missing".into()))?;
	Ok(claim)
}
async fn lock_claim_row(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
	connection_id: Uuid,
) -> crate::Result<Option<ClaimRecord>> {
	crate::database::lock_order::queries::query_optional_model::<ClaimRecord>(
		tx,
		crate::database::lock_order::LockResource::OauthConnectionRefreshClaims,
		vec![crate::database::lock_order::LockKey::Uuid(connection_id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("oauth_connection_refresh_claims")
			.and_where(Expr::col("oauth_connection_id").eq(Expr::value(connection_id)))
			.and_where(Expr::col("tenant").eq(Expr::value(owner.tenant.as_str())))
			.and_where(Expr::col("subject").eq(Expr::value(owner.subject.as_str())))
			.to_owned(),
	)
	.await
}
fn next_generation(current: i64) -> crate::Result<i64> {
	current
		.checked_add(1)
		.ok_or_else(|| crate::Error::Conflict("OAuth refresh claim generation overflow".into()))
}

impl NativeRepository {
	async fn find_or_insert_pending_with(
		&self,
		owner: &Owner,
		resource: &str,
		candidate: &OAuthConnection,
		authority: Option<Authority>,
	) -> Result<(OAuthConnection, bool)> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let resource = resource.to_owned();
		let candidate = candidate.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: AuthorizationBundles (140) -> AdvisoryOauthConnection (430) ->
				// DashboardIdentities (510) -> OauthConnections (730).
				if authority.is_some() {
					crate::authorization::Authorization::hold(tx, &owner.tenant).await?;
				}
				lock(
					tx.as_mut(),
					serde_json::json!([owner.tenant, owner.subject]).to_string(),
					Ordered::Connections,
				)
				.await
				.map_err(crate::Error::from)?;
				if let Some(existing) = list_in(tx.as_mut(), &owner)
					.await?
					.into_iter()
					.find(|r| r.resource == resource)
				{
					return Ok((existing, false));
				}
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				let record: Record = serde_json::from_value(serde_json::to_value(&candidate)?)?;
				Record::objects()
					.insert_with_executor(tx.as_mut(), &record)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok((candidate, true))
			})
		})
		.await
	}
	async fn save_if_revision_with(
		&self,
		owner: &Owner,
		expected_revision: i64,
		row: &OAuthConnection,
		authority: Option<Authority>,
	) -> Result<()> {
		if row.tenant != owner.tenant || row.subject != owner.subject {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let row = row.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: DashboardIdentities (510) -> OauthConnections (730).
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				let Some(existing) = lock_connection(tx.as_mut(), &owner, row.id).await? else {
					return Err(crate::Error::Conflict(
						"connection changed while updating".into(),
					));
				};
				if existing.revision != expected_revision {
					return Err(crate::Error::Conflict(
						"connection changed while updating".into(),
					));
				}
				if lock_claim_row(tx.as_mut(), &owner, row.id)
					.await?
					.is_some_and(|claim| claim.state == CLAIM_DISCONNECTING)
				{
					return Err(crate::Error::Conflict(
						"connection is being disconnected".into(),
					));
				}
				let record: Record = serde_json::from_value(serde_json::to_value(&row)?)?;
				Record::objects()
					.save_with_executor(tx.as_mut(), &record)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn expire_access_with(
		&self,
		owner: &Owner,
		id: Uuid,
		expected_revision: i64,
		authority: Option<Authority>,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: DashboardIdentities (510) -> OauthConnections (730) ->
				// OauthConnectionRefreshClaims (735).
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				let existing = lock_connection(tx.as_mut(), &owner, id)
					.await?
					.filter(|existing| existing.revision == expected_revision)
					.ok_or_else(|| {
						crate::Error::Conflict("connection changed while updating".into())
					})?;
				let mut row = contract(existing).map_err(crate::Error::from)?;
				// A refresh starts only on an expiring token. One that is claimed
				// but not sent yet checks the revision before it is sent.
				let refreshing =
					lock_claim_row(tx.as_mut(), &owner, id)
						.await?
						.is_some_and(|claim| {
							[CLAIM_DISPATCHED, CLAIM_UNCERTAIN].contains(&claim.state.as_str())
						});
				if refreshing || !aidash_application::oauth_connections::fresh(&row) {
					return Ok(());
				}
				let now = database_time(tx.as_mut()).await?;
				row.access_expires_at = Some(now);
				row.updated_at = now;
				row.revision += 1;
				save_refresh_fields(tx.as_mut(), &owner, &row).await
			})
		})
		.await
	}
	async fn mark_disconnected_and_cancel_with(
		&self,
		owner: &Owner,
		id: Uuid,
		authority: Option<Authority>,
	) -> Result<OAuthConnection> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: DashboardIdentities (510) -> OauthConnections (730).
				if let Some(authority) = &authority {
					authority.require(tx).await?;
				}
				let Some(existing) = lock_connection(tx.as_mut(), &owner, id).await? else {
					return Err(crate::Error::NotFound("OAuth Connection".into()));
				};
				let now = database_time(tx.as_mut()).await?;
				let mut claim = ensure_claim_for_update(tx.as_mut(), &existing, now).await?;
				let mut row = contract(existing).map_err(crate::Error::from)?;
				cancel_attempts_in(tx.as_mut(), &owner, Some(&row.resource)).await?;
				if claim.state == CLAIM_DISCONNECTING {
					return Ok(row);
				}
				// Fences out a refresh that is under way, whatever it answers.
				claim.state = CLAIM_DISCONNECTING.to_owned();
				claim.generation = next_generation(claim.generation)?;
				claim.owner_token = None;
				claim.lease_until = None;
				claim.base_revision = None;
				claim.intent_version = None;
				claim.updated_at = now;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &claim)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				row.state = ConnectionState::NeedsReconnection;
				row.updated_at = now;
				row.revision += 1;
				let record: Record = serde_json::from_value(serde_json::to_value(&row)?)?;
				Record::objects()
					.save_with_executor(tx.as_mut(), &record)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(row)
			})
		})
		.await
	}
	/// Reads one registration, on request after every earlier one has ended.
	async fn find_client(
		&self,
		tenant: &str,
		issuer: &str,
		redirect_uri: &str,
		settled: bool,
	) -> Result<Option<DynamicClient>> {
		let tenant = tenant.to_owned();
		let issuer = issuer.to_owned();
		let redirect_uri = redirect_uri.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				if settled {
					lock_registrations(tx.as_mut(), &tenant, &issuer, &redirect_uri)
						.await
						.map_err(crate::Error::from)?;
				}
				OAuthDynamicClient::objects()
					.filter(OAuthDynamicClient::field_tenant().eq(tenant.as_str()))
					.filter(OAuthDynamicClient::field_issuer().eq(issuer.as_str()))
					.filter(OAuthDynamicClient::field_redirect_uri().eq(redirect_uri.as_str()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)
					.map(|mut rows| rows.pop().map(dynamic))
			})
		})
		.await
	}
	async fn cache(
		&self,
		c: &DynamicClient,
		authority: Option<Authority>,
	) -> Result<DynamicClient> {
		let c = c.clone();
		let scope = TenancyScope::tenant(&c.tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Lock order: AuthorizationBundles (140) -> AdvisoryOauthDynamic (440) ->
				// DashboardIdentities (510) -> OauthDynamicClients (710).
				if authority.is_some() {
					crate::authorization::Authorization::hold(tx, &c.tenant).await?;
				}
				lock_registrations(tx.as_mut(), &c.tenant, &c.issuer, &c.redirect_uri)
					.await
					.map_err(crate::Error::from)?;
				let existing = OAuthDynamicClient::objects()
					.filter(OAuthDynamicClient::field_tenant().eq(c.tenant.as_str()))
					.filter(OAuthDynamicClient::field_issuer().eq(c.issuer.as_str()))
					.filter(OAuthDynamicClient::field_redirect_uri().eq(c.redirect_uri.as_str()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?
					.pop();
				if let Some(r) = existing {
					Ok(dynamic(r))
				} else {
					if let Some(authority) = &authority {
						authority.require(tx).await?;
					}
					let record = OAuthDynamicClient::build()
						.id(c.id)
						.tenant(c.tenant.clone())
						.issuer(c.issuer.clone())
						.redirect_uri(c.redirect_uri.clone())
						.client_id(c.client_id.clone())
						.secret_resource(c.secret_resource.clone())
						.pinned_version(c.pinned_version.clone())
						.finish();
					OAuthDynamicClient::objects()
						.insert_with_executor(&mut **tx, &record)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					Ok(c)
				}
			})
		})
		.await
	}
}

#[async_trait]
impl Repository for AuthorizedRepository {
	async fn list(&self, owner: &Owner) -> Result<Vec<OAuthConnection>> {
		self.native.list(owner).await
	}
	async fn find_or_insert_pending(
		&self,
		owner: &Owner,
		resource: &str,
		candidate: &OAuthConnection,
	) -> Result<(OAuthConnection, bool)> {
		self.native
			.find_or_insert_pending_with(owner, resource, candidate, Some(self.authority.clone()))
			.await
	}
	async fn save_if_revision(
		&self,
		owner: &Owner,
		expected_revision: i64,
		row: &OAuthConnection,
	) -> Result<()> {
		self.native
			.save_if_revision_with(owner, expected_revision, row, Some(self.authority.clone()))
			.await
	}
	async fn expire_access(&self, owner: &Owner, id: Uuid, expected_revision: i64) -> Result<()> {
		self.native
			.expire_access_with(owner, id, expected_revision, Some(self.authority.clone()))
			.await
	}
	async fn mark_disconnected_and_cancel(
		&self,
		owner: &Owner,
		id: Uuid,
	) -> Result<OAuthConnection> {
		self.native
			.mark_disconnected_and_cancel_with(owner, id, Some(self.authority.clone()))
			.await
	}
	async fn is_disconnecting(&self, owner: &Owner, id: Uuid) -> Result<bool> {
		self.native.is_disconnecting(owner, id).await
	}
	async fn delete_if_revision(
		&self,
		owner: &Owner,
		id: Uuid,
		expected_revision: i64,
	) -> Result<()> {
		self.native
			.delete_if_revision(owner, id, expected_revision)
			.await
	}
	async fn cancel_attempts_and_list(&self, owner: &Owner) -> Result<Vec<OAuthConnection>> {
		self.native.cancel_attempts_and_list(owner).await
	}
	async fn acquire_refresh_claim(
		&self,
		owner: &Owner,
		connection_id: Uuid,
		expected_revision: i64,
		lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		self.native
			.acquire_refresh_claim(owner, connection_id, expected_revision, lease_seconds)
			.await
	}
	async fn mark_refresh_dispatched(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		self.native
			.mark_refresh_dispatched(owner, claim, intent_version)
			.await
	}
	async fn commit_refresh_fenced(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		row: &OAuthConnection,
	) -> Result<()> {
		self.native
			.commit_refresh_fenced(owner, claim, intent_version, row)
			.await
	}
	async fn release_refresh_claim(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<&str>,
	) -> Result<()> {
		self.native
			.release_refresh_claim(owner, claim, intent_version)
			.await
	}
	async fn mark_refresh_uncertain(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		self.native
			.mark_refresh_uncertain(owner, claim, intent_version)
			.await
	}
	async fn resolve_uncertain_refresh(
		&self,
		owner: &Owner,
		connection_id: Uuid,
		expected_generation: i64,
		updated: Option<&OAuthConnection>,
	) -> Result<()> {
		self.native
			.resolve_uncertain_refresh(owner, connection_id, expected_generation, updated)
			.await
	}
	async fn owners(&self, tenant: &str) -> Result<Vec<Owner>> {
		self.native.owners(tenant).await
	}
	async fn prune_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<OAuthConnection>> {
		self.native.prune_candidates(after, limit).await
	}
	async fn dynamic_client(
		&self,
		tenant: &str,
		issuer: &str,
		redirect_uri: &str,
	) -> Result<Option<DynamicClient>> {
		self.native
			.dynamic_client(tenant, issuer, redirect_uri)
			.await
	}
	async fn settled_client(&self, client: &DynamicClient) -> Result<Option<DynamicClient>> {
		self.native.settled_client(client).await
	}
	async fn cache_client(&self, client: &DynamicClient) -> Result<DynamicClient> {
		self.native
			.cache(client, Some(self.authority.clone()))
			.await
	}
	async fn dynamic_clients(&self, tenant: &str) -> Result<Vec<DynamicClient>> {
		self.native.dynamic_clients(tenant).await
	}
	async fn delete_dynamic_client(&self, tenant: &str, id: Uuid) -> Result<()> {
		self.native.delete_dynamic_client(tenant, id).await
	}
	async fn answer_requests(&self, owner: &Owner, resource: &str) -> Result<()> {
		self.native.answer_requests(owner, resource).await
	}
}

#[async_trait]
impl Repository for NativeRepository {
	async fn list(&self, owner: &Owner) -> Result<Vec<OAuthConnection>> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move { list_in(tx.as_mut(), &owner).await })
		})
		.await
	}
	async fn find_or_insert_pending(
		&self,
		owner: &Owner,
		resource: &str,
		candidate: &OAuthConnection,
	) -> Result<(OAuthConnection, bool)> {
		self.find_or_insert_pending_with(owner, resource, candidate, None)
			.await
	}
	async fn save_if_revision(
		&self,
		owner: &Owner,
		expected_revision: i64,
		row: &OAuthConnection,
	) -> Result<()> {
		self.save_if_revision_with(owner, expected_revision, row, None)
			.await
	}
	async fn expire_access(&self, owner: &Owner, id: Uuid, expected_revision: i64) -> Result<()> {
		self.expire_access_with(owner, id, expected_revision, None)
			.await
	}
	async fn mark_disconnected_and_cancel(
		&self,
		owner: &Owner,
		id: Uuid,
	) -> Result<OAuthConnection> {
		self.mark_disconnected_and_cancel_with(owner, id, None)
			.await
	}
	async fn is_disconnecting(&self, owner: &Owner, id: Uuid) -> Result<bool> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let claims = ClaimRecord::objects()
					.filter(ClaimRecord::field_oauth_connection_id().eq(id))
					.filter(ClaimRecord::field_tenant().eq(owner.tenant.as_str()))
					.filter(ClaimRecord::field_subject().eq(owner.subject.as_str()))
					.all_with_executor(tx.as_mut())
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(claims
					.iter()
					.any(|claim| claim.state == CLAIM_DISCONNECTING))
			})
		})
		.await
	}
	async fn delete_if_revision(
		&self,
		owner: &Owner,
		id: Uuid,
		expected_revision: i64,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let Some(existing) = lock_connection(tx.as_mut(), &owner, id).await? else {
					return Err(crate::Error::Conflict(
						"connection changed while disconnecting".into(),
					));
				};
				if existing.revision != expected_revision {
					return Err(crate::Error::Conflict(
						"connection changed while disconnecting".into(),
					));
				}
				// Only a connection already closed through mark_disconnected_and_cancel
				// (which checks authority) may be removed here.
				if contract(existing)?.state == ConnectionState::Active {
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
	async fn cancel_attempts_and_list(&self, owner: &Owner) -> Result<Vec<OAuthConnection>> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				cancel_attempts_in(tx.as_mut(), &owner, None).await?;
				list_in(tx.as_mut(), &owner).await
			})
		})
		.await
	}
	async fn acquire_refresh_claim(
		&self,
		owner: &Owner,
		connection_id: Uuid,
		expected_revision: i64,
		lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let lease = Duration::seconds(lease_seconds.max(1));
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let now = database_time(tx.as_mut()).await?;
				let Some(row) = lock_connection(tx.as_mut(), &owner, connection_id).await? else {
					return Err(crate::Error::Conflict("OAuth Connection not found".into()));
				};
				if row.revision != expected_revision {
					return Err(crate::Error::Conflict(
						"stale OAuth Connection revision".into(),
					));
				}
				let mut claim = ensure_claim_for_update(tx.as_mut(), &row, now).await?;
				match claim.state.as_str() {
					CLAIM_IDLE => {
						let generation = next_generation(claim.generation)?;
						let token = Uuid::new_v4();
						claim.state = CLAIM_CLAIMED.to_owned();
						claim.generation = generation;
						claim.owner_token = Some(token);
						claim.lease_until = Some(now + lease);
						claim.base_revision = Some(row.revision);
						claim.intent_version = None;
						claim.updated_at = now;
						ClaimRecord::objects()
							.save_with_executor(tx.as_mut(), &claim)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						Ok(ClaimOutcome::Acquired(RefreshClaim {
							connection: row.id,
							owner_token: token,
							generation,
							base_revision: row.revision,
						}))
					}
					CLAIM_CLAIMED | CLAIM_DISPATCHED
						if claim.lease_until.is_some_and(|until| until > now) =>
					{
						Ok(ClaimOutcome::Busy)
					}
					CLAIM_CLAIMED | CLAIM_DISPATCHED => {
						// Never silently re-send a rotating refresh token on an expired claim.
						let generation = next_generation(claim.generation)?;
						let base_revision = claim.base_revision.unwrap_or(row.revision);
						let intent_version = claim.intent_version.clone();
						claim.state = CLAIM_UNCERTAIN.to_owned();
						claim.generation = generation;
						claim.owner_token = None;
						claim.lease_until = None;
						claim.base_revision = Some(base_revision);
						claim.updated_at = now;
						ClaimRecord::objects()
							.save_with_executor(tx.as_mut(), &claim)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						Ok(ClaimOutcome::Uncertain {
							connection: row.id,
							generation,
							base_revision,
							intent_version,
						})
					}
					CLAIM_UNCERTAIN => Ok(ClaimOutcome::Uncertain {
						connection: row.id,
						generation: claim.generation,
						base_revision: claim.base_revision.unwrap_or(row.revision),
						intent_version: claim.intent_version,
					}),
					CLAIM_DISCONNECTING => Err(crate::Error::Conflict(
						"connection is being disconnected".into(),
					)),
					_ => Err(crate::Error::Conflict(
						"invalid OAuth refresh claim state".into(),
					)),
				}
			})
		})
		.await
	}
	async fn mark_refresh_dispatched(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let intent_version = intent_version.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let now = database_time(tx.as_mut()).await?;
				// A connection changed since the claim would fence the commit out
				// after the refresh token was spent: refuse before it is sent.
				let unchanged = lock_connection(tx.as_mut(), &owner, claim.connection)
					.await?
					.is_some_and(|connection| connection.revision == claim.base_revision);
				if !unchanged {
					return Err(crate::Error::Conflict(
						"connection changed before its refresh".into(),
					));
				}
				let Some(mut row) = lock_claim_row(tx.as_mut(), &owner, claim.connection).await?
				else {
					return Err(crate::Error::Conflict("OAuth refresh claim lost".into()));
				};
				if row.state != CLAIM_CLAIMED
					|| row.generation != claim.generation
					|| row.owner_token != Some(claim.owner_token)
					|| row.base_revision != Some(claim.base_revision)
					|| !row.lease_until.is_some_and(|until| until > now)
				{
					return Err(crate::Error::Conflict("OAuth refresh claim lost".into()));
				}
				row.state = CLAIM_DISPATCHED.to_owned();
				row.intent_version = Some(intent_version);
				row.updated_at = now;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn commit_refresh_fenced(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		row: &OAuthConnection,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let intent_version = intent_version.to_owned();
		let row = row.clone();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let now = database_time(tx.as_mut()).await?;
				let Some(conn) = lock_connection(tx.as_mut(), &owner, claim.connection).await?
				else {
					return Err(crate::Error::Conflict("OAuth Connection missing".into()));
				};
				let Some(mut claim_row) =
					lock_claim_row(tx.as_mut(), &owner, claim.connection).await?
				else {
					return Err(crate::Error::Conflict("OAuth refresh claim lost".into()));
				};
				if conn.revision != claim.base_revision
					|| claim_row.state != CLAIM_DISPATCHED
					|| claim_row.generation != claim.generation
					|| claim_row.owner_token != Some(claim.owner_token)
					|| claim_row.base_revision != Some(claim.base_revision)
					|| claim_row.intent_version.as_deref() != Some(intent_version.as_str())
					|| !claim_row.lease_until.is_some_and(|until| until > now)
				{
					return Err(crate::Error::Conflict(
						"OAuth refresh claim fenced out".into(),
					));
				}
				save_refresh_fields(tx.as_mut(), &owner, &row).await?;
				claim_row.state = CLAIM_IDLE.to_owned();
				claim_row.owner_token = None;
				claim_row.lease_until = None;
				claim_row.base_revision = None;
				claim_row.intent_version = None;
				claim_row.updated_at = now;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &claim_row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn release_refresh_claim(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<&str>,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let expected_intent = intent_version.map(str::to_owned);
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let Some(mut row) = lock_claim_row(tx.as_mut(), &owner, claim.connection).await?
				else {
					return Ok(());
				};
				let expected_state = if expected_intent.is_some() {
					CLAIM_DISPATCHED
				} else {
					CLAIM_CLAIMED
				};
				if row.state == expected_state
					&& row.generation == claim.generation
					&& row.owner_token == Some(claim.owner_token)
					&& row.intent_version == expected_intent
				{
					row.state = CLAIM_IDLE.to_owned();
					row.owner_token = None;
					row.lease_until = None;
					row.base_revision = None;
					row.intent_version = None;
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
	async fn mark_refresh_uncertain(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let intent_version = intent_version.to_owned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let Some(mut row) = lock_claim_row(tx.as_mut(), &owner, claim.connection).await?
				else {
					return Ok(());
				};
				if row.state == CLAIM_DISPATCHED
					&& row.generation == claim.generation
					&& row.owner_token == Some(claim.owner_token)
					&& row.intent_version.as_deref() == Some(intent_version.as_str())
				{
					row.state = CLAIM_UNCERTAIN.to_owned();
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
	async fn resolve_uncertain_refresh(
		&self,
		owner: &Owner,
		connection_id: Uuid,
		expected_generation: i64,
		updated: Option<&OAuthConnection>,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		let owner = owner.clone();
		let updated = updated.cloned();
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				// Match `acquire_refresh_claim` and `commit_refresh_fenced` lock order:
				// lock the connection row before its claim row.
				let existing = lock_connection(tx.as_mut(), &owner, connection_id).await?;
				let Some(mut row) = lock_claim_row(tx.as_mut(), &owner, connection_id).await?
				else {
					return Err(crate::Error::Conflict("OAuth refresh claim missing".into()));
				};
				if row.state != CLAIM_UNCERTAIN || row.generation != expected_generation {
					return Err(crate::Error::Conflict(
						"OAuth refresh claim changed while recovering".into(),
					));
				}
				if let Some(conn) = updated {
					// Never overwrite a connection modified (e.g. disconnected or
					// reconnected) after the uncertain refresh began; clear the
					// obsolete claim instead so the row is not wedged.
					if existing
						.as_ref()
						.is_some_and(|current| Some(current.revision) == row.base_revision)
					{
						save_refresh_fields(tx.as_mut(), &owner, &conn).await?;
					}
				}
				row.state = CLAIM_IDLE.to_owned();
				row.owner_token = None;
				row.lease_until = None;
				row.base_revision = None;
				row.intent_version = None;
				row.updated_at = database_time(tx.as_mut()).await?;
				ClaimRecord::objects()
					.save_with_executor(tx.as_mut(), &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
		})
		.await
	}
	async fn prune_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<OAuthConnection>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::CredentialReconcile);
		let rows = run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let mut query = Record::objects()
					.filter(Record::field_state().eq("active"))
					.order_by(&["id"])
					.limit(limit.clamp(
						1,
						aidash_application::provider_credentials::RECONCILIATION_BATCH_SIZE,
					));
				if let Some(id) = after {
					query = query.filter(Record::field_id().gt(id));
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
	async fn owners(&self, tenant: &str) -> Result<Vec<Owner>> {
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let mut owners: Vec<_> = Record::objects()
					.filter(Record::field_tenant().eq(tenant.as_str()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?
					.into_iter()
					.map(|r| r.subject)
					.collect();
				owners.extend(
					OAuthAuthorization::objects()
						.filter(OAuthAuthorization::field_tenant().eq(tenant.as_str()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)?
						.into_iter()
						.map(|r| r.subject),
				);
				owners.sort();
				owners.dedup();
				Ok(owners
					.into_iter()
					.map(|subject| Owner {
						tenant: tenant.clone(),
						subject,
					})
					.collect())
			})
		})
		.await
	}
	async fn dynamic_client(
		&self,
		tenant: &str,
		issuer: &str,
		redirect_uri: &str,
	) -> Result<Option<DynamicClient>> {
		self.find_client(tenant, issuer, redirect_uri, false).await
	}
	async fn settled_client(&self, client: &DynamicClient) -> Result<Option<DynamicClient>> {
		self.find_client(&client.tenant, &client.issuer, &client.redirect_uri, true)
			.await
	}
	async fn cache_client(&self, client: &DynamicClient) -> Result<DynamicClient> {
		self.cache(client, None).await
	}
	async fn dynamic_clients(&self, tenant: &str) -> Result<Vec<DynamicClient>> {
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				OAuthDynamicClient::objects()
					.filter(OAuthDynamicClient::field_tenant().eq(tenant.as_str()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)
					.map(|rows| rows.into_iter().map(dynamic).collect())
			})
		})
		.await
	}
	async fn delete_dynamic_client(&self, tenant: &str, id: Uuid) -> Result<()> {
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				let query = OAuthDynamicClient::objects()
					.filter(OAuthDynamicClient::field_tenant().eq(tenant.as_str()))
					.filter(OAuthDynamicClient::field_id().eq(id))
					.delete_query()
					.map_err(reinhardt::core::exception::Error::from)?;
				let (sql, values) = query.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
				Ok(())
			})
		})
		.await
	}
	async fn answer_requests(&self, owner: &Owner, resource: &str) -> Result<()> {
		Ok(answer_pending(&self.pool, &self.execution, owner, resource).await?)
	}
}
fn dynamic(r: OAuthDynamicClient) -> DynamicClient {
	DynamicClient {
		id: r.id,
		tenant: r.tenant,
		issuer: r.issuer,
		redirect_uri: r.redirect_uri,
		client_id: r.client_id,
		secret_resource: r.secret_resource,
		pinned_version: r.pinned_version,
	}
}
impl OAuthAuthorization {
	pub(crate) async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
	) -> crate::Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::OAuthAuthorization);
		pool.atomic_with(outside, &scope, async |tx| {
			lock(tx, "pending".into(), Ordered::PendingAuthorizations)
				.await
				.map_err(crate::Error::from)?;
			let now = super::super::models::database_time(tx).await?;
			Self::objects()
				.filter(Self::field_expires_at().lte(now))
				.delete_with_conn(tx)
				.await?;
			Self::objects()
				.filter(Self::field_browser_hash().eq(self.browser_hash.clone()))
				.filter(Self::field_session_id().eq(self.session_id))
				.filter(Self::field_tenant().eq(self.tenant.clone()))
				.filter(Self::field_resource().eq(self.resource.clone()))
				.delete_with_conn(tx)
				.await?;
			if Self::objects().all().count_with_db(tx).await? >= 10_000
				|| Self::objects()
					.filter(Self::field_browser_hash().eq(self.browser_hash.clone()))
					.count_with_db(tx)
					.await? >= 8
			{
				return Err(crate::Error::Conflict(
					"too many pending OAuth authorizations".into(),
				));
			}
			Self::objects().create_with_conn(tx, self).await?;
			Ok(())
		})
		.await
	}
	pub(crate) async fn consume(
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		state_hash: String,
	) -> crate::Result<Self> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::OAuthAuthorization);
		let (row, now) = pool
			.atomic_with(outside, &scope, async |tx| {
				let row = crate::database::lock_order::queries::query_optional_model::<Self>(
					tx,
					crate::database::lock_order::LockResource::OauthAuthorizations,
					vec![crate::database::lock_order::LockKey::Text(
						state_hash.clone(),
					)],
					crate::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.column(reinhardt::query::ColumnRef::Asterisk)
						.from(Alias::new(Self::table_name()))
						.and_where(Expr::col("state_hash").eq(Expr::value(state_hash)))
						.to_owned(),
				)
				.await?
				.ok_or(crate::Error::Unauthorized)?;
				Self::objects()
					.filter(Self::field_state_hash().eq(row.state_hash.clone()))
					.delete_with_conn(tx)
					.await?;
				let now = super::super::models::database_time(tx).await?;
				Ok((row, now))
			})
			.await?;
		if row.expires_at <= now {
			return Err(crate::Error::Unauthorized);
		}
		Ok(row)
	}
	pub(crate) fn pending(self) -> aidash_application::oauth_connections::Pending {
		aidash_application::oauth_connections::Pending {
			owner_tenant: self.tenant,
			owner_subject: self.subject,
			resource: self.resource,
			issuer: self.issuer,
			client: self.client.into_inner(),
			scopes: self.scopes,
			pkce_verifier: self.pkce_verifier,
			redirect_uri: self.redirect_uri,
			return_to: self.return_to,
			connection: self.connection,
			revision: self.revision,
		}
	}
}
/// Answer only MCP connection requests after this owner completes OAuth consent.
/// Both stores are scoped to the same Tenant; root ownership comes from the
/// authoritative control grant, including child Runs.
pub async fn answer_pending(
	control: &crate::database::native::Pool,
	execution: &crate::database::native::Pool,
	owner: &Owner,
	resource: &str,
) -> crate::Result<()> {
	use crate::apps::identity::models::AuthorizationExecution;
	use reinhardt::db::orm::connection::QueryRow;
	let scope = TenancyScope::tenant(&owner.tenant)?;
	let owner_tenant = owner.tenant.clone();
	let owner_subject = owner.subject.clone();
	let grants = run_scoped(control, scope.clone(), move |control_tx| {
		Box::pin(async move {
			AuthorizationExecution::objects()
				.filter(AuthorizationExecution::field_tenant().eq(owner_tenant.as_str()))
				.filter(AuthorizationExecution::field_root_subject().eq(owner_subject.as_str()))
				.order_by(&["run_id"])
				.all_with_executor(control_tx.as_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)
		})
	})
	.await?;
	if grants.is_empty() {
		return Ok(());
	}
	let owner_tenant = owner.tenant.clone();
	let owner_subject = owner.subject.clone();
	let resource = resource.to_owned();
	run_scoped(execution, scope, move |tx| {
		Box::pin(async move {
			let run_ids: Vec<Uuid> = grants.iter().map(|grant| grant.run_id).collect();
			let rows = crate::database::lock_order::query_all(
				tx.as_mut(),
				crate::database::lock_order::LockResource::HumanRequests,
				run_ids
					.iter()
					.copied()
					.map(crate::database::lock_order::LockKey::Uuid)
					.collect(),
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.columns(["id", "run_id", "prompt"].map(Alias::new))
					.from(Alias::new("human_requests"))
					.and_where(Expr::col("tenant").eq(Expr::value(owner_tenant.clone())))
					.and_where(Expr::col("run_id").is_in(run_ids.into_iter().map(Expr::value)))
					.and_where(Expr::col("kind").eq(Expr::value(
						aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND,
					)))
					.and_where(Expr::col("response").is_null())
					.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
					.to_owned(),
				None,
				Some("id"),
			)
			.await?;
			for row in rows {
				let row = row.into_inner();
				let value = QueryRow::from_backend_row(row).data;
				let payload: serde_json::Value =
					serde_json::from_str(value["prompt"].as_str().unwrap_or_default())
						.unwrap_or_default();
				if payload["resource"].as_str() != Some(resource.as_str()) {
					continue;
				}
				let id: Uuid = serde_json::from_value(value["id"].clone())?;
				let run_id: Uuid = serde_json::from_value(value["run_id"].clone())?;
				let run = crate::apps::execution::models::Run::read_in(tx.as_mut(), run_id, None)
					.await?
					.ok_or(crate::Error::Internal("the run of a pending connection request is missing".into()))?;
				let expired = matches!(&run.state, aidash_domain::RunState::Waiting(wait) if matches!(wait.as_ref(),aidash_domain::WaitingState::Human {request_id, answer_by:Some(deadline),..} if *request_id == id && *deadline <= chrono::Utc::now()));
				let response = serde_json::json!({"connected":!expired});
				let (sql, values) = Query::update()
					.table(Alias::new("human_requests"))
					.value_expr(Alias::new("response"), Expr::value(response.clone()))
					.value_expr(
						Alias::new("answered_by"),
						Expr::value(if expired {
							"system".to_owned()
						} else {
							owner_subject.clone()
						}),
					)
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("response").is_null())
					.returning_all()
					.build(PostgresQueryBuilder);
				let answered = tx.fetch_one(&sql, convert_values(values)).await?;
				let thread_id = grants
					.iter()
					.find(|grant| grant.run_id == run_id)
					.map(|grant| grant.thread_id)
					.ok_or(crate::Error::Internal("a pending connection request's run has no execution grant".into()))?;
				crate::apps::execution::models::event_records::append_run(
					tx.as_mut(),
					run_id,
					Some(thread_id),
					"human.answered",
					QueryRow::from_backend_row(answered).data,
				)
				.await?;
			}
			Ok(())
		})
	})
	.await?;
	Ok(())
}

/// Resolves each Registry reference in a short read transaction. OAuth
/// discovery and consent preparation must not keep a Registry connection open.
pub(crate) struct ToolLookup {
	pub pool: crate::database::native::Pool,
	pub tenant: String,
}
#[async_trait]
impl aidash_application::ports::registry::DefinitionLookup for ToolLookup {
	async fn definition(
		&mut self,
		id: &str,
		version: &str,
	) -> Result<aidash_domain::registry::Entry> {
		let id = id.to_owned();
		let version = version.to_owned();
		let scope = TenancyScope::tenant(&self.tenant)?;
		run_scoped(&self.pool, scope, move |tx| {
			Box::pin(async move {
				aidash_application::ports::registry::DefinitionLookup::definition(
					&mut crate::apps::registry::repositories::NativeScope(&mut **tx),
					&id,
					&version,
				)
				.await
				.map_err(crate::Error::from)
			})
		})
		.await
	}
}
