//! OAuth persistence. Owner scopes serialize grant writes and refreshes across processes.
use super::super::{
	models::oauth_connections::{
		OAuthAuthorization, OAuthConnection as Record, OAuthDynamicClient,
	},
	services::secret_authority::{self, Authority},
};
use crate::database::native::Transaction;
use aidash_application::{
	Error, Result,
	oauth_connections::{DynamicClient, Owner, Repository, Scope},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::oauth_connections::OAuthConnection;
use async_trait::async_trait;
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	query::{
		Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
		SimpleExpr,
	},
};
use uuid::Uuid;

/// Service subjects, remote Runs and calls without a durable Run grant have no person owner.
pub async fn owner_of_run(
	store: &crate::store::Store,
	run: &aidash_domain::Run,
) -> Result<Option<Owner>> {
	if !run.is_local(store.deployment.as_str()) {
		return Ok(None);
	}
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	let grants = super::execution::Grants { store };
	let Some(grant) = grants.grant(run.id).await? else {
		return Ok(None);
	};
	let snapshot = crate::apps::identity::services::core::Authorization {
		pool: store.pool.clone(),
	}
	.snapshot(&grant.tenant)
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
struct NativeScope {
	tx: Transaction,
	owner: Owner,
	/// Who changes the connections in this scope, if a person asked for it.
	authority: Option<Authority>,
	changed: bool,
}
/// [`NativeRepository`] for one person's change: each record commits only if
/// that person may still make the change (ADR 0234). A deletion is decided
/// where it closes the connection. Destroying the closed grant only finishes
/// it, so that is not decided again.
pub(crate) struct AuthorizedRepository {
	pub native: NativeRepository,
	pub authority: Authority,
}
fn framework(e: impl Into<reinhardt::core::exception::Error>) -> Error {
	crate::Error::from(e.into()).into()
}
fn contract(r: Record) -> Result<OAuthConnection> {
	Ok(serde_json::from_value(serde_json::to_value(r)?)?)
}
async fn lock(tx: &mut dyn TransactionExecutor, key: String, namespace: i64) -> Result<()> {
	let resource = match namespace {
		554_001 => crate::database::lock_order::LockResource::AdvisoryOauthConnection,
		554_003 => crate::database::lock_order::LockResource::AdvisoryOauthDynamic,
		_ => return Err(crate::Error::Invalid("unknown OAuth lock namespace".into()).into()),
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
	tx: &mut Transaction,
	tenant: &str,
	issuer: &str,
	redirect_uri: &str,
) -> Result<()> {
	let key = serde_json::json!([tenant, issuer, redirect_uri]).to_string();
	lock(tx.as_mut(), key, 554_003).await
}
impl NativeRepository {
	async fn open(&self, owner: &Owner, authority: Option<Authority>) -> Result<Box<dyn Scope>> {
		if owner.subject.is_empty() || owner.subject.len() > 256 {
			return Err(Error::Invalid("invalid OAuth Connection owner".into()));
		}
		let mut tx = self
			.pool
			.begin(&TenancyScope::tenant(&owner.tenant)?)
			.await?;
		let key = serde_json::json!([owner.tenant, owner.subject]).to_string();
		if let Err(error) = lock(tx.as_mut(), key, 554_001).await {
			return Err(tx.abandon(error.into()).await.into());
		}
		Ok(Box::new(NativeScope {
			tx,
			owner: owner.clone(),
			authority,
			changed: false,
		}))
	}
	/// Reads one registration, on request after every earlier one has ended.
	async fn find_client(
		&self,
		tenant: &str,
		issuer: &str,
		redirect_uri: &str,
		settled: bool,
	) -> Result<Option<DynamicClient>> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let issuer = issuer.to_owned();
		let redirect_uri = redirect_uri.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					if settled {
						lock_registrations(tx, &tenant, &issuer, &redirect_uri).await?;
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
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
	async fn cache(
		&self,
		c: &DynamicClient,
		authority: Option<Authority>,
	) -> Result<DynamicClient> {
		let pool = self.pool.clone();
		let c = c.clone();
		let scope = TenancyScope::tenant(&c.tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					lock_registrations(tx, &c.tenant, &c.issuer, &c.redirect_uri).await?;
					let existing = OAuthDynamicClient::objects()
						.filter(OAuthDynamicClient::field_tenant().eq(c.tenant.as_str()))
						.filter(OAuthDynamicClient::field_issuer().eq(c.issuer.as_str()))
						.filter(
							OAuthDynamicClient::field_redirect_uri().eq(c.redirect_uri.as_str()),
						)
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)?
						.pop();
					if let Some(r) = existing {
						Ok(dynamic(r))
					} else {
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
							.map_err(reinhardt::core::exception::Error::from)
							.map_err(crate::Error::from)?;
						if let Some(authority) = &authority {
							authority.require(tx).await?;
						}
						Ok(c)
					}
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
}
#[async_trait]
impl Repository for AuthorizedRepository {
	async fn begin(&self, owner: &Owner) -> Result<Box<dyn Scope>> {
		self.native.open(owner, Some(self.authority.clone())).await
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
	async fn cache_client(&self, client: &DynamicClient) -> Result<DynamicClient> {
		self.native
			.cache(client, Some(self.authority.clone()))
			.await
	}
	async fn settled_client(&self, client: &DynamicClient) -> Result<Option<DynamicClient>> {
		self.native.settled_client(client).await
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
	async fn begin(&self, owner: &Owner) -> Result<Box<dyn Scope>> {
		self.open(owner, None).await
	}
	async fn prune_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<OAuthConnection>> {
		let pool = self.pool.clone();
		let scope = TenancyScope::Deployment(DeploymentScopeReason::CredentialReconcile);
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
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
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?.into_iter().map(contract).collect()
	}
	async fn owners(&self, tenant: &str) -> Result<Vec<Owner>> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					let mut owners: Vec<_> = Record::objects()
						.filter(Record::field_tenant().eq(tenant.as_str()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)?
						.into_iter()
						.map(|r| r.subject)
						.collect();
					// Include pending-only owners so retirement cancels every callback.
					owners.extend(
						OAuthAuthorization::objects()
							.filter(OAuthAuthorization::field_tenant().eq(tenant.as_str()))
							.all_with_executor(&mut **tx)
							.await
							.map_err(reinhardt::core::exception::Error::from)
							.map_err(crate::Error::from)?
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
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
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
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					OAuthDynamicClient::objects()
						.filter(OAuthDynamicClient::field_tenant().eq(tenant.as_str()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)
						.map(|rows| rows.into_iter().map(dynamic).collect())
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
	async fn delete_dynamic_client(&self, tenant: &str, id: Uuid) -> Result<()> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					let query = OAuthDynamicClient::objects()
						.filter(OAuthDynamicClient::field_tenant().eq(tenant.as_str()))
						.filter(OAuthDynamicClient::field_id().eq(id))
						.delete_query()
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)?;
					let (sql, values) = query.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values))
						.await
						.map_err(crate::Error::from)?;
					Ok(())
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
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
#[async_trait]
impl Scope for NativeScope {
	async fn list(&mut self) -> Result<Vec<OAuthConnection>> {
		Record::objects()
			.filter(Record::field_tenant().eq(self.owner.tenant.clone()))
			.filter(Record::field_subject().eq(self.owner.subject.clone()))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(framework)?
			.into_iter()
			.map(contract)
			.collect()
	}
	async fn save(&mut self, row: &OAuthConnection) -> Result<()> {
		if row.tenant != self.owner.tenant || row.subject != self.owner.subject {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		self.changed = true;
		let exists = self.list().await?.iter().any(|r| r.id == row.id);
		let r: Record = serde_json::from_value(serde_json::to_value(row)?)?;
		if exists {
			Record::objects()
				.save_with_executor(self.tx.as_mut(), &r)
				.await
				.map_err(framework)?;
		} else {
			Record::objects()
				.insert_with_executor(self.tx.as_mut(), &r)
				.await
				.map_err(framework)?;
		}
		Ok(())
	}
	async fn save_refresh(&mut self, row: &OAuthConnection) -> Result<()> {
		use reinhardt::db::orm::FieldAssignment;
		self.changed = true;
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
			.filter(Record::field_tenant().eq(self.owner.tenant.clone()))
			.filter(Record::field_subject().eq(self.owner.subject.clone()))
			.update_fields_query(fields)
			.map_err(framework)?;
		let result = self
			.tx
			.execute_generated(update.build(PostgresQueryBuilder), None)
			.await
			.map_err(crate::Error::from)?;
		if result.rows_affected != 1 {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
	async fn delete(&mut self, id: Uuid) -> Result<()> {
		if !self.list().await?.iter().any(|r| r.id == id) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Record::objects()
			.delete_with_executor(self.tx.as_mut(), id)
			.await
			.map_err(framework)?;
		Ok(())
	}
	async fn cancel_attempts(&mut self, resource: Option<&str>) -> Result<()> {
		let mut query = Query::delete();
		query
			.from_table(Alias::new("oauth_authorizations"))
			.and_where(Expr::col("tenant").eq(Expr::value(self.owner.tenant.clone())))
			.and_where(Expr::col("subject").eq(Expr::value(self.owner.subject.clone())));
		if let Some(resource) = resource {
			query.and_where(Expr::col("resource").eq(Expr::value(resource)));
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		self.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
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
impl OAuthAuthorization {
	pub(crate) async fn reserve(&self, pool: &crate::database::native::Pool) -> crate::Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::OAuthAuthorization);
		pool.atomic(&scope, async |tx| {
			lock(tx, "pending".into(), 554_002).await?;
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
		pool: &crate::database::native::Pool,
		state_hash: String,
	) -> crate::Result<Self> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::OAuthAuthorization);
		let (row, now) = pool
			.atomic(&scope, async |tx| {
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
	let mut control_tx = control.begin(&scope).await?.into_executor().await?;
	let grants = AuthorizationExecution::objects()
		.filter(AuthorizationExecution::field_tenant().eq(owner.tenant.clone()))
		.filter(AuthorizationExecution::field_root_subject().eq(owner.subject.clone()))
		.order_by(&["run_id"])
		.all_with_executor(control_tx.as_mut())
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	control_tx.commit().await?;
	let mut tx = execution.begin(&scope).await?.into_executor().await?;
	if grants.is_empty() {
		tx.commit().await?;
		return Ok(());
	}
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
			.and_where(Expr::col("tenant").eq(Expr::value(owner.tenant.clone())))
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
			serde_json::from_str(value["prompt"].as_str().unwrap_or_default()).unwrap_or_default();
		if payload["resource"].as_str() != Some(resource) {
			continue;
		}
		let id: Uuid = serde_json::from_value(value["id"].clone())?;
		let run_id: Uuid = serde_json::from_value(value["run_id"].clone())?;
		let run = crate::apps::execution::models::Run::read_in(tx.as_mut(), run_id, None)
			.await?
			.ok_or_else(|| {
				Error::Internal("the run of a pending connection request is missing".into())
			})?;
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
					owner.subject.clone()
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
			.ok_or_else(|| {
				Error::Internal("a pending connection request's run has no execution grant".into())
			})?;
		crate::apps::execution::models::event_records::append_run(
			tx.as_mut(),
			run_id,
			Some(thread_id),
			"human.answered",
			QueryRow::from_backend_row(answered).data,
		)
		.await?;
	}
	tx.commit().await?;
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
		let pool = self.pool.clone();
		let id = id.to_owned();
		let version = version.to_owned();
		let scope = TenancyScope::tenant(&self.tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					Ok(
						aidash_application::ports::registry::DefinitionLookup::definition(
							&mut crate::apps::registry::repositories::NativeScope(&mut **tx),
							&id,
							&version,
						)
						.await,
					)
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?
	}
}
