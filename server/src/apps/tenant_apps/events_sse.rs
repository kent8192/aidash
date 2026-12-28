//! The changes `/_aidash/events` tells an open app page about (#1658 d21, d38).
//!
//! A notice names what changed and where, never a value, title or Thread: the
//! page refetches with the viewer's own authority. Work in a Node is one
//! notice per data kind, however many events it wrote, because a page refetches
//! the whole part anyway.
use crate::{
	Result,
	database::native::{self, Transaction},
};
use aidash_application::preview::{AppEventStream, AppNotice};
use aidash_domain::app_api::AidashDataKind;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	TableRef,
	types::{OrderExpr, WindowStatement},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The changes one look reads of each Collection, the newest ones. The bound is
/// for each of them, so a busy one never hides another's change. A page that
/// hears of these refetches the Collection anyway.
const MAX_ROWS: i64 = 1_000;
/// The versions remembered as told. One that is forgotten is told again, which
/// costs a page one more look at its data.
const MAX_TOLD: usize = 10_000;

/// The data every event of a Node's work may have changed.
const WORK: [AidashDataKind; 5] = [
	AidashDataKind::Tasks,
	AidashDataKind::Runs,
	AidashDataKind::Duties,
	AidashDataKind::Decisions,
	AidashDataKind::Spend,
];
/// The data an authorization revision may have changed.
const AUTHORITY: [AidashDataKind; 2] = [AidashDataKind::People, AidashDataKind::Settings];

struct RecordRow {
	id: Uuid,
	node: String,
	collection: String,
	record_id: Uuid,
	version: i64,
	change_kind: String,
}
crate::native_record!(RecordRow {
	id,
	node,
	collection,
	record_id,
	version,
	change_kind
});

struct StampRow {
	node: String,
	stamp: Option<i64>,
}
crate::native_record!(StampRow { node, stamp });

/// Where one page's stream stands.
#[derive(Debug, Default)]
pub struct Position {
	/// The newest event looked at; `None` before the first look. Events get their
	/// sequence as they commit, one transaction after another, so none ever
	/// appears behind it.
	sequence: Option<i64>,
	/// The oldest transaction that still ran at the last look. Record versions
	/// have no such sequence, but what was not visible then is not older.
	running: Option<String>,
	/// The versions told of that are not older either.
	told_records: Vec<Uuid>,
	/// Marks that grow or change with a Node's data, by kind and Node.
	stamps: BTreeMap<(AidashDataKind, String), i64>,
}

impl Position {
	/// Looks for changes. The first look only finds out where things stand.
	pub async fn look(
		&mut self,
		tx: &mut Transaction,
		stream: &AppEventStream,
		_now: DateTime<Utc>,
	) -> Result<Vec<AppNotice>> {
		let first = self.sequence.is_none();
		let nodes: Vec<String> = stream
			.allowed_nodes
			.iter()
			.map(|node| node.as_str().to_owned())
			.collect();
		if nodes.is_empty() {
			self.sequence.get_or_insert(0);
			return Ok(Vec::new());
		}
		let mut changed: BTreeSet<(AidashDataKind, String)> = BTreeSet::new();
		if WORK.iter().any(|kind| stream.declared_kinds.contains(kind)) {
			for node in self.work(tx, stream, &nodes).await? {
				changed.extend(WORK.map(|kind| (kind, node.clone())));
			}
		} else {
			self.sequence.get_or_insert(0);
		}
		if stream.declared_kinds.contains(&AidashDataKind::Duties) {
			let rows = stamps(tx, duty_edits(stream, &nodes)).await?;
			changed.extend(self.moved(AidashDataKind::Duties, &nodes, &rows));
		}
		if stream.declared_kinds.contains(&AidashDataKind::Drive) {
			let rows = stamps(tx, drive_heads(stream, &nodes)).await?;
			changed.extend(self.moved(AidashDataKind::Drive, &nodes, &rows));
		}
		if AUTHORITY
			.iter()
			.any(|kind| stream.declared_kinds.contains(kind))
		{
			let revision = revision(tx, stream).await?;
			for kind in AUTHORITY {
				let rows = nodes.iter().map(|node| (node.clone(), revision)).collect();
				changed.extend(self.moved(kind, &nodes, &rows));
			}
		}
		let mut notices: Vec<AppNotice> = changed
			.into_iter()
			.filter(|(kind, _)| stream.declared_kinds.contains(kind))
			.map(|(kind, node)| AppNotice {
				kind: Some(kind),
				pointer: json!({"node": node}),
			})
			.collect();
		if stream.records {
			notices.extend(self.records(tx, stream, &nodes).await?);
		}
		Ok(if first { Vec::new() } else { notices })
	}

