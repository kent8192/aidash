//! Saved Site Sign-in metadata (ADR 0164). One person's scope serializes saves,
//! deletions and loads of that person across processes.
use super::super::models::site_signins::SiteSignin as Record;
use aidash_application::{
	Error, Result,
	site_signins::{Repository, Scope},
	tenancy::TenancyScope,
};
use aidash_domain::site_signins::SiteSignin;
use async_trait::async_trait;
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	query::{Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr},
};
use uuid::Uuid;

/// Advisory lock namespace of one person's Saved Site Sign-ins.
const LOCK_NAMESPACE: i64 = 1_183_001;

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
}
struct NativeScope {
	tx: Box<dyn TransactionExecutor>,
	tenant: String,
	subject: String,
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
async fn lock(tx: &mut dyn TransactionExecutor, key: String) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_advisory_xact_lock".into_iden(),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(key).into(), Expr::value(LOCK_NAMESPACE).into()],
			)],
		))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?;
	Ok(())
}
#[async_trait]
impl Repository for NativeRepository {
	async fn begin(&self, tenant: &str, subject: &str) -> Result<Box<dyn Scope>> {
		let mut tx = self
			.pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?
			.into_executor()
			.await?;
		lock(
			tx.as_mut(),
			serde_json::json!([tenant, subject]).to_string(),
		)
		.await?;
		Ok(Box::new(NativeScope {
			tx,
			tenant: tenant.into(),
			subject: subject.into(),
		}))
	}
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let scope = TenancyScope::tenant(&tenant)?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					let mut subjects: Vec<_> = Record::objects()
						.filter(Record::field_tenant().eq(tenant.as_str()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)?
						.into_iter()
						.map(|r| r.subject)
						.collect();
					subjects.sort();
					subjects.dedup();
					Ok(subjects)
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
impl Scope for NativeScope {
	async fn list(&mut self) -> Result<Vec<SiteSignin>> {
		Ok(Record::objects()
			.filter(Record::field_tenant().eq(self.tenant.clone()))
			.filter(Record::field_subject().eq(self.subject.clone()))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(framework)?
			.into_iter()
			.map(contract)
			.collect())
	}
	async fn upsert(&mut self, row: &SiteSignin) -> Result<()> {
		if row.tenant != self.tenant || row.subject != self.subject {
			return Err(Error::Forbidden);
		}
		let exists = self.list().await?.iter().any(|r| r.id == row.id);
		let record = Record::build()
			.id(row.id)
			.tenant(row.tenant.clone())
			.subject(row.subject.clone())
			.domain(row.domain.clone())
			.secret_resource(row.secret_resource.clone())
			.pinned_version(row.pinned_version.clone())
			.size_bytes(row.size_bytes)
			.saved_at(row.saved_at)
			.finish();
		if exists {
			Record::objects()
				.save_with_executor(self.tx.as_mut(), &record)
				.await
				.map_err(framework)?;
		} else {
			Record::objects()
				.insert_with_executor(self.tx.as_mut(), &record)
				.await
				.map_err(framework)?;
		}
		Ok(())
	}
	async fn remove(&mut self, id: Uuid) -> Result<()> {
		if !self.list().await?.iter().any(|r| r.id == id) {
			return Err(Error::Forbidden);
		}
		Record::objects()
			.delete_with_executor(self.tx.as_mut(), id)
			.await
			.map_err(framework)?;
		Ok(())
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		Ok(self.tx.commit().await.map_err(crate::Error::from)?)
	}
}
