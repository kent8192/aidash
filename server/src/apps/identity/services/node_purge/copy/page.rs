//! Keyset pagination over each table's real (possibly composite) primary key.
//! PostgreSQL decodes the last row back into native key types. No conversion
//! through a client-side integer, timestamp or collation is involved.
use super::*;
use reinhardt::query::Order;

pub(super) struct Pages {
	table: &'static str,
	predicate: SimpleExpr,
	pub(super) keys: Vec<String>,
	after: Option<String>,
}

impl Pages {
	pub(super) async fn new(
		tx: &mut dyn TransactionExecutor,
		table: &'static str,
		predicate: SimpleExpr,
	) -> Result<Self> {
		let (sql, values) = Query::select()
			.expr_as(Expr::cust("attname::text"), Alias::new("key"))
			.from(Alias::new("pg_constraint"))
			.inner_join(
				Alias::new("pg_attribute"),
				Expr::col("attrelid").eq(Expr::col("conrelid")),
			)
			.and_where(Expr::cust_with_values(
				"conrelid = ?::regclass",
				[Expr::value(format!("public.{table}"))],
			))
			.and_where(Expr::col("contype").eq("p"))
			.and_where(Expr::cust("attnum = ANY(conkey)"))
			.order_by_expr(Expr::cust("array_position(conkey, attnum)"), Order::Asc)
			.build(PostgresQueryBuilder);
		let mut keys = Vec::new();
		for row in tx.fetch_all(&sql, convert_values(values)).await? {
			keys.push(
				row.get::<String>("key")
					.map_err(reinhardt::core::exception::Error::from)?,
			);
		}
		Ok(Self {
			table,
			predicate,
			keys,
			after: None,
		})
	}

	pub(super) async fn next(&mut self, tx: &mut dyn TransactionExecutor) -> Result<Vec<String>> {
		let table = super::stage::identifier(self.table);
		let mut query = Query::select();
		query
			.expr_as(
				Expr::cust(format!("to_jsonb({table})::text")),
				Alias::new("payload"),
			)
			.from(Alias::new(self.table))
			.and_where(self.predicate.clone())
			.limit(64);
		for key in &self.keys {
			query.order_by(Alias::new(key), Order::Asc);
		}
		if let Some(last) = self.after.take() {
			let columns = self.keys.iter().map(|k| Expr::col(Alias::new(k)));
			let previous = self.keys.iter().map(|k| {
				Expr::cust_with_values(
					format!(
						"(jsonb_populate_record(NULL::public.{table}, ?::jsonb)).{}",
						super::stage::identifier(k)
					),
					[Expr::value(last.clone())],
				)
			});
			query.and_where(Expr::tuple(columns).gt(Expr::tuple(previous)));
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		let mut page = Vec::new();
		for row in tx.fetch_all(&sql, convert_values(values)).await? {
			page.push(
				row.get::<String>("payload")
					.map_err(reinhardt::core::exception::Error::from)?,
			);
		}
		if !page.is_empty() && self.keys.is_empty() {
			return Err(Error::Conflict(format!(
				"no primary key for Cell copy of {}",
				self.table
			)));
		}
		self.after = page.last().cloned();
		Ok(page)
	}
}
