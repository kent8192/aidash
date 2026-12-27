//! Resumable, fenced Node erasure (ADR 0083). Discovery is read-only across
//! Tenants; each destructive transaction uses exactly the owning Tenant.
//!
//! Files drain in batches of 100. The final rows step is deliberately atomic
//! and unbounded: it locks a transaction-local CTID snapshot before deleting
//! anchors. Subject/Node admission closure must drain writers before this runs.
//!
//! # Intentional Exclusion from `LeasedSettlement` (ADR 0233 §4)
//!
//! Do NOT mechanically migrate Node Purge onto `database::leased_settlement`
//! or move erasure outside its database transaction. Each step intentionally
//! holds the `node_deletions` row lock (`progress::hold`) for the full
//! irreversible erasure transaction so a concurrent Restore cannot land
//! between the check and deletion and cause data loss. Changing this boundary
//! requires a dedicated, independently verified durable Restore-exclusion
//! protocol. Enforced statically by `scripts/static_checks.py`
//! (`purge-settlement-exclusion`).
use crate::apps::identity::models::{AuthorizationBundle, NodeDeletion, database_time};
use crate::apps::identity::repositories::{node_purge as progress, nodes};
use crate::database::{classification, native, purge};
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::authorization::Snapshot;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::nodes::deletion::PurgeStep;
use aidash_domain::policy::SubjectKind;
use chrono::Duration;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;
pub(crate) mod copy;
mod objects;
mod preflight;
mod roles;
mod rows;
mod selectors;
use selectors::Owners;
const DISCOVERY: TenancyScope = TenancyScope::Deployment(DeploymentScopeReason::NodePurge);
const CLAIM_BATCH: u64 = 20;
const OBJECT_BATCH: u64 = 100;

/// Runs due/requested purges and expires their separable management audit.
/// A stalled Node does not prevent other candidates from making progress.
pub async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	audit_retention_days: u32,
) -> Result<()> {
	for deletion in claim(outside, store).await? {
		let tenant = deletion.tenant.clone();
		let node = deletion.node.clone();
		if let Err(error) = purge_node(outside, store, deletion).await {
			tracing::warn!(%tenant,%node,%error,"Node purge stalled; retry after its blocker is resolved");
			outside.continue_after(error)?;
		}
	}
	erase_audit(outside, store, audit_retention_days).await
}

/// Discovers candidates without writing across Tenants, then claims each one
/// under policy -> capacity -> deletion locks. Claim sets FIRST before any I/O.
pub async fn claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Vec<NodeDeletion>> {
	let candidates = store
		.pool
		.atomic_with(outside, &DISCOVERY, async |tx| {
			rows::coverage(tx).await?;
			let now = database_time(tx).await?;
			let blocked = Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("tenant_deletions"))
				.and_where(Expr::col("restored_at").is_null())
				.to_owned();
			let (sql, values) = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("node_deletions"))
				.and_where(Expr::col("restored_at").is_null())
				.and_where(Expr::col("purged_at").is_null())
				.and_where(
					Expr::col("purge_after")
						.lte(Expr::value(now))
						.or(Expr::col("purge_step").is_not_null()),
				)
				.and_where(
					Expr::col("purge_leased_until")
						.is_null()
						.or(Expr::col("purge_leased_until").lte(Expr::value(now))),
				)
				.and_where(Expr::col("tenant").not_in_subquery(blocked))
				.order_by_expr(Expr::col("purge_failed_at").is_null(), Order::Desc)
				.order_by(Alias::new("purge_failed_at"), Order::Asc)
				.order_by(Alias::new("purge_after"), Order::Asc)
				.limit(CLAIM_BATCH)
				.build(PostgresQueryBuilder);
			let ids = tx
				.fetch_all(&sql, convert_values(values))
				.await?
				.into_iter()
				.map(|r| {
					r.get::<Uuid>("id")
						.map_err(reinhardt::core::exception::Error::from)
				})
				.collect::<std::result::Result<Vec<_>, _>>()?;
			Ok(NodeDeletion::objects()
				.filter(NodeDeletion::field_id().is_in(ids))
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?)
		})
		.await?;
	let mut claimed = Vec::new();
	for candidate in candidates {
		let scope = TenancyScope::tenant(&candidate.tenant)?;
		let result = store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				AuthorizationBundle::lock_snapshot(tx, &candidate.tenant, true).await?;
				nodes::lock_tenant(tx, &candidate.tenant).await?;
				progress::claim_one(tx, &candidate).await
			})
			.await;
		match result {
			Ok(Some(row)) => claimed.push(row),
			Ok(None) | Err(Error::TenantDeleted) => {}
			// A Tenant that stays busy leaves its Node to the next pass. It does
			// not hold up the other Tenants' candidates (ADR 0121).
			Err(Error::PolicyBusy { .. }) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(claimed)
}

