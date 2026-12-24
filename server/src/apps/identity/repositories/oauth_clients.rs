//! Tenant-serialized OAuth Client and ceiling persistence through Reinhardt.
use super::super::models::oauth_clients::{
	OAuthClient as ClientRecord, ScopeCeiling as CeilingRecord,
};
use aidash_application::{
	Error, OutsideTx, Result,
	oauth_clients::{CHANGE_LEASE_SECONDS, ChangeStart, Repository, Scope, ScopeCeiling},
	outside_tx::Within,
};
use aidash_domain::oauth_connections::OAuthClient;
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	query::{
		Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
		SimpleExpr, UpdateStatement,
	},
};
use std::marker::PhantomData;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}
struct NativeScope<'a> {
	tx: &'a mut dyn TransactionExecutor,
	tenant: String,
}
fn failed(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	crate::Error::from(error.into()).into()
}
/// What one scope of the application service does.
pub(crate) type ScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn Scope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>> + Send + 'o,
>;

/// Admits one scope per Tenant at a time. An authorized scope asks for it before its check,
/// which may read the Run and Thread of a Setting Request (ADR 0256).
pub(crate) async fn hold_tenant(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	crate::database::lock_order::advisory_xact(
		&mut *tx,
		crate::database::lock_order::LockResource::AdvisoryOauthClient,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(tenant).into(), Expr::value(554_002_i64).into()],
		)],
	)
	.await
	.map_err(Into::into)
}

/// Runs `work` in the caller's transaction, which holds [`hold_tenant`] from here on.
pub(crate) async fn run_scope(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	work: ScopeWork<'_>,
) -> Result<()> {
	hold_tenant(&mut *tx, tenant).await?;
	let mut scope = NativeScope {
		tx,
		tenant: tenant.to_owned(),
	};
	work(&mut scope, PhantomData).await
}

impl NativeRepository {
	/// Reads one Tenant's clients as they are, without waiting for a writer.
	pub(crate) async fn read_clients(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
	) -> Result<Vec<OAuthClient>> {
		self.pool
			.scoped_with(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(tenant)?,
				async |tx| {
					let mut scope = NativeScope {
						tx: tx.as_mut(),
						tenant: tenant.to_owned(),
					};
					scope.clients().await.map_err(crate::Error::from)
				},
			)
			.await
			.map_err(Into::into)
	}

	/// One page of every Tenant's clients in ID order, each with whether it is
	/// being deleted.
	pub(crate) async fn sweep_page(
		&self,
		outside: &mut OutsideTx,
		after: Option<uuid::Uuid>,
		limit: usize,
	) -> crate::Result<Vec<(OAuthClient, bool)>> {
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::CredentialReconcile,
		);
		let rows = self
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let mut query = ClientRecord::objects().all().order_by(&["id"]).limit(limit);
				if let Some(id) = after {
					query = query.filter(ClientRecord::field_id().gt(id));
				}
				query
					.all_with_executor(tx.as_mut())
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)
			})
			.await?;
		rows.into_iter()
			.map(|row| {
				let retiring = row.retiring;
				Ok((
					serde_json::from_value(serde_json::to_value(row)?)?,
					retiring,
				))
			})
			.collect()
	}

	pub(crate) async fn read_ceiling(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Option<ScopeCeiling>> {
		self.pool
			.scoped_with(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(tenant)?,
				async |tx| {
					let mut scope = NativeScope {
						tx: tx.as_mut(),
						tenant: tenant.to_owned(),
					};
					scope.ceiling(resource).await.map_err(crate::Error::from)
				},
			)
			.await
			.map_err(Into::into)
	}
}

