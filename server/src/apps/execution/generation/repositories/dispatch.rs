//! PostgreSQL dispatch CAS and Visibility Epochs preserve the query boundaries.
use crate::{database::visibility::VisibilityEpoch, federation::Federation, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::generation::dispatch::{
		DispatchVisibility, GenerationDispatchRepository, GenerationDispatchSettlement,
	},
};
use aidash_domain::generation::{
	dispatch::{FinalizeInput, Input, Record},
	remote::{Finalization, Reserved, Usage},
};
use async_trait::async_trait;
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::{Value, json};

use uuid::Uuid;

struct StoredDispatch {
	usage: Value,
	digest: String,
	peer_node: String,
	boundary: Value,
	state: aidash_domain::generation::lifecycle::DispatchState,
	finalization: Option<Value>,
	peer_finalized: bool,
}
crate::native_record!(StoredDispatch {
	usage,
	digest,
	peer_node,
	boundary,
	state,
	finalization,
	peer_finalized
});

impl From<StoredDispatch> for Record {
	fn from(row: StoredDispatch) -> Self {
		Self {
			usage: row.usage,
			digest: row.digest,
			peer_node: row.peer_node,
			boundary: row.boundary,
			state: row.state,
			finalization: row.finalization,
			peer_finalized: row.peer_finalized,
		}
	}
}

pub(crate) struct NativeDispatch {
	pub store: Store,
	/// The Tenant scope of the requests this repository settles.
	pub scope: TenancyScope,
}
pub(crate) struct NativeSettlement {
	pub runtime: Federation,
}
struct Visibility {
	store: Store,
	_visibility: VisibilityEpoch,
}

