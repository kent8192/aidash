//! Validate and copy the complete set inside the caller's transaction.
use super::*;
use reinhardt::query::Func;

// The unique ordinal key, count and both bounds prove a contiguous stream.
// Check them before mutating either legacy table. Both inserts are local
// INSERT ... SELECT operations and never stream blobs or vectors through Rust.
pub(super) async fn adopt(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	build: Uuid,
	snapshot: Snapshot,
) -> Result<()> {
	#[derive(Deserialize)]
	struct Extent {
		input_id: Uuid,
		first: i64,
		last: i64,
		total: i64,
	}
	if !snapshot.ready() {
		return Err(changed());
	}
	let selected: Vec<_> = snapshot.complete.into_values().collect();
	for chunk in selected.chunks(10_000) {
		let ids = || chunk.iter().map(|(id, _)| Expr::value(*id));
		let extents = Query::select()
			.column(Alias::new("input_id"))
			.expr_as(Func::min(db::col("ordinal").into()), Alias::new("first"))
			.expr_as(Func::max(db::col("ordinal").into()), Alias::new("last"))
			.expr_as(Func::count(db::col("ordinal").into()), Alias::new("total"))
			.from(Alias::new(PARTS))
			.and_where(db::col("tenant").eq(Expr::value(tenant)))
			.and_where(db::col("input_id").is_in(ids()))
			.group_by_col(Alias::new("input_id"))
			.to_owned();
		let expected: BTreeMap<_, _> = chunk.iter().copied().collect();
		let actual = db::rows::<Extent>(tx, &extents).await?;
		if actual.len() != expected.len()
			|| actual.iter().any(|e| {
				e.first != 0 || e.last != e.total - 1 || expected.get(&e.input_id) != Some(&e.total)
			}) {
			return Err(changed());
		}
		let input = |name: &str| (Alias::new(INPUTS), Alias::new(name));
		let part = |name: &str| (Alias::new(PARTS), Alias::new(name));
		let content = ["tenant", "digest", "embedding_key"];
		let rows = Query::select()
			.column(part("id"))
			.columns(content.map(input))
			.columns(["ordinal", "start_line", "end_line", "body", "vector"].map(part))
			.from(Alias::new(PARTS))
			.inner_join(
				Alias::new(INPUTS),
				Expr::col(part("input_id")).equals(input("id")),
			)
			.and_where(Expr::col(part("tenant")).eq(tenant))
			.and_where(Expr::col(input("tenant")).eq(tenant))
			.and_where(Expr::col(input("build_id")).eq(Expr::value(build)))
			.and_where(Expr::col(input("id")).is_in(ids()))
			.order_by(input("digest"), Order::Asc)
			.order_by(input("embedding_key"), Order::Asc)
			.order_by(part("ordinal"), Order::Asc)
			.to_owned();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("drive_passages"))
			.columns(
				[
					"id",
					"tenant",
					"digest",
					"embedding_key",
					"ordinal",
					"start_line",
					"end_line",
					"body",
					"vector",
				]
				.map(Alias::new),
			)
			.from_subquery(rows)
			.on_conflict(
				OnConflict::columns(
					["tenant", "digest", "embedding_key", "ordinal"].map(Alias::new),
				)
				.update_columns(["start_line", "end_line", "body", "vector"].map(Alias::new))
				.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await?;
		let columns = ["id", "tenant", "digest", "embedding_key", "state", "reason"];
		let states = Query::select()
			.columns(columns.map(Alias::new))
			.from(Alias::new(INPUTS))
			.and_where(db::col("tenant").eq(Expr::value(tenant)))
			.and_where(db::col("build_id").eq(Expr::value(build)))
			.and_where(db::col("id").is_in(ids()))
			.order_by(Alias::new("digest"), Order::Asc)
			.order_by(Alias::new("embedding_key"), Order::Asc)
			.to_owned();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("drive_index_files"))
			.columns(columns.map(Alias::new))
			.from_subquery(states)
			.on_conflict(
				OnConflict::columns(content.map(Alias::new))
					.update_columns(["state", "reason"].map(Alias::new))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await?;
	}
	db::delete(tx, BUILDS, tenant, db::col("id").eq(Expr::value(build))).await
}