impl Repository for NativeRepository {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		tenant: &'o str,
		work: ScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
			self.pool
				.scoped_boxed(outside, &scope, move |tx, _within| {
					Box::pin(async move {
						run_scope(tx.as_mut(), tenant, work)
							.await
							.map_err(crate::Error::from)
					})
				})
				.await
				.map_err(Into::into)
		})
	}
}
fn lease_end() -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		"clock_timestamp() + make_interval(secs => ?)".into(),
		vec![Expr::value(CHANGE_LEASE_SECONDS as f64).into()],
	)
}
impl NativeScope<'_> {
	async fn stored(&mut self, id: uuid::Uuid) -> Result<ClientRecord> {
		ClientRecord::objects()
			.filter(ClientRecord::field_tenant().eq(&self.tenant))
			.filter(ClientRecord::field_id().eq(id))
			.all_with_executor(&mut *self.tx)
			.await
			.map_err(failed)?
			.pop()
			.ok_or_else(|| Error::NotFound("OAuth Client".into()))
	}
	/// Whether `update` found the row it asked for.
	async fn changed(&mut self, update: &UpdateStatement) -> Result<bool> {
		let (sql, values) = update.build(PostgresQueryBuilder);
		Ok(self
			.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?
			.rows_affected
			== 1)
	}
}
#[async_trait]
impl Scope for NativeScope<'_> {
	async fn clients(&mut self) -> Result<Vec<OAuthClient>> {
		let rows = ClientRecord::objects()
			.filter(ClientRecord::field_tenant().eq(&self.tenant))
			.order_by(&["issuer", "id"])
			.all_with_executor(&mut *self.tx)
			.await
			.map_err(failed)?;
		rows.into_iter()
			.map(|row| Ok(serde_json::from_value(serde_json::to_value(row)?)?))
			.collect()
	}
	async fn save_client(&mut self, row: &OAuthClient, new: bool) -> Result<()> {
		if row.tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mut value = serde_json::to_value(row)?;
		// The application does not see who holds the client. Keep it.
		let stored = if new {
			None
		} else {
			Some(self.stored(row.id).await?)
		};
		value["change_id"] = serde_json::to_value(stored.as_ref().and_then(|row| row.change_id))?;
		value["change_until"] =
			serde_json::to_value(stored.as_ref().and_then(|row| row.change_until))?;
		value["retiring"] = stored.is_some_and(|row| row.retiring).into();
		let record: ClientRecord = serde_json::from_value(value)?;
		if new {
			ClientRecord::objects()
				.insert_with_executor(&mut *self.tx, &record)
				.await
				.map_err(failed)?;
		} else {
			ClientRecord::objects()
				.save_with_executor(&mut *self.tx, &record)
				.await
				.map_err(failed)?;
		}
		Ok(())
	}
	async fn remove_client(&mut self, id: uuid::Uuid) -> Result<()> {
		ClientRecord::objects()
			.delete_with_executor(&mut *self.tx, id)
			.await
			.map_err(failed)?;
		Ok(())
	}
	async fn begin_change(
		&mut self,
		id: uuid::Uuid,
		change: uuid::Uuid,
		retire: bool,
	) -> Result<ChangeStart> {
		let mut update = Query::update();
		update
			.table(Alias::new(ClientRecord::table_name()))
			.value(Alias::new("change_id"), change)
			.value_expr(Alias::new("change_until"), lease_end())
			.and_where(Expr::col("tenant").eq(Expr::value(self.tenant.as_str())))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::cust(
				"(change_until IS NULL OR change_until <= clock_timestamp())",
			));
		if retire {
			update
				.value(Alias::new("retiring"), true)
				.value(Alias::new("pinned_version"), None::<String>);
		} else {
			update.and_where(Expr::col("retiring").eq(Expr::value(false)));
		}
		if self.changed(&update).await? {
			return Ok(ChangeStart::Started);
		}
		Ok(if self.stored(id).await?.retiring && !retire {
			ChangeStart::Retiring
		} else {
			ChangeStart::Busy
		})
	}
	async fn extend_change(&mut self, id: uuid::Uuid, change: uuid::Uuid) -> Result<bool> {
		let mut update = Query::update();
		update
			.table(Alias::new(ClientRecord::table_name()))
			.value_expr(Alias::new("change_until"), lease_end())
			.and_where(Expr::col("tenant").eq(Expr::value(self.tenant.as_str())))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("change_id").eq(Expr::value(change)))
			.and_where(Expr::cust("change_until > clock_timestamp()"));
		self.changed(&update).await
	}
	async fn end_change(&mut self, id: uuid::Uuid, change: uuid::Uuid) -> Result<()> {
		let mut update = Query::update();
		update
			.table(Alias::new(ClientRecord::table_name()))
			.value(Alias::new("change_id"), None::<uuid::Uuid>)
			.value(
				Alias::new("change_until"),
				None::<chrono::DateTime<chrono::Utc>>,
			)
			.and_where(Expr::col("tenant").eq(Expr::value(self.tenant.as_str())))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("change_id").eq(Expr::value(change)));
		self.changed(&update).await.map(drop)
	}
	async fn ceiling(&mut self, resource: &str) -> Result<Option<ScopeCeiling>> {
		let row = CeilingRecord::objects()
			.filter(CeilingRecord::field_tenant().eq(&self.tenant))
			.filter(CeilingRecord::field_resource().eq(resource))
			.all_with_executor(&mut *self.tx)
			.await
			.map_err(failed)?
			.into_iter()
			.next();
		row.map(|row| Ok(serde_json::from_value(serde_json::to_value(row)?)?))
			.transpose()
	}
	async fn save_ceiling(&mut self, row: &ScopeCeiling, new: bool) -> Result<()> {
		if row.tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let record: CeilingRecord = serde_json::from_value(serde_json::to_value(row)?)?;
		if new {
			CeilingRecord::objects()
				.insert_with_executor(&mut *self.tx, &record)
				.await
				.map_err(failed)?;
		} else {
			CeilingRecord::objects()
				.save_with_executor(&mut *self.tx, &record)
				.await
				.map_err(failed)?;
		}
		Ok(())
	}
	async fn remove_ceiling(&mut self, resource: &str) -> Result<()> {
		// The pinned Manager delete binds only one primary-key column.
		// Keep both predicates in the ORM query, as Secret Store versions do.
		let query = CeilingRecord::objects()
			.filter(CeilingRecord::field_tenant().eq(&self.tenant))
			.filter(CeilingRecord::field_resource().eq(resource))
			.delete_query()
			.map_err(failed)?;
		let (sql, values) = query.build(PostgresQueryBuilder);
		self.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		Ok(())
	}
	async fn answer_setting(
		&mut self,
		request: uuid::Uuid,
		client: uuid::Uuid,
		subject: &str,
	) -> Result<()> {
		use crate::apps::execution::models::HumanRequest;
		let tx = &mut *self.tx;
		let row =
			HumanRequest::read_in(tx, request, false)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
		let row = HumanRequest::lock_setting(tx, request, row.run_id).await?;
		let form: aidash_domain::setting_requests::Form = serde_json::from_str(&row.prompt)?;
		if !matches!(form,aidash_domain::setting_requests::Form::Secret{oauth_client:Some(id),..} if id==client)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		HumanRequest::record_answer(
			tx,
			request,
			form.outcome("saved"),
			subject,
			Some(row.thread_id),
		)
		.await?;
		Ok(())
	}
}