/// Drives a claimed deletion. Stale, restored, expired or replaced leases may
/// neither erase data nor overwrite the current worker's failure/progress.
pub async fn purge_node(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: NodeDeletion,
) -> Result<()> {
	let mut step = deletion
		.purge_step
		.as_deref()
		.map(PurgeStep::parse)
		.transpose()?
		.unwrap_or(PurgeStep::FIRST);
	loop {
		if let Err(error) = run_step(outside, store, &deletion, step).await {
			// The claim lapses and another pass retries the step.
			if !outside.is_usable() {
				return Err(error);
			}
			// Errors from the filesystem/DB may carry private values. Persist only a
			// known blocker message or a generic retry message, never those details.
			let message = match &error {
				Error::Conflict(reason) if reason.starts_with("Node purge ") => reason.as_str(),
				_ => "Node purge could not complete; inspect the worker and retry",
			};
			let scope = TenancyScope::tenant(&deletion.tenant)?;
			let _ = store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					AuthorizationBundle::lock_snapshot(tx, &deletion.tenant, true).await?;
					nodes::lock_tenant(tx, &deletion.tenant).await?;
					progress::hold(tx, &deletion).await?;
					progress::fail(tx, &deletion, step, message).await
				})
				.await;
			return Err(error);
		}
		let Some(next) = step.next() else {
			return Ok(());
		};
		step = next;
	}
}

/// Executes one production step; exposed for maintenance/manual recovery and
/// deterministic crash/inter-step integration tests. It never bypasses fencing.
///
/// Intentionally excluded from `LeasedSettlement` per ADR 0233 §4: keeps the
/// `node_deletions` row lock (`progress::hold`) inside the erasure transaction
/// to exclude concurrent Restore until a dedicated durable Restore-exclusion
/// protocol is designed and verified.
pub async fn run_step(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &NodeDeletion,
	step: PurgeStep,
) -> Result<()> {
	// The blob the previous iteration committed a deleting marker for.
	let mut marked = None;

	let scope = TenancyScope::tenant(&deletion.tenant)?;
	loop {
		let complete = store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let mut snapshot =
					AuthorizationBundle::lock_snapshot(&mut **tx, &deletion.tenant, true).await?;
				nodes::lock_tenant(&mut **tx, &deletion.tenant).await?;
				// The retained registrations below need the name, which ranks
				// before the deletion (ADR 0256).
				crate::apps::identity::repositories::node_recovery::hold_name(
					&mut **tx,
					&deletion.tenant,
					&deletion.node,
				)
				.await?;
				if progress::hold(&mut **tx, deletion).await?.as_deref() != Some(step.as_str()) {
					return Err(Error::Conflict(
						"Node purge step changed; reload its progress before retrying".into(),
					));
				}
				crate::transactions::gate::read_in(tx).await?;
				let mut owners = owners(&deletion.tenant, &deletion.node, &snapshot);
				roles::resolve(&mut **tx, &store.deployment, &mut owners).await?;
				// Prospective policy and all cross-owner references are checked before the
				// first file unlink, not merely when a later FK DELETE happens to fail.
				preflight::check(&mut **tx, &owners, &snapshot).await?;
				// Rows captures the response before computing dependencies. File preflight
				// validates the same planned evidence/trust without writing a receipt.
				let planned =
					crate::apps::identity::repositories::peer_admission::terminal::purge_in(
						&mut **tx,
						&store.deployment,
						owners.tenant,
						owners.node,
						step == PurgeStep::Rows,
					)
					.await?;
				owners.retained_registrations =
					crate::apps::identity::repositories::node_recovery::registration_sources_with_planned_in(
						&mut **tx,
						&store.deployment,
						owners.tenant,
						owners.node,
						&planned,
					)
					.await?;
				rows::validate(&mut **tx, &owners).await?;
				let complete = match step {
					PurgeStep::CapabilityObjects => { objects::erase(store, tx, &owners, &mut marked).await?
			}
					PurgeStep::Rows => {
						if !objects::ids(&mut **tx, &owners, 1).await?.is_empty() {
							return Err(Error::Conflict("Node purge found new files after its file step; close outstanding writers before recovery".into()));
						}
						rows::erase(&mut **tx, &owners).await?;
						snapshot.bundle.subjects.retain(|_, s| {
							s.kind == SubjectKind::User
								|| s.node
									.as_ref()
									.is_none_or(|node| node.as_str() != deletion.node)
						});
						AuthorizationBundle::replace(
							&mut **tx,
							&deletion.tenant,
							snapshot.revision,
							serde_json::to_value(&snapshot.bundle)?,
							"node-purge",
							None,
						)
						.await?;
						true
					}
					PurgeStep::Finish => {
						progress::finish(&mut **tx, deletion).await?;
						true
					}
				};
				if step != PurgeStep::Finish {
					if complete {
						progress::advance(
							&mut **tx,
							deletion,
							step.next().expect("a nonfinal step has a successor"),
						)
						.await?;
					} else {
						progress::renew(&mut **tx, deletion).await?;
					}
				}
				Ok(complete)
			})
			.await?;
		if complete {
			return Ok(());
		}
	}
}
fn owners<'a>(tenant: &'a str, node: &'a str, snapshot: &Snapshot) -> Owners<'a> {
	Owners {
		journals: Vec::new(),
		home_journals: Vec::new(),
		remote_usage: Vec::new(),
		dispatches: Vec::new(),
		retained_registrations: Vec::new(),
		tenant,
		node,
		subjects: snapshot
			.bundle
			.subjects
			.iter()
			.filter(|(_, s)| {
				s.kind != SubjectKind::User && s.node.as_ref().is_some_and(|n| n.as_str() == node)
			})
			.map(|(name, _)| name.clone())
			.collect(),
	}
}

