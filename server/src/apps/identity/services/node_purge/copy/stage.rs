//! Offline snapshot transfer. Source rows are streamed into transaction-local
//! staging on the destination. Restore parents first, in one transaction.
//! Ordinary business triggers must not re-enqueue already recorded events.
//! Every FK is validated before the destination can commit.
use super::{Owners, page::Pages, selection};
use crate::{Error, Result};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeMap;

pub(super) fn identifier(name: &str) -> String {
	format!("\"{}\"", name.replace('"', "\"\""))
}

// Reinhardt has no CREATE TEMP TABLE ... ON COMMIT DROP operation. The
// transaction must discard payloads before this connection returns to the pool.
async fn create_stage(tx: &mut dyn TransactionExecutor, stage: &str) -> Result<()> {
	tx.execute(
		&format!("CREATE TEMP TABLE {stage} (payload text NOT NULL) ON COMMIT DROP"),
		vec![],
	)
	.await?;
	Ok(())
}

pub(super) async fn transfer(
	source: &mut dyn TransactionExecutor,
	target: &mut dyn TransactionExecutor,
	owner: &Owners<'_>,
	previous: Option<&Owners<'_>>,
) -> Result<()> {
	if let Some(previous) = previous {
		// Never cascade a refresh into a sibling's data.
		super::rows::validate(target, previous).await?;
	}
	let mut inserts = BTreeMap::new();
	let mut restore_triggers = Vec::new();
	let mut sequences = Vec::new();
	for descriptor in crate::bootstrap::build::current().tables() {
		let table = descriptor.name;
		let Some(predicate) = selection(table, owner)? else {
			continue;
		};
		let name = identifier(table);
		let stage = identifier(&format!("stage_{table}"));
		let mut pages = Pages::new(source, table, predicate).await?;
		let mut nonempty = false;
		loop {
			let page = pages.next(source).await?;
			if page.is_empty() {
				break;
			}
			if !nonempty {
				create_stage(target, &stage).await?;
				nonempty = true;
			}
			let mut append = Query::insert();
			append
				.into_table(Alias::new(format!("stage_{table}")))
				.columns([Alias::new("payload")]);
			for payload in page {
				append.values_panic([payload]);
			}
			let (sql, values) = append.build(PostgresQueryBuilder);
			target.execute(&sql, convert_values(values)).await?;
		}
		if !nonempty {
			let Some(previous) = previous else {
				continue;
			};
			let prior = selection(table, previous)?.expect("same table selection");
			if super::digest(target, table, prior).await?.rows == 0 {
				continue;
			}
			// This table became empty between staging and the final snapshot.
			create_stage(target, &stage).await?;
		}
		// A row-locking query also takes a relation lock, excluding concurrent
		// table rewrites while we inspect the trigger metadata. The first ALTER
		// below holds the stronger DDL lock until commit.
		let lock = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new(table))
			.limit(0)
			.to_owned();
		let resource = crate::database::lock_order::LockResource::from_table(table)
			.unwrap_or(crate::database::lock_order::LockResource::Nodes);
		// The tables come in descriptor order. This reads no row, so a late one
		// is never refused for a row lock.
		let keys = vec![crate::database::lock_order::LockKey::All];
		let behavior = crate::database::lock_order::late_in(target, resource, &keys).await?;
		crate::database::lock_order::query_all(
			target,
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			lock,
			None,
			None,
		)
		.await?;
		let relation =
			|| Expr::cust_with_values("?::regclass", [Expr::value(format!("public.{table}"))]);
		let catalog = Query::select()
			.expr_as(Expr::cust("tgname::text"), Alias::new("trigger"))
			.from(Alias::new("pg_trigger"))
			.and_where(Expr::col("tgrelid").eq(relation()))
			.and_where(Expr::col("tgisinternal").eq(false))
			.and_where(Expr::col("tgenabled").eq("O"))
			.and_where(Expr::col("tgname").ne("atomic_write_guard"))
			.to_string(PostgresQueryBuilder);
		// PostgreSQL trigger mode DDL is outside Reinhardt's schema operations.
		for row in target.fetch_all(&catalog, vec![]).await? {
			let trigger = identifier(
				&row.get::<String>("trigger")
					.map_err(reinhardt::core::exception::Error::from)?,
			);
			target
				.execute(
					&format!("ALTER TABLE public.{name} DISABLE TRIGGER {trigger}"),
					vec![],
				)
				.await?;
			restore_triggers.push(format!(
				"ALTER TABLE public.{name} ENABLE TRIGGER {trigger}"
			));
		}
		let catalog = Query::select()
			.expr_as(Expr::cust("attname::text"), Alias::new("col"))
			.expr_as(Expr::cust("relname::text"), Alias::new("seq"))
			.from(Alias::new("pg_attribute"))
			.left_join(
				Alias::new("pg_class"),
				Expr::col(("pg_class", "oid")).eq(Expr::cust_with_values(
					"pg_get_serial_sequence(?, attname)::regclass",
					[Expr::value(format!("public.{table}"))],
				)),
			)
			.and_where(Expr::col("attrelid").eq(relation()))
			.and_where(Expr::col("attnum").gt(0))
			.and_where(Expr::col("attisdropped").eq(false))
			.and_where(Expr::col("attgenerated").eq(""))
			.order_by("attnum", Order::Asc)
			.to_string(PostgresQueryBuilder);
		let mut cols = Vec::new();
		let mut select = Query::select();
		for row in target.fetch_all(&catalog, vec![]).await? {
			let col = row
				.get::<String>("col")
				.map_err(reinhardt::core::exception::Error::from)?;
			if let Some(seq) =
				reinhardt::db::orm::QueryRow::from_backend_row(row).get::<String>("seq")
			{
				sequences.push((table, col.clone(), seq));
			}
			select.expr(Expr::cust(format!(
				"(jsonb_populate_record(NULL::public.{name}, payload::jsonb)).{}",
				identifier(&col)
			)));
			cols.push(Alias::new(col));
		}
		select.from((Alias::new("pg_temp"), Alias::new(format!("stage_{table}"))));
		let mut insert = Query::insert();
		if previous.is_some() && table == "nodes" {
			// Preserve the root and its references during catch-up.
			insert.on_conflict(
				reinhardt::query::OnConflict::columns(["tenant", "name"].map(Alias::new))
					.update_columns(cols.clone()),
			);
		}
		insert
			.into_table((Alias::new("public"), Alias::new(table)))
			.columns(cols)
			.overriding_system_value()
			.from_subquery(select);
		inserts.insert(table, insert.to_string(PostgresQueryBuilder));
	}
	if inserts.is_empty() {
		return Err(Error::NotFound("source Node".into()));
	}
	let order = restore_order(target, &inserts).await?;
	if let Some(previous) = previous {
		clear_previous(target, &order.tables, previous).await?;
	}
	for table in order.tables {
		target.execute(&inserts[table], vec![]).await?;
	}
	for ddl in order.validate {
		target.execute(&ddl, vec![]).await?;
	}
	for ddl in restore_triggers {
		target.execute(&ddl, vec![]).await?;
	}
	for (table, col, seq) in sequences {
		// Sequence values include reservations even for purged rows.
		let last = Query::select()
			.expr_as(Expr::cust("last_value::bigint"), Alias::new("value"))
			.from((Alias::new("public"), Alias::new(&seq)))
			.to_string(PostgresQueryBuilder);
		let source_high = high(source, &last).await?;
		let target_sequence = high(target, &last).await?;
		let max = Query::select()
			.expr_as(
				// Catch-up can remove the last staged row. The sequence
				// itself still records reservations even when MAX is NULL.
				Func::coalesce(vec![
					Func::max(Expr::col(Alias::new(&col)).cast_as(Alias::new("int8"))),
					Expr::value(0_i64).into(),
				]),
				Alias::new("value"),
			)
			.from((Alias::new("public"), Alias::new(table)))
			.to_string(PostgresQueryBuilder);
		let target_high = high(target, &max).await?.max(target_sequence);
		let next = source_high
			.max(target_high)
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Cell sequence exhausted".into()))?;
		let restart = Query::alter_sequence()
			.schema(Alias::new("public"))
			.name(Alias::new(seq))
			.restart(Some(next))
			.to_string(PostgresQueryBuilder);
		target.execute(&restart, vec![]).await?;
	}
	Ok(())
}

