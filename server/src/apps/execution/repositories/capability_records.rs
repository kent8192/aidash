//! Explicit conversion keeps native row codecs out of capability business state.
use crate::apps::execution::capabilities::serializers::records::Record as NativeRecord;
use crate::store::Store;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::capabilities::records::Record;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, QueryStatementBuilder as _,
};
use uuid::Uuid;

pub(super) async fn snapshot(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
	scope: &TenancyScope,
) -> crate::Result<Record> {
	let record: NativeRecord = crate::database::native::query_as(
		&super::sessions::select("core_records")
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.in_scope_with(outside, scope))
	.await?;
	Ok(domain(record))
}

pub(crate) fn domain(record: NativeRecord) -> Record {
	Record {
		id: record.id,
		tenant: record.tenant,
		owner: record.owner,
		area_id: record.area_id,
		kind: record.kind,
		state: record.state,
		revision: record.revision,
		data: record.data,
		expires_at: record.expires_at,
	}
}
pub(crate) fn native(record: &Record) -> NativeRecord {
	NativeRecord {
		id: record.id,
		tenant: record.tenant.clone(),
		owner: record.owner.clone(),
		area_id: record.area_id,
		kind: record.kind.clone(),
		state: record.state.clone(),
		revision: record.revision,
		data: record.data.clone(),
		expires_at: record.expires_at,
	}
}
