//! Tenant-serialized OAuth Client and ceiling persistence through Reinhardt.
use super::super::models::oauth_clients::{
	OAuthClient as ClientRecord, ScopeCeiling as CeilingRecord,
};
use aidash_application::{
	Error, OutsideTx, Result,
	oauth_clients::{Repository, Scope, ScopeCeiling},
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
	query::{Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr},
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
impl Repository for NativeRepository {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		tenant: &'o str,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn Scope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.pool;
		Box::pin(async move {
			let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
			let tenant_owned = tenant.to_owned();
			pool.scoped_boxed(outside, &scope, move |tx, _within| {
				Box::pin(async move {
					let (sql, values) = Query::select()
						.expr(SimpleExpr::FunctionCall(
							"pg_advisory_xact_lock".into_iden(),
							vec![SimpleExpr::FunctionCall(
								"hashtextextended".into_iden(),
								vec![
									Expr::value(tenant_owned.as_str()).into(),
									Expr::value(554_002_i64).into(),
								],
							)],
						))
						.build(PostgresQueryBuilder);
					tx.as_mut()
						.execute(&sql, convert_values(values))
						.await
						.map_err(crate::Error::from)?;
					let mut scope = NativeScope {
						tx: tx.as_mut(),
						tenant: tenant_owned,
					};
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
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
			return Err(Error::Forbidden);
		}
		let record: ClientRecord = serde_json::from_value(serde_json::to_value(row)?)?;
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
			return Err(Error::Forbidden);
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
		let row = HumanRequest::read_in(tx, request, false)
			.await?
			.ok_or(Error::Forbidden)?;
		let row = HumanRequest::lock_setting(tx, request, row.run_id).await?;
		let form: aidash_domain::setting_requests::Form = serde_json::from_str(&row.prompt)?;
		if !matches!(form,aidash_domain::setting_requests::Form::Secret{oauth_client:Some(id),..} if id==client)
		{
			return Err(Error::Forbidden);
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
