//! A Run's execution lease and its requester's right to read the source are
//! separate requirements. Evaluate the latter as the Thread's recorded owner
//! even for an uncredentialled worker, holding the same transaction as delivery.
use super::*;
use crate::apps::identity::repositories::{nodes, visibility::threads::locked_thread_owner};
use aidash_application::authorization::{
	Snapshot,
	threads::{ThreadReadPolicy, read_decisions},
};
use aidash_domain::{memory::Bank, policy::Resource};
use serde_json::{Value, json};
use uuid::Uuid;

struct Requester<'a> {
	tx: &'a mut dyn TransactionExecutor,
	policy: Snapshot,
	subject: String,
	tenant: &'a str,
	node: String,
	environment: Value,
}
#[async_trait::async_trait]
impl ThreadReadPolicy for Requester<'_> {
	fn reader(&self) -> (&str, &str) {
		(self.tenant, &self.subject)
	}
	fn read_policy(&self) -> &Snapshot {
		&self.policy
	}
	fn read_environment(&self) -> &Value {
		&self.environment
	}
	fn person(&self) -> bool {
		// This is the Thread requester's direct view. The execution grant
		// independently authorizes the bank and cannot inherit this fallback.
		true
	}
	async fn node_for_read(&mut self, _: Uuid) -> aidash_application::Result<Resource> {
		let node = nodes::get_live(self.tx, self.tenant, &self.node).await?;
		Ok(Resource {
			tenant: self.tenant.into(),
			kind: "node".into(),
			id: self.node.clone(),
			attributes: nodes::policy_attributes(&node.label, node.default),
		})
	}
}
pub(crate) async fn may_read(
	lease: &mut super::super::access::Lease<'_>,
	reader: Uuid,
	source: &Bank,
) -> Result<bool> {
	let tx = lease.tx();
	let tenant = &source.tenant;
	let policy = match crate::authorization::Authorization::load_with_mode(tx, tenant, false).await
	{
		Ok(policy) => policy,
		Err(Error::NotFound(_)) => return Ok(false),
		Err(error) => return Err(error),
	};
	// Pre-lock Threads (1560) in SortedIds order so `reader` and
	// `source.thread` never invert regardless of UUID order.
	let thread_ids: lock_order::SortedIds<Uuid> = [reader, source.thread].into_iter().collect();
	let mut node = None;
	for tid in thread_ids.iter().copied() {
		let mut query = Query::select();
		query
			.column(Alias::new("node"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(tid)))
			.and_where(Expr::col("tenant").eq(tenant.as_str()))
			.and_where(Expr::col("deleted_at").is_null());
		let found = if lock_order::is_held(
			tx,
			LockResource::Threads,
			&LockKey::Uuid(tid),
			LockMode::NoKeyUpdate,
		) {
			// Our transaction already holds a stronger lock on this Thread.
			native::query(&query.to_string(PostgresQueryBuilder))
				.fetch_optional(&mut **tx)
				.await?
		} else {
			lock_order::queries::gateway_select_optional(
				tx,
				query,
				GatewayLock::SourceThread(tid).late(),
			)
			.await?
		};
		if found.is_none() {
			return Ok(false);
		}
		if tid == source.thread {
			node = Some(found.unwrap().try_get::<String>("node")?);
		}
	}
	let Some(node) = node else {
		return Ok(false);
	};
	// Now lock AuthorizationThreads (1570) in canonical order: `reader` and
	// `source.thread` already hold Threads (1560, Share or NoKeyUpdate).
	let mut requester_query = Query::select();
	requester_query
		.column(("authorization_threads", "owner_subject"))
		.from(Alias::new("authorization_threads"))
		.inner_join(
			Alias::new("threads"),
			Expr::col(("threads", "id")).equals(("authorization_threads", "thread_id")),
		)
		.and_where(Expr::col(("threads", "id")).eq(Expr::value(reader)))
		.and_where(Expr::col(("authorization_threads", "tenant")).eq(tenant.as_str()))
		.and_where(Expr::col(("threads", "tenant")).eq(tenant.as_str()))
		.and_where(Expr::col(("threads", "deleted_at")).is_null());
	let thread_pinned = lock_order::is_held(
		tx,
		LockResource::Threads,
		&LockKey::Uuid(reader),
		LockMode::NoKeyUpdate,
	);
	let auth_pinned = lock_order::is_held(
		tx,
		LockResource::AuthorizationThreads,
		&LockKey::Uuid(reader),
		LockMode::Share,
	);
	let requester: Option<String> = if thread_pinned && auth_pinned {
		native::query(&requester_query.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	} else if thread_pinned {
		let mut auth_only = Query::select();
		auth_only
			.column(("authorization_threads", "owner_subject"))
			.from(Alias::new("authorization_threads"))
			.and_where(Expr::col(("authorization_threads", "thread_id")).eq(Expr::value(reader)))
			.and_where(Expr::col(("authorization_threads", "tenant")).eq(tenant.as_str()));
		let keys = vec![LockKey::Uuid(reader)];
		let behavior = lock_order::late(tx, LockResource::AuthorizationThreads, &keys);
		lock_order::query_optional(
			tx.as_mut(),
			LockResource::AuthorizationThreads,
			keys,
			LockMode::Share,
			behavior,
			auth_only,
			None,
		)
		.await?
	} else {
		lock_order::queries::gateway_select_optional(
			tx,
			requester_query,
			GatewayLock::Requester(reader).late(),
		)
		.await?
	}
	.map(|row| row.try_get("owner_subject"))
	.transpose()?;
	let Some(subject) = requester else {
		return Ok(false);
	};
	match crate::authorization::identity::require_live_subject(&mut **tx, &policy, &subject).await {
		Ok(()) => {}
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	}
	let Some(owner) = locked_thread_owner(tx, tenant, source.thread, &subject).await? else {
		return Ok(false);
	};
	let mut requester = Requester {
		tx: &mut **tx,
		policy,
		tenant,
		subject,
		node,
		environment: json!({"node_id":aidash_domain::nodes::deployment_of(&source.home),"transport":"api"}),
	};
	Ok(
		read_decisions(&mut requester, source.thread, "thread.read", Some(&owner))
			.await?
			.0,
	)
}