#[async_trait]
impl GenerationDispatchRepository for NativeDispatch {
	fn node_id(&self) -> &str {
		self.store.deployment.as_str()
	}
	async fn prepare(&self, input: &Input, peer: &str, digest: &str) -> Result<()> {
		let store = self.store.clone();
		let scope = self.scope.clone();
		let input = input.clone();
		let peer = peer.to_owned();
		let digest = digest.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						crate::database::native::query(&format!(
							"{} ON CONFLICT DO NOTHING",
							Query::insert()
								.into_table(Alias::new("generation_remote_dispatches"))
								.columns(
									[
										"attempt_id",
										"usage",
										"digest",
										"peer_node",
										"boundary",
										"tenant"
									]
									.map(Alias::new)
								)
								.from_subquery(
									Query::select()
										.expr(Expr::cust("$1"))
										.expr(Expr::cust("$2"))
										.expr(Expr::cust("$3"))
										.expr(Expr::cust("$4"))
										.expr(Expr::cust("$5"))
										.expr(crate::database::scope::tenant())
										.to_owned()
								)
								.to_owned()
								.to_string(PostgresQueryBuilder)
						))
						.bind(input.usage.attempt_id)
						.bind(json!(input.usage))
						.bind(&digest)
						.bind(&peer)
						.bind(&input.boundary)
						.execute(&mut **tx)
						.await?;
						let record: StoredDispatch = {
							let mut query =
Query::select()
									;
			query
				.column(Asterisk)
									.from(Alias::new("generation_remote_dispatches"))
									.and_where(Expr::col("attempt_id").eq(Expr::value(input.usage.attempt_id)));
			let row = crate::database::lock_order::query_one(tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRemoteDispatches, vec![crate::database::lock_order::LockKey::Uuid(input.usage.attempt_id)],
									crate::database::lock_order::LockMode::Share,
				None,
				query,
							)
							.await?;
			crate::database::native::Decode::decode(&row, &[])
							?
						};
						let record: Record = record.into();
						aidash_application::generation::dispatch::verify_prepared(
							&record, &input, &peer, &digest,
						)
						.map_err(crate::Error::from)?;
						Ok(())
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value
		.map_err(Into::into)
	}
	async fn record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
	) -> Result<Option<Record>> {
		let record: Option<StoredDispatch> = {
			let query_bind_1 = attempt;
			crate::database::native::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_remote_dispatches"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(self.store.pool.in_scope_with(outside, &self.scope))
			.await?
		};
		Ok(record.map(Into::into))
	}
	async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		input: &Input,
		reservations: &[Reserved],
	) -> Result<u64> {
		let changed = {
			let query_bind_1 = input.usage.attempt_id;
			let query_bind_2 = input.usage.digest()?;
			let query_bind_3 = json!(reservations);
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_dispatches"))
					.value(
						Alias::new("state"),
						aidash_domain::generation::lifecycle::DispatchState::Dispatched.as_str(),
					)
					.value_expr(
						Alias::new("reservations"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=? AND digest=? AND state='PREPARING')".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(self.store.pool.in_scope_with(outside, &self.scope))
			.await?
		};
		Ok(changed.rows_affected())
	}
	async fn finalize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
		from: aidash_domain::generation::lifecycle::DispatchState,
		state: aidash_domain::generation::lifecycle::DispatchState,
		value: &Value,
	) -> Result<u64> {
		let changed = {
			let query_bind_1 = attempt;
			let query_bind_2 = from.as_str();
			let query_bind_3 = state.as_str();
			let query_bind_4 = value;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_dispatches"))
					.value_expr(
						Alias::new("state"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("finalization"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=? AND state=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(self.store.pool.in_scope_with(outside, &self.scope))
			.await?
		};
		Ok(changed.rows_affected())
	}
	async fn begin_visibility(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<dyn DispatchVisibility>> {
		Ok(Box::new(Visibility {
			store: self.store.clone(),
			_visibility: VisibilityEpoch::begin_for(outside, &self.store, "dispatch").await?,
		}))
	}
	async fn mark_peer_finalized(
		&self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
	) -> Result<()> {
		{
			let query_bind_1 = attempt;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_dispatches"))
					.value(Alias::new("peer_finalized"), true)
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(self.store.pool.in_scope_with(outside, &self.scope))
			.await?
		};
		Ok(())
	}
}

/// Dispatch visibility sweeps stale and unfinalized dispatches of every
/// Tenant.
fn reconcile() -> TenancyScope {
	TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::GenerationReconcile,
	)
}

#[async_trait]
impl DispatchVisibility for Visibility {
	async fn terminal_record(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
	) -> Result<Option<Record>> {
		let record: Option<StoredDispatch> = {
			let query_bind_1 = attempt;
			crate::database::native::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_remote_dispatches"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=? AND state IN ('ABORTED','SETTLED'))".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(self.store.pool.in_scope_with(outside, &reconcile()))
			.await?
		};
		Ok(record.map(Into::into))
	}
	async fn abort_stale_preparations(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		crate::database::native::query(
			&Query::update()
				.table(Alias::new("generation_remote_dispatches"))
				.value(Alias::new("state"), "ABORTED")
				.value_expr(
					Alias::new("finalization"),
					Expr::cust("'{\"state\":\"aborted\"}'::jsonb"),
				)
				.and_where(Expr::cust(
					"state='PREPARING' AND created_at < CLOCK_TIMESTAMP()-INTERVAL '120 seconds'",
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(self.store.pool.in_scope_with(outside, &reconcile()))
		.await?;
		Ok(())
	}
	async fn pending(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<Vec<Uuid>> {
		let ids: Vec<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("attempt_id"))
				.from(Alias::new("generation_remote_dispatches"))
				.and_where(Expr::cust(
					"state IN ('ABORTED','SETTLED') AND NOT peer_finalized",
				))
				.order_by(Alias::new("created_at"), reinhardt::query::Order::Asc)
				.limit(16)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(self.store.pool.in_scope_with(outside, &reconcile()))
		.await?;
		Ok(ids)
	}
}

#[async_trait]
impl GenerationDispatchSettlement for NativeSettlement {
	async fn local(
		&self,
		outside: &mut aidash_application::OutsideTx,
		usage: &Usage,
		result: &Finalization,
	) -> Result<()> {
		crate::generation::remote::finalize(outside, &self.runtime.store, usage, result)
			.await
			.map_err(Into::into)
	}
	async fn peer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		node: &str,
		input: &FinalizeInput,
	) -> Result<bool> {
		let sender = crate::authorization::peer::usage_sender(
			outside,
			&self.runtime,
			input.usage.admission_id,
			input.usage.grant_id,
			node,
		)
		.await?;
		crate::authorization::peer::authority_request(
			&self.runtime,
			&sender,
			node,
			"/scoped/usage/finalize",
			&json!(input),
		)
		.await
		.map_err(Into::into)
	}
}
