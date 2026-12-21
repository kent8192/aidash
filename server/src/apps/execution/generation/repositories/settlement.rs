//! Native settlement retains attempt serialization and atomic bounded refunds.
use crate::store::Store;
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::generation::settlement::{
		GenerationSettlementRepository, GenerationSettlementScope, GenerationSettlementSession,
	},
};
use aidash_domain::generation::{
	remote::{Attempt, Purpose, ReservedCharge},
	requests::Request,
};
use async_trait::async_trait;
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde_json::{Value, json};

use uuid::Uuid;

pub(crate) struct NativeSettlementRepository {
	pub store: Store,
	/// The Tenant scope of the requests this repository settles.
	pub scope: TenancyScope,
}
pub(crate) struct NativeSettlementScope<'a> {
	pub transaction: &'a mut crate::database::native::Transaction,
}
struct Session {
	transaction: crate::database::native::Transaction,
}
impl Session {
	fn scope(&mut self) -> NativeSettlementScope<'_> {
		NativeSettlementScope {
			transaction: &mut self.transaction,
		}
	}
}

#[async_trait]
impl GenerationSettlementRepository for NativeSettlementRepository {
	async fn begin(&self) -> Result<Box<dyn GenerationSettlementSession>> {
		Ok(Box::new(Session {
			transaction: self.store.pool.begin(&self.scope).await?,
		}))
	}
}
#[async_trait]
impl GenerationSettlementSession for Session {
	async fn commit(self: Box<Self>) -> Result<()> {
		self.transaction.commit().await?;
		Ok(())
	}
}
#[async_trait]
impl GenerationSettlementScope for Session {
	async fn lock_attempt(&mut self, attempt: Uuid, digest: &str) -> Result<Attempt> {
		self.scope().lock_attempt(attempt, digest).await
	}
	async fn reservations(&mut self, attempt: Uuid, digest: &str) -> Result<Vec<ReservedCharge>> {
		self.scope().reservations(attempt, digest).await
	}
	async fn record_usage(
		&mut self,
		id: Uuid,
		tokens: i64,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64> {
		self.scope()
			.record_usage(id, tokens, purpose, release_call)
			.await
	}
	async fn request(&mut self, id: Uuid) -> Result<Request> {
		self.scope().request(id).await
	}
	async fn refund_policy(
		&mut self,
		job: &Request,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64> {
		self.scope().refund_policy(job, purpose, release_call).await
	}
	async fn settle_reservation(
		&mut self,
		id: Uuid,
		attempt: Uuid,
		state: &str,
		reported: Option<i64>,
	) -> Result<()> {
		self.scope()
			.settle_reservation(id, attempt, state, reported)
			.await
	}
	async fn save_finalization(&mut self, attempt: Uuid, result: &Value) -> Result<()> {
		self.scope().save_finalization(attempt, result).await
	}
}

#[async_trait]
impl GenerationSettlementScope for NativeSettlementScope<'_> {
	async fn lock_attempt(&mut self, attempt: Uuid, digest: &str) -> Result<Attempt> {
		let tx = &mut *self.transaction;

		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("generation_remote_finalizations"))
				.columns(["attempt_id", "digest", "tenant"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(crate::database::scope::tenant())
						.to_owned(),
				)
				.on_conflict(
					OnConflict::column(Alias::new("attempt_id"))
						.do_nothing()
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.bind(attempt)
		.bind(digest)
		.execute(&mut **tx)
		.await?;
		let (saved_digest, result): (String, Option<Value>) = {
			let mut query = Query::select();
			query
				.columns(["digest", "result"].map(Alias::new))
				.from(Alias::new("generation_remote_finalizations"))
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)));
			let row = crate::database::lock_order::query_one(
				tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRemoteFinalizations,
				vec![crate::database::lock_order::LockKey::Uuid(attempt)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?;
			(row.try_get("digest")?, row.try_get("result")?)
		};
		Ok(Attempt {
			digest: saved_digest,
			result,
		})
	}
	async fn reservations(&mut self, attempt: Uuid, digest: &str) -> Result<Vec<ReservedCharge>> {
		let tx = &mut *self.transaction;
		let rows: Vec<(Uuid, String, Option<i64>)> = {
			let mut query = Query::select();
			query
				.columns(["request_id", "state", "reported_tokens"].map(Alias::new))
				.from(Alias::new("generation_remote_usage"))
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
				.and_where(Expr::col("digest").eq(Expr::value(digest.to_owned())))
				.order_by(Alias::new("request_id"), Order::Asc);
			crate::database::lock_order::query_all(
				tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRemoteUsage,
				vec![crate::database::lock_order::LockKey::Uuid(attempt)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
				None,
				None,
			)
			.await?
			.into_iter()
			.map(|row| {
				Ok((
					row.try_get("request_id")?,
					row.try_get("state")?,
					row.try_get("reported_tokens")?,
				))
			})
			.collect::<Result<Vec<_>>>()?
		};
		Ok(rows
			.into_iter()
			.map(|(request_id, state, reported_tokens)| ReservedCharge {
				request_id,
				state,
				reported_tokens,
			})
			.collect())
	}
	async fn record_usage(
		&mut self,
		id: Uuid,
		tokens: i64,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64> {
		let tx = &mut *self.transaction;

		let mut q = Query::update();
		q.table(Alias::new("generation_budgets"))
			.value_expr(Alias::new("used_tokens"), Expr::cust("used_tokens+$2"))
			.and_where(Expr::cust("request_id=$1"));
		if release_call && let Some((counter, _)) = counter(purpose) {
			q.value_expr(Alias::new(counter), Expr::cust(format!("{counter}-1")))
				.and_where(Expr::cust(format!("{counter}>0")));
		}
		let changed = crate::database::native::query(&q.to_string(PostgresQueryBuilder))
			.bind(id)
			.bind(tokens)
			.execute(&mut **tx)
			.await?;
		Ok(changed.rows_affected())
	}

	async fn request(&mut self, id: Uuid) -> Result<Request> {
		let tx = &mut *self.transaction;
		let job: Request = {
			let query_bind_1 = id;
			crate::database::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_requests"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **tx)
			.await?
		};
		Ok(job)
	}
	async fn refund_policy(
		&mut self,
		job: &Request,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64> {
		let tx = &mut *self.transaction;
		let mut q = Query::update();
		q.table(Alias::new("generation_policies"))
			.and_where(Expr::cust("tenant=$1 AND id=$2"));
		if release_call && let Some((_, limit)) = counter(purpose) {
			let allocation = match limit {
				"embedding_call_limit" => "allocated_embedding_calls",
				_ => unreachable!("only embedding has call allowances"),
			};
			q.value_expr(
				Alias::new(allocation),
				Expr::cust(format!("{allocation}-1")),
			)
			.and_where(Expr::cust(format!("{allocation}>0")));
		} else {
			return Ok(1);
		}
		let changed = crate::database::native::query(&q.to_string(PostgresQueryBuilder))
			.bind(&job.tenant)
			.bind(&job.policy_id)
			.execute(&mut **tx)
			.await?;
		Ok(changed.rows_affected())
	}

	async fn settle_reservation(
		&mut self,
		id: Uuid,
		attempt: Uuid,
		state: &str,
		reported: Option<i64>,
	) -> Result<()> {
		let tx = &mut *self.transaction;
		{
			let query_bind_1 = id;
			let query_bind_2 = attempt;
			let query_bind_3 = state;
			let query_bind_4 = reported;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_usage"))
					.value_expr(
						Alias::new("state"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("reported_tokens"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(request_id=? AND attempt_id=? AND state='RESERVED')".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};
		Ok(())
	}
	async fn save_finalization(&mut self, attempt: Uuid, result: &Value) -> Result<()> {
		let tx = &mut *self.transaction;
		{
			let query_bind_1 = attempt;
			let query_bind_2 = json!(result);
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_finalizations"))
					.value_expr(
						Alias::new("result"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};
		Ok(())
	}
}

pub(crate) fn counter(purpose: Purpose) -> Option<(&'static str, &'static str)> {
	match purpose {
		Purpose::Embedding => Some(("embedding_calls", "embedding_call_limit")),
		Purpose::Inference | Purpose::Summary | Purpose::Memory => None,
	}
}