/// Keep the ordinary policy-first boundary. A completed whole-Tenant purge
/// legitimately erased that policy, so only its immutable current tombstone
/// and the exact permanent Node owner can replace the missing row as proof.
async fn lock_audit_owner(tx: &mut dyn TransactionExecutor, deletion: &NodeDeletion) -> Result<()> {
	let error = match AuthorizationBundle::lock_frozen(tx, &deletion.tenant, true).await {
		Ok(_) => return nodes::lock_tenant(tx, &deletion.tenant).await,
		Err(error @ Error::NotFound(_)) => error,
		Err(error) => return Err(error),
	};
	// Acquire AdvisoryNodeCreation (150) before NodeNames (170) -> TenantDeletions (220).
	nodes::lock_tenant(tx, &deletion.tenant).await?;
	// KeyShare protects lifecycle identity without taking the deletion-row
	// Update lock before audit rows. Acquire NodeNames (170) before TenantDeletions (220).
	for (resource, table, predicate) in [
		(
			crate::database::lock_order::LockResource::NodeNames,
			"node_names",
			Expr::col("tenant")
				.eq(Expr::value(&deletion.tenant))
				.and(Expr::col("name").eq(Expr::value(&deletion.node))),
		),
		(
			crate::database::lock_order::LockResource::TenantDeletions,
			"tenant_deletions",
			Expr::col("tenant")
				.eq(Expr::value(&deletion.tenant))
				.and(Expr::col("restored_at").is_null())
				.and(Expr::col("purged_at").is_not_null()),
		),
	] {
		if crate::database::lock_order::query_optional(
			tx,
			resource,
			vec![crate::database::lock_order::LockKey::Text(
				if table == "node_names" {
					deletion.node.clone()
				} else {
					deletion.tenant.clone()
				},
			)],
			crate::database::lock_order::LockMode::KeyShare,
			None,
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new(table))
				.and_where(predicate)
				.to_owned(),
			None,
		)
		.await?
		.is_none()
		{
			return Err(error);
		}
	}
	Ok(())
}

