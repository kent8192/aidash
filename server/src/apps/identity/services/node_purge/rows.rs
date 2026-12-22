//! Locked row snapshots and FK ownership validation. Never delete through a
//! guessed node column, and never let CASCADE cross the selected owner set.
use super::*;
use crate::database::classification::node::Ownership;
use reinhardt::query::{JoinType, SimpleExpr};
use std::collections::BTreeMap;

pub(super) async fn coverage(tx: &mut dyn TransactionExecutor) -> Result<()> {
	let (sql, values) = Query::select()
		.expr_as(
			selectors::col("pg_class", "relname").cast_as(Alias::new("text")),
			Alias::new("relname"),
		)
		.from(Alias::new("pg_class"))
		.join(
			JoinType::InnerJoin,
			Alias::new("pg_namespace"),
			selectors::col("pg_namespace", "oid").eq(selectors::col("pg_class", "relnamespace")),
		)
		.and_where(selectors::col("pg_namespace", "nspname").eq(Expr::value("public")))
		.and_where(selectors::col("pg_class", "relkind").is_in(["r", "p"]))
		.build(PostgresQueryBuilder);
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		classification::node::ownership(
			&row.get::<String>("relname")
				.map_err(reinhardt::core::exception::Error::from)?,
		)?;
	}
	for table in crate::bootstrap::build::current().tables() {
		classification::node::ownership(table.name)?;
	}
	Ok(())
}
fn tables() -> impl Iterator<Item = &'static str> {
	crate::bootstrap::build::current()
		.tables()
		.filter(|table| {
			classification::node::ownership(table.name).is_ok_and(|owner| {
				!matches!(
					owner,
					Ownership::Shared | Ownership::Recovery | Ownership::Audit | Ownership::Objects
				)
			})
		})
		.map(|table| table.name)
}

/// Check every inbound FK before unlinking files. A surviving sibling mapping
/// into a target credential, or an unexpected CASCADE, blocks the purge.
pub(super) async fn validate(tx: &mut dyn TransactionExecutor, owners: &Owners<'_>) -> Result<()> {
	coverage(tx).await?;
	let selected = tables().collect::<Vec<_>>();
	for reference in purge::references(tx).await? {
		if !selected.contains(&reference.parent.as_str()) {
			continue;
		}
		let parent = &reference.parent;
		let child = &reference.child;
		let mut query = Query::select();
		query
			.expr(Expr::value(1_i32))
			.from_as(Alias::new(child), Alias::new("node_purge_child"));
		let mut linked: SimpleExpr = Expr::value(true).into();
		for (child_col, parent_col) in reference.columns.iter().zip(&reference.parent_columns) {
			linked = linked.and(
				selectors::col("node_purge_child", child_col)
					.eq(selectors::col(parent, parent_col)),
			);
		}
		query.and_where(Expr::exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new(parent))
				.and_where(owners.predicate(parent)?)
				.and_where(linked)
				.to_owned(),
		));
		// NULL owner predicates must count as surviving; IS NOT TRUE also covers
		// nullable thread/area links without weakening a cross-owner guard.
		query
			.and_where(selectors::not_true(
				owners.predicate_at(child, "node_purge_child")?,
			))
			.limit(1);
		let (sql, values) = query.build(PostgresQueryBuilder);
		if tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.is_some()
		{
			return Err(Error::Conflict(
				if child == "memory_remote_reads" && parent == "memory_units" {
					"Node purge blocked by a surviving memory read retaining a target Unit; release requires the read owner authorized lifecycle".into()
				} else {
					format!(
						"Node purge blocked by a surviving {child} reference to {parent}; erasure requires the surviving owner authorized lifecycle"
					)
				},
			));
		}
		if reference.cascades || reference.updates_child {
			let same_tenant = reference
				.columns
				.iter()
				.zip(&reference.parent_columns)
				.any(|(a, b)| a == "tenant" && b == "tenant");
			if !same_tenant || reference.updates_child {
				let (sql, values) = Query::select()
					.expr(Expr::value(1_i32))
					.from(Alias::new(parent))
					.and_where(owners.predicate(parent)?)
					.limit(1)
					.build(PostgresQueryBuilder);
				if tx
					.fetch_optional(&sql, convert_values(values))
					.await?
					.is_some()
				{
					return Err(Error::Conflict(format!(
						"Node purge cannot prove the {child} to {parent} delete action is owner confined"
					)));
				}
			}
		}
	}
	Ok(())
}

