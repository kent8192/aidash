//! An audience revision owes a separate, cross-Tenant delivery. Keep its
//! private request with the publisher. Consume it atomically with all copies.
use super::storage::put;
use crate::{Error, Result, database::native::Transaction};
use aidash_domain::marketplace::{definitions::key, events};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

// Existing request keys are digests. A reserved namespace also keeps old
// request readers from mistaking these documents for their own receipts.
const PREFIX: &str = "audience-delivery-v1:";

#[derive(Debug, Clone)]
pub(crate) struct Ticket {
	pub tenant: String,
	key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pending {
	package: String,
	revision: i64,
	joined: BTreeSet<String>,
	members: BTreeSet<String>,
}

impl Pending {
	fn key(&self) -> String {
		format!("{PREFIX}{}:{:019}", key(&self.package), self.revision)
	}

	pub(crate) fn notices(self, owner: &str) -> Vec<events::Announcement> {
		vec![
			events::Announcement {
				kind: events::PUBLISHED,
				payload: events::published_payload(&self.package, owner),
				tenants: self.joined,
			},
			events::Announcement {
				kind: events::DISTRIBUTION_CHANGED,
				payload: events::distribution_changed_payload(&self.package, owner, self.revision),
				tenants: self.members,
			},
		]
	}
}

pub(crate) async fn stage(
	tx: &mut Transaction,
	owner: &str,
	package: &str,
	revision: i64,
	notices: Vec<events::Announcement>,
) -> Result<Option<Ticket>> {
	if notices.is_empty() {
		return Ok(None);
	}
	let mut pending = Pending {
		package: package.to_owned(),
		revision,
		joined: BTreeSet::new(),
		members: BTreeSet::new(),
	};
	for notice in notices {
		match notice.kind {
			events::PUBLISHED => pending.joined.extend(notice.tenants),
			events::DISTRIBUTION_CHANGED => pending.members.extend(notice.tenants),
			_ => return Err(Error::Internal("unsupported Marketplace delivery".into())),
		}
	}
	if !pending.joined.is_subset(&pending.members) || pending.members.contains(owner) {
		return Err(Error::Internal("invalid Marketplace recipients".into()));
	}
	let ticket = Ticket {
		tenant: owner.to_owned(),
		key: pending.key(),
	};
	put(tx, "marketplace_requests", &ticket.key, &pending).await?;
	Ok(Some(ticket))
}

/// The HTTP continuation and recovery service can race. Only one takes the
/// request. Never skip a prior revision of the same package, even if locked.
pub(crate) async fn take(
	tx: &mut dyn TransactionExecutor,
	ticket: Option<&Ticket>,
	cursor: &mut Option<Ticket>,
) -> Result<Option<(Ticket, Pending)>> {
	let older = Query::select()
		.column(("earlier", "key"))
		.from_as("marketplace_requests", "earlier")
		.and_where(Expr::col(("earlier", "tenant")).equals(("pending", "tenant")))
		.and_where(Expr::col(("earlier", "key")).lt(Expr::col(("pending", "key"))))
		.and_where(Expr::cust(
			"split_part(earlier.key, ':', 2) = split_part(pending.key, ':', 2)",
		))
		.and_where(Expr::col(("earlier", "key")).like(format!("{PREFIX}%")))
		.to_owned();
	let mut query = Query::select();
	query
		.columns(["tenant", "key", "document"])
		.from_as("marketplace_requests", "pending")
		.and_where(Expr::col("key").like(format!("{PREFIX}%")))
		.and_where(Expr::exists(older).not())
		.order_by("tenant", Order::Asc)
		.order_by("key", Order::Asc)
		.limit(1);
	if let Some(ticket) = ticket {
		query
			.and_where(Expr::col("tenant").eq(ticket.tenant.as_str()))
			.and_where(Expr::col("key").eq(ticket.key.as_str()));
	} else if let Some(after) = cursor.as_ref() {
		// At most one revision per package in a pass. Newer revisions
		// can keep arriving while the service is draining the old ones.
		let end = after
			.key
			.rsplit_once(':')
			.map(|(package, _)| format!("{package}:{:019}", i64::MAX));
		query.and_where(
			Expr::col("tenant")
				.gt(after.tenant.as_str())
				.or(Expr::col("tenant")
					.eq(after.tenant.as_str())
					.and(Expr::col("key").gt(end.as_deref().unwrap_or(&after.key)))),
		);
	}
	let key = ticket.map_or(crate::database::lock_order::LockKey::All, |ticket| {
		crate::database::lock_order::LockKey::Text(format!("{}:{}", ticket.tenant, ticket.key))
	});
	let Some(row) = crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::MarketplaceRequests,
		vec![key],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		query,
		None,
	)
	.await?
	else {
		*cursor = None;
		return Ok(None);
	};
	let row = reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner());
	let ticket = Ticket {
		tenant: serde_json::from_value(row.data["tenant"].clone())?,
		key: serde_json::from_value(row.data["key"].clone())?,
	};
	// Advance even on a malformed document, failed FK probe or rollback.
	// The request itself stays durable and eligible on the next pass.
	*cursor = Some(ticket.clone());
	let pending: Pending = serde_json::from_value(row.data["document"].clone())?;
	if pending.key() != ticket.key
		|| !pending.joined.is_subset(&pending.members)
		|| pending.members.contains(&ticket.tenant)
	{
		return Err(Error::Internal(
			"invalid Marketplace delivery request".into(),
		));
	}
	let (sql, args) = Query::delete()
		.from_table("marketplace_requests")
		.and_where(Expr::col("tenant").eq(ticket.tenant.as_str()))
		.and_where(Expr::col("key").eq(ticket.key.as_str()))
		.build(PostgresQueryBuilder);
	if tx.execute(&sql, convert_values(args)).await?.rows_affected != 1 {
		return Err(Error::Internal(
			"Marketplace delivery lost its request".into(),
		));
	}
	Ok(Some((ticket, pending)))
}