/// At the final purge's audit deadline, erase every deletion cycle for this
/// Node, including earlier restores. Only node_names remains permanently.
pub async fn erase_audit(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	retention_days: u32,
) -> Result<()> {
	let due = store
		.pool
		.atomic_with(outside, &DISCOVERY, async |tx| {
			let now = database_time(tx).await?;
			Ok(NodeDeletion::objects()
				.filter(
					NodeDeletion::field_purged_at()
						.lte(Some(now - Duration::days(i64::from(retention_days)))),
				)
				.order_by(&["purged_at", "id"])
				.limit(CLAIM_BATCH as usize)
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?)
		})
		.await?;
	for deletion in due {
		let erased = store
			.pool
			.atomic_with(
				outside,
				&TenancyScope::tenant(&deletion.tenant)?,
				async |tx| {
					// Keep management response snapshots and expiry serialized. Never
					// remove the current deletion while its catalog could appear live.
					lock_audit_owner(tx, &deletion).await?;
					rows::coverage(tx).await?;
					let now = database_time(tx).await?;
					let (sql, values) = Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("node_deletions"))
						.and_where(Expr::col("id").eq(Expr::value(deletion.id)))
						.and_where(
							Expr::col("purged_at")
								.lte(Expr::value(now - Duration::days(i64::from(retention_days)))),
						)
						.build(PostgresQueryBuilder);
					if tx
						.fetch_optional(&sql, convert_values(values))
						.await?
						.is_none()
					{
						return Ok(());
					}
					// Final purge is immutable and Node names are never reused. Concurrent
					// expiry is idempotent; delete in audit-table order instead of locking
					// the last table first and inverting whole-Tenant purge's lock order.
					// Task2 provides the explicit nullable administration-history.node column.
					for (table, key) in [
						("nodes", "name"),
						("authorization_catalog_history", "node"),
						("dashboard_administration_history", "node"),
						("node_deletions", "node"),
					] {
						let (sql, values) = Query::delete()
							.from_table(Alias::new(table))
							.and_where(Expr::col("tenant").eq(Expr::value(&deletion.tenant)))
							.and_where(Expr::col(key).eq(Expr::value(&deletion.node)))
							.build(PostgresQueryBuilder);
						tx.execute(&sql, convert_values(values)).await?;
					}
					Ok(())
				},
			)
			.await;
		match erased {
			Ok(()) => {}
			// A Tenant that stays busy leaves its audit to the next pass. It does
			// not hold up the other Tenants' (ADR 0121).
			Err(Error::PolicyBusy { .. }) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

/// Logical retained file bytes for an already-authorized management response.
/// Content shared by multiple logical files can be counted more than once.
/// Call only for a bounded management page/lifecycle response, never the hot
/// ordinary Node selector. This is not a billing or physical-space projection.
/// Store wrapper for independent reads; lifecycle/list callers must reuse their
/// existing transaction through [`retained_storage_bytes_in`].
pub async fn retained_storage_bytes(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	node: &str,
) -> Result<u64> {
	store
		.pool
		.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			retained_storage_bytes_in(tx, tenant, node).await
		})
		.await
}

/// Same-transaction management projection. The caller authorizes management
/// access before calling; reentrant policy reads do not open a second pool
/// connection or see a different lifecycle snapshot.
pub async fn retained_storage_bytes_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
) -> Result<u64> {
	Ok(retained_storage_bytes_by_node_in(tx, tenant, &[node])
		.await?
		.remove(node)
		.unwrap_or(0))
}