	/// The Nodes with new Thread, Task or Run events.
	async fn work(
		&mut self,
		tx: &mut Transaction,
		stream: &AppEventStream,
		nodes: &[String],
	) -> Result<Vec<String>> {
		// Read before the rows: one committed in between is told of next time.
		let newest: Option<i64> = native::query_scalar(
			&Query::select()
				.expr(Expr::cust("MAX(sequence)"))
				.from(Alias::new("events"))
				.and_where(Expr::col("tenant").eq(Expr::value(stream.tenant.as_str())))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let newest = newest.unwrap_or(0);
		let Some(last) = self.sequence.replace(newest).filter(|last| *last < newest) else {
			return Ok(Vec::new());
		};
		native::query_scalar(
			// orm-query-exception: the distinct Nodes only, `data` of each event is large
			&Query::select()
				.distinct()
				.column(Alias::new("node"))
				.from(Alias::new("events"))
				.and_where(Expr::col("tenant").eq(Expr::value(stream.tenant.as_str())))
				.and_where(Expr::col("node").is_in(nodes.to_vec()))
				.and_where(Expr::col("sequence").gt(Expr::value(last)))
				.and_where(Expr::col("sequence").lte(Expr::value(newest)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await
	}

	async fn records(
		&mut self,
		tx: &mut Transaction,
		stream: &AppEventStream,
		nodes: &[String],
	) -> Result<Vec<AppNotice>> {
		// Read before the rows, so that it is not younger than what they miss.
		let running: String = native::query_scalar(
			&Query::select()
				.expr(Expr::cust(
					"pg_snapshot_xmin(pg_current_snapshot())::xid::text",
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		// The first look remembers what a later one would find again, and tells nothing.
		let last = self
			.running
			.replace(running.clone())
			.unwrap_or_else(|| running.clone());
		let version = |name: &'static str| Expr::col((Alias::new("v"), Alias::new(name)));
		let collection = |name: &'static str| Expr::col((Alias::new("c"), Alias::new(name)));
		// A savepoint writes under a younger ID than its transaction's own, so what
		// is older than every transaction that ran then was committed then.
		let since = |running: &str| Expr::cust(format!("age(v.xmin) <= age('{running}'::xid)"));
		// Through its Collections, so the versions are found by their index.
		let mut query = Query::select();
		query
			.columns(
				["id", "node", "record_id", "version", "change_kind"]
					.map(|name| (Alias::new("v"), Alias::new(name))),
			)
			.expr_as(collection("name"), Alias::new("collection"))
			.expr_as(
				Expr::row_number().over(WindowStatement {
					partition_by: vec![version("collection_id").into()],
					order_by: vec![
						OrderExpr::new_table_column("v", "changed_at").order(Order::Desc),
					],
					frame: None,
				}),
				Alias::new("place"),
			)
			.from_as(Alias::new("collections"), Alias::new("c"))
			.inner_join(
				TableRef::table_alias(Alias::new("collection_record_versions"), Alias::new("v")),
				version("collection_id")
					.eq(collection("id"))
					.and(version("tenant").eq(collection("tenant")))
					.and(version("node").eq(collection("node"))),
			)
			.and_where(collection("tenant").eq(Expr::value(stream.tenant.as_str())))
			.and_where(collection("node").is_in(nodes.to_vec()))
			.and_where(since(&last));
		if !self.told_records.is_empty() {
			query.and_where(version("id").is_not_in(told(&self.told_records)));
		}
		const COLUMNS: [&str; 6] = [
			"id",
			"node",
			"record_id",
			"version",
			"change_kind",
			"collection",
		];
		let newest = Query::select()
			.columns(COLUMNS.map(Alias::new))
			.from_subquery(query, Alias::new("ranked"))
			.and_where(Expr::col("place").lte(Expr::value(MAX_ROWS)))
			.order_by(Alias::new("place"), Order::Desc)
			.to_string(PostgresQueryBuilder);
		let rows: Vec<RecordRow> = native::query_as(&newest)
			.columns(&COLUMNS)
			.fetch_all(&mut *tx)
			.await?;
		self.told_records.extend(rows.iter().map(|row| row.id));
		if !self.told_records.is_empty() {
			// Only these can show up again at the next look.
			self.told_records = native::query_scalar(
				&Query::select()
					.expr(version("id"))
					.from_as(Alias::new("collection_record_versions"), Alias::new("v"))
					.and_where(version("tenant").eq(Expr::value(stream.tenant.as_str())))
					.and_where(version("id").is_in(told(&self.told_records)))
					.and_where(since(&running))
					.order_by((Alias::new("v"), Alias::new("changed_at")), Order::Desc)
					.limit(MAX_TOLD as u64)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut *tx)
			.await?;
		}
		Ok(rows
			.into_iter()
			.map(|row| AppNotice {
				kind: None,
				pointer: json!({
					"node": row.node,
					"collection": row.collection,
					"record_id": row.record_id,
					"version": row.version,
					"change": row.change_kind,
				}),
			})
			.collect())
	}

	/// Those of `nodes` whose mark is another one than at the last look. A Node
	/// without a row has the mark 0, so its last Duty or Drive leaves a trace.
	fn moved(
		&mut self,
		kind: AidashDataKind,
		nodes: &[String],
		marks: &BTreeMap<String, i64>,
	) -> Vec<(AidashDataKind, String)> {
		nodes
			.iter()
			.filter_map(|node| {
				let stamp = marks.get(node).copied().unwrap_or(0);
				let key = (kind, node.clone());
				(self.stamps.insert(key.clone(), stamp) != Some(stamp)).then_some(key)
			})
			.collect()
	}
}

fn told(ids: &[Uuid]) -> Vec<Expr> {
	ids.iter().copied().map(Expr::value).collect()
}

async fn stamps(tx: &mut Transaction, query: String) -> Result<BTreeMap<String, i64>> {
	let rows: Vec<StampRow> = native::query_as(&query)
		.columns(&["node", "stamp"])
		.fetch_all(&mut *tx)
		.await?;
	Ok(rows
		.into_iter()
		.map(|row| (row.node, row.stamp.unwrap_or(0)))
		.collect())
}

/// Each Node's Duties and their triggers, as a mark that moves when one is
/// made, edited or removed.
fn duty_edits(stream: &AppEventStream, nodes: &[String]) -> String {
	let duty = |name: &'static str| Expr::col((Alias::new("d"), Alias::new(name)));
	let thread = |name: &'static str| Expr::col((Alias::new("t"), Alias::new(name)));
	let trigger = |name: &'static str| Expr::col((Alias::new("tr"), Alias::new(name)));
	Query::select()
		.column((Alias::new("t"), Alias::new("node")))
		.expr_as(
			Expr::cust(
				"(EXTRACT(EPOCH FROM MAX(d.updated_at)) * 1000000)::bigint \
				 + COUNT(DISTINCT d.id) \
				 + COUNT(tr.id) \
				 + (ABS(COALESCE(BIT_XOR(hashtextextended(tr.id::text, 0)), 0)) & 1099511627775)::bigint",
			),
			Alias::new("stamp"),
		)
		.from_as(Alias::new("duties"), Alias::new("d"))
		.inner_join(
			TableRef::table_alias(Alias::new("threads"), Alias::new("t")),
			thread("id")
				.eq(duty("thread_id"))
				.and(thread("tenant").eq(duty("tenant"))),
		)
		.left_join(
			TableRef::table_alias(Alias::new("duty_triggers"), Alias::new("tr")),
			trigger("duty_id")
				.eq(duty("id"))
				.and(trigger("tenant").eq(duty("tenant"))),
		)
		.and_where(duty("tenant").eq(Expr::value(stream.tenant.as_str())))
		.and_where(thread("node").is_in(nodes.to_vec()))
		.group_by((Alias::new("t"), Alias::new("node")))
		.to_string(PostgresQueryBuilder)
}

/// Each Node's Drives, whose heads only grow.
fn drive_heads(stream: &AppEventStream, nodes: &[String]) -> String {
	Query::select()
		.column(Alias::new("node"))
		.expr_as(
			Expr::cust("SUM(head)::bigint + COUNT(*)"),
			Alias::new("stamp"),
		)
		.from(Alias::new("drives"))
		.and_where(Expr::col("tenant").eq(Expr::value(stream.tenant.as_str())))
		.and_where(Expr::col("node").is_in(nodes.to_vec()))
		.group_by(Alias::new("node"))
		.to_string(PostgresQueryBuilder)
}

async fn revision(tx: &mut Transaction, stream: &AppEventStream) -> Result<i64> {
	let revision: Option<i64> = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("MAX(revision)"))
			.from(Alias::new("authorization_revisions"))
			.and_where(Expr::col("tenant").eq(Expr::value(stream.tenant.as_str())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	Ok(revision.unwrap_or(0))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_mark_is_told_once_for_each_change() {
		let nodes = ["alpha".to_owned()];
		let mut position = Position::default();
		let mut moved = |stamp: Option<i64>| {
			let marks = stamp
				.map(|stamp| ("alpha".into(), stamp))
				.into_iter()
				.collect();
			position.moved(AidashDataKind::Drive, &nodes, &marks).len()
		};
		let seen = [Some(1), Some(1), Some(2), Some(2), None, None, Some(2)].map(&mut moved);
		assert_eq!(seen, [1, 0, 1, 0, 1, 0, 1]);
	}
}
