//! Exact current trust dependencies of retained atomic journals and terminal receipts.
//! This is recovery state, not audit retention or permission to admit fresh work.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use aidash_domain::{
	nodes::{DeploymentId, NodeAddress, NodeName},
	transactions::{Manifest, share::Share},
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{QueryRow, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeSet;
use uuid::Uuid;

fn blocked() -> Error {
	Error::Conflict("Node purge cannot verify a recovery registration dependency; retain its current trust and inspect the recovery evidence".into())
}

/// Exact counterpart addresses for a permanent local owner. The caller holds
/// its policy/capacity locks; destructive purge additionally holds the atomic
/// gate in this same transaction. No Node catalog or deletion-history lookup is
/// used, so this also supports administration of an existing retained row.
/// Missing required current trust is an integrity failure, never synthesized.
/// The conservative global journal read is unbounded and keeps those rows
/// shared-locked until this transaction ends; file batch size does not bound it.
pub async fn registration_sources_in(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	tenant: &str,
	node: &str,
) -> Result<Vec<String>> {
	registration_sources_with_planned_in(tx, deployment, tenant, node, &[]).await
}

/// Planned sources come only from the same in-TX admission projection used by
/// Rows capture; validate them before any physical unlink.
pub(crate) async fn registration_sources_with_planned_in(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	tenant: &str,
	node: &str,
	planned: &[String],
) -> Result<Vec<String>> {
	let name = NodeName::parse(node).map_err(|_| blocked())?;
	let owner = deployment.node(name);
	// Discover sources unlocked first so blocking locks follow ADR 0256 order:
	// NodeNames (170) -> NodeRegistrations (190) -> AtomicCoordinators (840)
	// -> AuthorizationRemoteTerminalReceipts (1339). AtomicParticipants (35) rank
	// before all of them, so those are taken only when they are free.
	let mut sources = discover_sources(tx, deployment, &owner, tenant, false).await?;
	let receipt_sources: Vec<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("source_node"))
			.from(Alias::new("authorization_remote_terminal_receipts"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	for source in receipt_sources.iter().chain(planned) {
		let source = NodeAddress::parse(source).map_err(|_| blocked())?;
		if source == owner {
			return Err(blocked());
		}
		if &source.deployment == deployment {
			let holder = super::node_registrations::name_tenant(tx, source.node.as_str())
				.await?
				.ok_or_else(blocked)?;
			if holder == tenant {
				continue;
			}
		}
		sources.insert(source.to_string());
	}
	if sources.is_empty() {
		return Ok(Vec::new());
	}
	if !hold_name(tx, tenant, node).await? {
		return Err(blocked());
	}
	for source in &sources {
		let address = NodeAddress::parse(source).map_err(|_| blocked())?;
		let registration = super::node_registrations::get_locked(tx, tenant, node, &address, true)
			.await?
			.ok_or_else(blocked)?;
		if &address.deployment == deployment {
			if !matches!(
				&registration.counterpart,
				aidash_domain::nodes::registration::Counterpart::SameDeployment
			) {
				return Err(blocked());
			}
		} else {
			let owner =
				aidash_application::ports::federation::inbound::ReceivingKeyOwner::Registration {
					tenant: aidash_domain::tenancy::TenantName::new(tenant)?,
					node: NodeName::parse(node)?,
					source_node: address,
				};
			let keys = super::receiving_keys::get(tx, &owner)
				.await?
				.ok_or_else(blocked)?;
			keys.keys.current.validate().map_err(|_| blocked())?;
			if let Some(retiring) = &keys.keys.retiring {
				retiring.key.validate().map_err(|_| blocked())?;
				retiring.schedule.validate().map_err(|_| blocked())?;
			}
			let aidash_domain::nodes::registration::Counterpart::OtherDeployment { key, .. } =
				registration.counterpart
			else {
				return Err(blocked());
			};
			if aidash_application::federation::registrations::trusted_keys(&key)?.current
				!= keys.keys.current
			{
				return Err(blocked());
			}
		}
	}
	let locked_sources = discover_sources(tx, deployment, &owner, tenant, true).await?;
	if !locked_sources.is_subset(&sources) {
		return Err(Error::Conflict(
			"Node recovery sources changed during acquisition".into(),
		));
	}
	let receipts = super::peer_admission::terminal::sources_in(tx, tenant, node).await?;
	for source in receipts {
		let source = NodeAddress::parse(&source).map_err(|_| blocked())?;
		if source == owner {
			return Err(blocked());
		}
		if &source.deployment == deployment {
			let holder = super::node_registrations::name_tenant(tx, source.node.as_str())
				.await?
				.ok_or_else(blocked)?;
			if holder == tenant {
				continue;
			}
		}
		if !sources.contains(&source.to_string()) {
			return Err(Error::Conflict(
				"Node recovery receipt sources changed during acquisition".into(),
			));
		}
	}
	Ok(sources.into_iter().collect())
}

async fn discover_sources(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	owner: &NodeAddress,
	tenant: &str,
	lock: bool,
) -> Result<BTreeSet<String>> {
	let mut sources = BTreeSet::new();
	for (resource, table) in [
		(LockResource::AtomicCoordinators, "atomic_coordinators"),
		(LockResource::AtomicParticipants, "atomic_participants"),
	] {
		let mut query = Query::select();
		query.columns(["id", "digest", "manifest"].map(Alias::new));
		if table == "atomic_participants" {
			query.column(Alias::new("coordinator"));
		} else {
			query.column(Alias::new("seed"));
		}
		query
			.from(Alias::new(table))
			.order_by(Alias::new("id"), Order::Asc);
		let rows: Vec<reinhardt::db::backends::Row> = if lock {
			// A Node purge reads them after it locked its peers' admissions.
			let behavior = lock_order::late_in(&mut *tx, resource, &[LockKey::All]).await?;
			lock_order::query_all(
				tx,
				resource,
				vec![LockKey::All],
				LockMode::Share,
				behavior,
				query,
				None,
				Some("id"),
			)
			.await?
			.into_iter()
			.map(crate::database::native::Row::into_inner)
			.collect()
		} else {
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.fetch_all(&sql, convert_values(values)).await?
		};
		for row in rows {
			let id: Uuid = row
				.get("id")
				.map_err(reinhardt::core::exception::Error::from)?;
			let digest: String = row
				.get("digest")
				.map_err(reinhardt::core::exception::Error::from)?;
			let stored_coordinator = if table == "atomic_participants" {
				Some(
					row.get::<String>("coordinator")
						.map_err(reinhardt::core::exception::Error::from)?,
				)
			} else {
				None
			};
			let data = QueryRow::from_backend_row(row).data;
			let (journal, stored, nodes, sealed) = if table == "atomic_coordinators" {
				let manifest: Manifest =
					serde_json::from_value(data["manifest"].clone()).map_err(|_| blocked())?;
				manifest.validate::<Error>().map_err(|_| blocked())?;
				let seed = data["seed"].as_str().ok_or_else(blocked)?;
				let sealed = manifest.sealed_digest(seed).map_err(|_| blocked())?;
				let nodes = manifest
					.participants
					.iter()
					.map(|participant| participant.node_id.clone())
					.collect::<Vec<_>>();
				(manifest.id, manifest.coordinator, nodes, sealed)
			} else {
				let share: Share =
					serde_json::from_value(data["manifest"].clone()).map_err(|_| blocked())?;
				share.validate().map_err(|_| blocked())?;
				let sealed = share.digest().map_err(|_| blocked())?;
				(
					share.id,
					share.coordinator.clone(),
					share.recipients(),
					sealed,
				)
			};
			if journal != id || sealed != digest {
				return Err(blocked());
			}
			let coordinator = NodeAddress::parse(&stored).map_err(|_| blocked())?;
			let participants = nodes
				.iter()
				.map(|node| NodeAddress::parse(node).map_err(|_| blocked()))
				.collect::<Result<Vec<_>>>()?;
			let local = participants
				.iter()
				.find(|participant| &participant.deployment == deployment)
				.ok_or_else(blocked)?;
			let holder = super::node_registrations::name_tenant(tx, local.node.as_str()).await?;
			if holder.is_none() || (local == owner && holder.as_deref() != Some(tenant)) {
				return Err(blocked());
			}
			if table == "atomic_coordinators" {
				if &coordinator.deployment != deployment || local != &coordinator {
					return Err(blocked());
				}
				if &coordinator == owner {
					sources.extend(
						participants
							.iter()
							.filter(|participant| &participant.deployment != deployment)
							.map(ToString::to_string),
					);
				}
			} else {
				if stored_coordinator.as_deref() != Some(stored.as_str()) {
					return Err(blocked());
				}
				if local == owner && &coordinator.deployment != deployment {
					sources.insert(coordinator.to_string());
				}
			}
		}
	}
	Ok(sources)
}

/// Holds the permanent claim of `tenant` on the Node name `node` until the
/// transaction ends. A caller that also locks the Node's deletion takes it
/// before that row (ADR 0256).
pub(crate) async fn hold_name(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
) -> Result<bool> {
	Ok(lock_order::query_optional(
		tx,
		LockResource::NodeNames,
		vec![LockKey::Text(node.to_owned())],
		LockMode::KeyShare,
		None,
		Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("node_names"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("name").eq(Expr::value(node)))
			.to_owned(),
		None,
	)
	.await?
	.is_some())
}