/// Same-transaction management projection for a bounded page of Nodes.
/// Computes retained Drive bytes across all requested Nodes in one grouped SQL
/// statement so a concurrent Drive Move cannot cause a single management list
/// response to omit or double-count bytes across destination and source rows.
pub async fn retained_storage_bytes_by_node_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	nodes: &[&str],
) -> Result<std::collections::BTreeMap<String, u64>> {
	use reinhardt::query::{Condition, IntoIden, SimpleExpr};
	if nodes.is_empty() {
		return Ok(std::collections::BTreeMap::new());
	}
	let snapshot = AuthorizationBundle::lock_frozen(tx, tenant, false).await?;
	let mut totals: std::collections::BTreeMap<String, u64> = nodes
		.iter()
		.map(|node| ((*node).to_owned(), 0u64))
		.collect();

	// Each retained Drive file version has one entry, including history and
	// trash. References add no bytes. Computing all requested Nodes in one
	// grouped statement evaluates the current Drive owner under a single
	// PostgreSQL statement snapshot.
	let drive_sum = SimpleExpr::FunctionCall(
		"sum".into_iden(),
		vec![selectors::col("drive_entries", "size")],
	);
	let drive_sum = SimpleExpr::FunctionCall(
		"coalesce".into_iden(),
		vec![drive_sum, Expr::value(0i64).into()],
	)
	.cast_as(Alias::new("int8"));
	let (drive_sql, drive_values) = Query::select()
		.expr_as(selectors::col("drives", "node"), Alias::new("node"))
		.expr_as(drive_sum, Alias::new("bytes"))
		.from(Alias::new("drive_entries"))
		.inner_join(
			Alias::new("drives"),
			Condition::all()
				.add(
					Expr::col((Alias::new("drives"), Alias::new("tenant")))
						.equals((Alias::new("drive_entries"), Alias::new("tenant"))),
				)
				.add(
					Expr::col((Alias::new("drives"), Alias::new("id")))
						.equals((Alias::new("drive_entries"), Alias::new("drive_id"))),
				),
		)
		.and_where(
			Expr::col((Alias::new("drive_entries"), Alias::new("tenant"))).eq(Expr::value(tenant)),
		)
		.and_where(
			Expr::col((Alias::new("drives"), Alias::new("node")))
				.is_in(nodes.iter().copied().map(Expr::value)),
		)
		.group_by_col((Alias::new("drives"), Alias::new("node")))
		.build(PostgresQueryBuilder);
	for row in tx
		.fetch_all(&drive_sql, convert_values(drive_values))
		.await?
	{
		let owner: String = row
			.get("node")
			.map_err(reinhardt::core::exception::Error::from)?;
		let bytes: i64 = row
			.get("bytes")
			.map_err(reinhardt::core::exception::Error::from)?;
		let bytes = u64::try_from(bytes)
			.map_err(|_| Error::Invalid("negative Node storage size".into()))?;
		if let Some(total) = totals.get_mut(&owner) {
			*total = total
				.checked_add(bytes)
				.ok_or_else(|| Error::Invalid("Node storage size overflow".into()))?;
		}
	}

	for &node in nodes {
		let owners = Owners {
			journals: Vec::new(),
			home_journals: Vec::new(),
			remote_usage: Vec::new(),
			dispatches: Vec::new(),
			retained_registrations: Vec::new(),
			tenant,
			node,
			subjects: snapshot
				.bundle
				.subjects
				.iter()
				.filter(|(_, s)| {
					s.kind != SubjectKind::User
						&& s.node.as_ref().is_some_and(|n| n.as_str() == node)
				})
				.map(|(name, _)| name.clone())
				.collect(),
		};
		let provisional = objects::provisional(tx, &owners).await?;
		let mut node_extra = 0u64;
		for (table, field) in [
			("core_objects", "size"),
			("channel_attachments", "size_bytes"),
		] {
			let size = selectors::col(table, field);
			let sum = SimpleExpr::FunctionCall("sum".into_iden(), vec![size]);
			let sum = SimpleExpr::FunctionCall(
				"coalesce".into_iden(),
				vec![sum, Expr::value(0i64).into()],
			)
			.cast_as(Alias::new("int8"));
			let mut predicate = owners.predicate(table)?;
			if table == "channel_attachments" {
				// Stored originals are already counted through core_objects; only
				// legacy inline bytes remain attributable to the attachment row.
				predicate = predicate.and(Expr::col("object_id").is_null());
			}
			if table == "core_objects" {
				predicate = predicate.or(Expr::col("tenant")
					.eq(Expr::value(tenant))
					.and(Expr::col("area_id").is_null())
					.and(selectors::ids(
						Expr::col("id").into(),
						&provisional.iter().copied().collect::<Vec<_>>(),
					)));
			}
			// orm-query-exception: Sum sizes under the purge ownership subqueries.
			let (sql, values) = Query::select()
				.expr_as(sum, Alias::new("bytes"))
				.from(Alias::new(table))
				.and_where(predicate)
				.build(PostgresQueryBuilder);
			let bytes: i64 = tx
				.fetch_one(&sql, convert_values(values))
				.await?
				.get("bytes")
				.map_err(reinhardt::core::exception::Error::from)?;
			node_extra = node_extra
				.checked_add(
					u64::try_from(bytes)
						.map_err(|_| Error::Invalid("negative Node storage size".into()))?,
				)
				.ok_or_else(|| Error::Invalid("Node storage size overflow".into()))?;
		}
		if let Some(total) = totals.get_mut(node) {
			*total = total
				.checked_add(node_extra)
				.ok_or_else(|| Error::Invalid("Node storage size overflow".into()))?;
		}
	}
	Ok(totals)
}
