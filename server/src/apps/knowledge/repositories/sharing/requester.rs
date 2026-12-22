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
	let requester: Option<String> = native::query_scalar(
		&crate::database::gateway_locks::select(
			tx,
			Query::select()
				.column(("authorization_threads", "owner_subject"))
				.from(Alias::new("authorization_threads"))
				.inner_join(
					Alias::new("threads"),
					Expr::col(("threads", "id")).equals(("authorization_threads", "thread_id")),
				)
				.and_where(Expr::col(("threads", "id")).eq(Expr::value(reader)))
				.and_where(Expr::col(("authorization_threads", "tenant")).eq(tenant.as_str()))
				.and_where(Expr::col(("threads", "tenant")).eq(tenant.as_str()))
				.and_where(Expr::col(("threads", "deleted_at")).is_null())
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_requester(?)",
			vec![Expr::value(reader).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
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
	let node: Option<String> = native::query_scalar(
		&crate::database::gateway_locks::select(
			tx,
			Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(source.thread)))
				.and_where(Expr::col("tenant").eq(tenant.as_str()))
				.and_where(Expr::col("deleted_at").is_null())
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_source_thread(?)",
			vec![Expr::value(source.thread).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	let Some(node) = node else { return Ok(false) };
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
