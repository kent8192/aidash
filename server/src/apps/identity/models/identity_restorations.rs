//! Restorations of an External Identity in the common authentication service
//! that no recheck of the administrator's grant has confirmed yet (ADR 0234).
use super::database_time;
use crate::{Error, Result, database::native::Pool};
use aidash_application::tenancy::TenancyScope;
use chrono::{DateTime, Utc};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, OrmExecutor, execution::convert_values, query::FieldAssignment},
	},
	model,
	query::{Alias, IntoValue, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The call to the authentication service ends within its three second
/// timeouts. What is unsettled after this belongs to a request that stopped.
const SETTLE_AFTER_SECONDS: i64 = 60;
const SETTLE_LIMIT: usize = 25;

#[model(app_label = "identity", table_name = "identity_restorations")]
#[derive(Serialize, Deserialize)]
pub struct IdentityRestoration {
	#[field(primary_key = true)]
	pub identity_id: Uuid,
	#[field]
	pub restoration_id: Uuid,
	/// Nothing confirms the restoration any more: only its withdrawal is left.
	#[field]
	pub withdrawing: bool,
	/// When a sweep withdraws the restoration, or tries that again.
	#[field]
	pub settle_at: DateTime<Utc>,
}
impl IdentityRestoration {
	/// Records a restoration in the transaction that checked its administrator.
	/// An identity has one at a time, so that a withdrawal cannot undo another
	/// administrator's.
	pub(crate) async fn begin<E: OrmExecutor + TransactionExecutor>(
		tx: &mut E,
		identity: Uuid,
	) -> Result<Uuid> {
		let restoration = Uuid::now_v7();
		let settle_at = database_time(tx).await? + chrono::Duration::seconds(SETTLE_AFTER_SECONDS);
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(["identity_id", "restoration_id", "withdrawing", "settle_at"].map(Alias::new))
			.values_panic([
				IntoValue::into_value(identity),
				IntoValue::into_value(restoration),
				IntoValue::into_value(false),
				IntoValue::into_value(settle_at),
			])
			.on_conflict(
				OnConflict::column(Alias::new("identity_id"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		let inserted = TransactionExecutor::execute(tx, &sql, convert_values(values))
			.await?
			.rows_affected;
		if inserted == 1 {
			Ok(restoration)
		} else {
			Err(Error::Conflict(
				"another restoration of this identity is being settled; try again in a minute"
					.into(),
			))
		}
	}

	/// Ends the restoration as confirmed, in the transaction that checked its
	/// administrator again. Refused once its withdrawal began.
	pub(crate) async fn confirm<E: OrmExecutor>(
		tx: &mut E,
		identity: Uuid,
		restoration: Uuid,
	) -> Result<()> {
		let confirmed = Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter(Self::field_restoration_id().eq(restoration))
			.filter(Self::field_withdrawing().eq(false))
			.delete_with_conn(tx)
			.await?;
		if confirmed == 1 {
			Ok(())
		} else {
			Err(Error::Conflict(
				"this restoration took too long and was withdrawn".into(),
			))
		}
	}

	/// Refuses a later confirmation. Returns whether the withdrawal is still to
	/// be made.
	pub(crate) async fn withdraw(
		outside: &mut aidash_application::OutsideTx,
		pool: &Pool,
		identity: Uuid,
		restoration: Uuid,
	) -> Result<bool> {
		pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let settle_at =
				database_time(tx).await? + chrono::Duration::seconds(SETTLE_AFTER_SECONDS);
			let assignments: Vec<FieldAssignment> = vec![
				(Self::field_withdrawing(), true).into(),
				(Self::field_settle_at(), settle_at).into(),
			];
			let changed = Self::objects()
				.filter(Self::field_identity_id().eq(identity))
				.filter(Self::field_restoration_id().eq(restoration))
				.update_fields_with_conn(tx, assignments)
				.await?;
			Ok(changed == 1)
		})
		.await
	}

	/// The authentication service has withdrawn it for good.
	pub(crate) async fn withdrawn(
		outside: &mut aidash_application::OutsideTx,
		pool: &Pool,
		identity: Uuid,
		restoration: Uuid,
	) -> Result<()> {
		pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			Self::objects()
				.filter(Self::field_identity_id().eq(identity))
				.filter(Self::field_restoration_id().eq(restoration))
				.delete_with_conn(tx)
				.await?;
			Ok(())
		})
		.await
	}

	/// Restorations whose request stopped before it settled them.
	pub(crate) async fn unsettled(
		outside: &mut aidash_application::OutsideTx,
		pool: &Pool,
	) -> Result<Vec<Self>> {
		pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let now = database_time(tx).await?;
			Ok(Self::objects()
				.filter(Self::field_settle_at().lte(now))
				.order_by(&["settle_at"])
				.limit(SETTLE_LIMIT)
				.all_with_db(tx)
				.await?)
		})
		.await
	}
}