/// Ownership may follow a logical link without a database FK. For instance,
/// deleting task_executions first hides its run_activations from the selector.
/// Capture the locked rows before deleting any parent, within this transaction.
async fn clear_previous(
	target: &mut dyn TransactionExecutor,
	tables: &[&'static str],
	previous: &Owners<'_>,
) -> Result<()> {
	// Reinhardt has no CREATE TEMP TABLE ... ON COMMIT DROP for PostgreSQL tids.
	target.execute(
		"CREATE TEMP TABLE prior_node_rows (relation text, location tid, PRIMARY KEY (relation, location)) ON COMMIT DROP",
		vec![],
	).await?;
	let mut lock_tables: Vec<&'static str> =
		tables.iter().copied().filter(|t| *t != "nodes").collect();
	lock_tables.sort_by_key(|table| {
		(
			crate::database::lock_order::LockResource::from_table(table)
				.map_or(u16::MAX, |resource| resource.rank().0),
			*table,
		)
	});
	for table in lock_tables {
		let mut prior = Query::select();
		prior
			.expr(Expr::value(table))
			.column("ctid")
			.from(Alias::new(table))
			.and_where(selection(table, previous)?.expect("same table selection"));
		let resource = crate::database::lock_order::LockResource::from_table(table)
			.unwrap_or(crate::database::lock_order::LockResource::Nodes);
		crate::database::lock_order::queries::lock_cte(
			&mut prior,
			crate::database::lock_order::LockMode::Update,
		);
		let (sql, values) = Query::insert()
			.into_table(("pg_temp", "prior_node_rows"))
			.columns(["relation", "location"])
			.from_subquery(prior)
			.build(PostgresQueryBuilder);
		crate::database::lock_order::queries::query_cte_all(
			target,
			vec![(
				resource,
				crate::database::lock_order::LockKey::All,
				crate::database::lock_order::LockMode::Update,
			)],
			&sql,
			values,
		)
		.await?;
	}
	for &table in tables.iter().rev() {
		if table == "nodes" {
			continue;
		}
		let mut prior = Query::select();
		prior
			.column("location")
			.from(("pg_temp", "prior_node_rows"))
			.and_where(Expr::col("relation").eq(table));
		let (sql, values) = Query::delete()
			.from_table(Alias::new(table))
			.and_where(Expr::col("tenant").eq(previous.tenant))
			.and_where(Expr::col("ctid").in_subquery(prior))
			.build(PostgresQueryBuilder);
		target.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

async fn high(tx: &mut dyn TransactionExecutor, query: &str) -> Result<i64> {
	Ok(tx
		.fetch_one(query, vec![])
		.await?
		.get::<i64>("value")
		.map_err(reinhardt::core::exception::Error::from)?)
}

struct RestoreOrder {
	tables: Vec<&'static str>,
	validate: Vec<String>,
}

/// Self references work within one INSERT. For cross-table cycles only, hold
/// the table DDL locks and recreate the closing FK with full validation inside
/// the same transaction. Reinhardt cannot round-trip PostgreSQL constraint
/// definitions (including match type, actions and deferrability) as schema DDL.
async fn restore_order(
	tx: &mut dyn TransactionExecutor,
	inserts: &BTreeMap<&'static str, String>,
) -> Result<RestoreOrder> {
	let mut pending = BTreeMap::new();
	for &table in inserts.keys() {
		let sql = Query::select()
			.expr_as(Expr::cust("relname::text"), Alias::new("parent"))
			.expr_as(Expr::cust("conname::text"), Alias::new("constraint_name"))
			.expr_as(
				Expr::cust("pg_get_constraintdef(pg_constraint.oid)"),
				Alias::new("definition"),
			)
			.column(Alias::new("convalidated"))
			.from(Alias::new("pg_constraint"))
			.inner_join(
				Alias::new("pg_class"),
				Expr::col(("pg_class", "oid")).eq(Expr::col("confrelid")),
			)
			.and_where(Expr::cust_with_values(
				"conrelid = ?::regclass",
				[Expr::value(format!("public.{table}"))],
			))
			.and_where(Expr::col("contype").eq("f"))
			.to_string(PostgresQueryBuilder);
		let mut edges = Vec::new();
		for row in tx.fetch_all(&sql, vec![]).await? {
			let get = |field| {
				row.get::<String>(field)
					.map_err(reinhardt::core::exception::Error::from)
			};
			let parent = get("parent")?;
			if parent != table && inserts.contains_key(parent.as_str()) {
				edges.push((
					parent,
					get("constraint_name")?,
					get("definition")?,
					row.get::<bool>("convalidated")
						.map_err(reinhardt::core::exception::Error::from)?,
				));
			}
		}
		pending.insert(table, edges);
	}
	let mut tables = Vec::new();
	let mut validate = Vec::new();
	while let Some((&table, _)) = pending.iter().min_by_key(|(_, edges)| {
		edges
			.iter()
			.filter(|(parent, ..)| pending.contains_key(parent.as_str()))
			.count()
	}) {
		for (parent, constraint, definition, valid) in pending.remove(table).unwrap() {
			if !pending.contains_key(parent.as_str()) {
				continue;
			}
			if !valid {
				return Err(Error::Conflict(
					"unvalidated FK in Node restore cycle".into(),
				));
			}
			let alter = format!("ALTER TABLE public.{}", identifier(table));
			let key = identifier(&constraint);
			tx.execute(&format!("{alter} DROP CONSTRAINT {key}"), vec![])
				.await?;
			validate.push(format!("{alter} ADD CONSTRAINT {key} {definition}"));
		}
		tables.push(table);
	}
	Ok(RestoreOrder { tables, validate })
}