pub(super) async fn erase(tx: &mut dyn TransactionExecutor, owners: &Owners<'_>) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	// Lock all doomed tables in strict ascending ADR 0231 rank order so tasks (1690),
	// semantic_entries (2760), memory_units (2800), and all other owned tables
	// never invert. Perform dependency clearing (1690) and receipt invalidation
	// (2760, 2800) before taking CTID snapshots of downstream journal tables.
	//
	// The purge holds its deletion row (210) from the first statement of the step
	// to keep a restore out. The registration tables (190, 200) and rows this step
	// has locked by UUID therefore come late: they are taken with NOWAIT, and a
	// refusal leaves the whole step to the next purge pass.
	let mut ordered_tables: Vec<&'static str> = tables().collect();
	ordered_tables.sort_by_key(|table| {
		(
			LockResource::from_table(table).map_or(u16::MAX, |resource| resource.rank().0),
			*table,
		)
	});
	let mut snapshot = BTreeMap::<&'static str, Vec<String>>::new();
	for table in ordered_tables {
		let Some(resource) = LockResource::from_table(table) else {
			return Err(Error::Conflict(format!(
				"Node purge table {table} is missing from database::lock_order::LockResource"
			)));
		};
		let behavior = lock_order::late_in(tx, resource, &[LockKey::All]).await?;
		if table == "tasks" {
			let tasks: Vec<Uuid> = lock_order::locked_ids(
				tx,
				LockResource::Tasks,
				vec![LockKey::All],
				LockMode::Update,
				behavior,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("tasks"))
					.and_where(owners.predicate("tasks")?)
					.order_by(Alias::new("id"), Order::Asc)
					.to_owned(),
				"id",
			)
			.await?;
			validate(tx, owners).await?;
			if !tasks.is_empty() {
				let empty = reinhardt::query::Value::Array(
					reinhardt::query::ArrayType::Uuid,
					Some(Box::new(Vec::new())),
				);
				let tenant = owners.tenant.to_owned();
				lock_order::execute_update_for_mode(
					tx,
					LockResource::Tasks,
					tasks.iter().copied().map(LockKey::Uuid).collect(),
					LockMode::Update,
					true,
					|update| {
						update
							.value_expr(Alias::new("dependencies"), Expr::value(empty))
							.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
							.and_where(selectors::ids(Expr::col("id").into(), &tasks));
					},
				)
				.await?;
			}
		} else if table == "semantic_entries" {
			let entries: Vec<Uuid> = lock_order::locked_ids(
				tx,
				LockResource::SemanticEntries,
				vec![LockKey::All],
				LockMode::Update,
				behavior,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("semantic_entries"))
					.and_where(owners.predicate("semantic_entries")?)
					.order_by(Alias::new("id"), Order::Asc)
					.to_owned(),
				"id",
			)
			.await?;
			for entry in entries {
				crate::apps::knowledge::repositories::remote_memory_reads::erase_entry_receipts_in(
					tx,
					owners.tenant,
					entry,
				)
				.await?;
			}
		} else if table == "memory_units" {
			let rows = lock_order::query_all(
				tx,
				LockResource::MemoryUnits,
				vec![LockKey::All],
				LockMode::Update,
				behavior,
				Query::select()
					.columns(["id", "revision"].map(Alias::new))
					.from(Alias::new("memory_units"))
					.and_where(owners.predicate("memory_units")?)
					.order_by(Alias::new("id"), Order::Asc)
					.to_owned(),
				None,
				Some("id"),
			)
			.await?;
			for row in rows {
				let unit: Uuid = row.try_get("id")?;
				let revision: i64 = row.try_get("revision")?;
				crate::apps::knowledge::repositories::remote_memory_reads::erase_receipts_in(
					tx,
					owners.tenant,
					unit,
					revision,
					true,
				)
				.await?;
			}
		}
		// The rows locked by UUID above are taken again here for their CTIDs.
		let behavior = lock_order::late_in(tx, resource, &[LockKey::All]).await?;
		let ids = lock_order::query_all(
			tx,
			resource,
			vec![LockKey::All],
			LockMode::Update,
			behavior,
			Query::select()
				.expr_as(
					selectors::col(table, "ctid").cast_as(Alias::new("text")),
					Alias::new("location"),
				)
				.from(Alias::new(table))
				.and_where(owners.predicate(table)?)
				.order_by((Alias::new(table), Alias::new("ctid")), Order::Asc)
				.to_owned(),
			None,
			None,
		)
		.await?
		.into_iter()
		.map(|r| r.try_get::<String>("location"))
		.collect::<Result<Vec<_>>>()?;
		snapshot.insert(table, ids);
	}
	validate(tx, owners).await?;
	let references = purge::references(tx).await?;
	for table in purge::deletion_order(snapshot.keys().copied(), &references, &[])? {
		// Statement-level task_dependencies guard only permits parent-maintained
		// cascades in Tenant scope, including a DELETE that would affect zero rows.
		if classification::node::ownership(table)? == Ownership::CascadeTasks {
			continue;
		}
		let ids = &snapshot[table];
		if ids.is_empty() {
			continue;
		}
		let (sql, values) = Query::delete()
			.from_table(Alias::new(table))
			.and_where(Expr::col("tenant").eq(Expr::value(owners.tenant)))
			.and_where(selectors::ctids(table, ids))
			.build(PostgresQueryBuilder);
		// Unbounded until #744 splits it into batches.
		lock_order::execute_table_dml(tx, table, &sql, values).await?;
	}
	Ok(())
}
