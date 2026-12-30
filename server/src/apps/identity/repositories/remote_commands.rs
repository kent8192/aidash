//! Scoped command reads retain the current native Access and durable replay query.
use crate::authorization::access::Access;
use aidash_application::{Result, ports::authorization::commands::RemoteCommandScope};
use aidash_domain::{Task, identity::commands::Binding, policy::Resource};
use async_trait::async_trait;
use reinhardt::query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) runtime: &'a crate::federation::Federation,
	pub(crate) bindings: Option<&'a aidash_domain::registry::bindings::BindingSnapshot>,
	pub(crate) confirmed_input:
		Option<&'a aidash_domain::federation::execution::node_handoff::ConfirmedInput>,
	/// Set by a successful terminal effect for its one final lease check.
	ending_grant: Option<Uuid>,
}

impl<'a> Scope<'a> {
	pub(crate) fn new(runtime: &'a crate::federation::Federation, access: &'a mut Access) -> Self {
		Self {
			access,
			runtime,
			bindings: None,
			confirmed_input: None,
			ending_grant: None,
		}
	}
}

/// A signed peer can confirm only its own exact, already committed cancellation.
/// No Task contents or general authority survive revocation.
pub(crate) async fn cancelled_attempt(
	outside: &mut aidash_application::OutsideTx,
	f: &crate::federation::Federation,
	admitted: &aidash_application::federation::inbound::Admitted,
	grant: Uuid,
	admission: Uuid,
	attempt: Uuid,
) -> crate::Result<bool> {
	use reinhardt::query::{JoinType, QueryStatementBuilder, TableRef};
	let scope = aidash_application::tenancy::TenancyScope::tenant(admitted.tenant.as_str())?;
	let query = Query::select()
		.column(("s", "attempt_id"))
		.from_as(Alias::new("authorization_remote_grants"), Alias::new("g"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(
				Alias::new("authorization_remote_execution"),
				Alias::new("b"),
			),
			Expr::col(("b", "grant_id"))
				.equals(("g", "id"))
				.and(Expr::col(("b", "tenant")).equals(("g", "tenant")))
				.and(Expr::col(("b", "task_id")).equals(("g", "task_id"))),
		)
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("execution_task_settlements"), Alias::new("s")),
			Expr::col(("s", "run_id"))
				.equals(("b", "admission_id"))
				.and(Expr::col(("s", "tenant")).equals(("g", "tenant")))
				.and(Expr::col(("s", "task_id")).equals(("g", "task_id"))),
		)
		.and_where(Expr::col(("g", "id")).eq(Expr::value(grant)))
		.and_where(Expr::col(("g", "tenant")).eq(admitted.tenant.as_str()))
		.and_where(Expr::col(("g", "node")).eq(admitted.receiver.node.as_str()))
		.and_where(Expr::col(("g", "node_id")).eq(admitted.sender.to_string()))
		.and_where(Expr::col(("g", "revoked")).eq(true))
		.and_where(Expr::col(("b", "admission_id")).eq(Expr::value(admission)))
		.and_where(Expr::col(("s", "attempt_id")).eq(Expr::value(attempt)))
		.and_where(Expr::col(("s", "disposition_kind")).eq("cancelled"))
		.and_where(Expr::col(("s", "completion_message_id")).is_null())
		.to_string(PostgresQueryBuilder);
	let found: Option<Uuid> = crate::database::native::query_scalar(&query)
		.scalar_optional(f.store.pool.in_scope_with(outside, &scope))
		.await?;
	Ok(found == Some(attempt))
}

pub(crate) async fn previous_replay(
	access: &mut Access,
	grant: Uuid,
	key: &str,
) -> crate::Result<Option<(String, Value)>> {
	crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("digest"), Alias::new("result")])
			.from(Alias::new("authorization_remote_commands"))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.and_where(Expr::col("request_key").eq(key))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "result"])
	.fetch_optional(&mut **access.tx)
	.await
}

pub(crate) async fn persist_replay(
	access: &mut Access,
	grant: Uuid,
	task: Uuid,
	key: &str,
	digest: &str,
	result: &Value,
) -> crate::Result<()> {
	let current: i64 = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	crate::database::native::query(
		&Query::update()
			.table(Alias::new("authorization_remote_execution"))
			.value(Alias::new("task_revision"), current)
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("authorization_remote_commands"))
			.columns(["grant_id", "request_key", "digest", "result", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(grant))
					.expr(Expr::value(key))
					.expr(Expr::value(digest))
					.expr(Expr::value(result.clone()))
					.expr(crate::database::scope::tenant())
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}

#[async_trait]
impl RemoteCommandScope for Scope<'_> {
	async fn binding(&mut self, grant: Uuid) -> Result<Option<Binding>> {
		crate::authorization::remote::execution::binding(self.access, grant)
			.await
			.map(|bound| {
				bound.map(|bound| Binding {
					admission_id: bound.admission_id,
					task_id: bound.task_id,
				})
			})
			.map_err(Into::into)
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		self.access.task_read(id).await.map_err(Into::into)
	}
	async fn previous(&mut self, grant: Uuid, key: &str) -> Result<Option<(String, Value)>> {
		previous_replay(self.access, grant, key)
			.await
			.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn require_builtin(&mut self, tool: &str) -> Result<()> {
		self.access
			.require(
				&self.access.resource(
					"tool",
					self.bindings
						.ok_or(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?
						.operation(tool)?
						.identity
						.resource_id(),
					json!({}),
				),
				"tool.invoke",
			)
			.await
			.map_err(Into::into)
	}
}

use reinhardt::query::QueryStatementBuilder as _;

mod effects;

pub(crate) mod search;

pub(crate) mod humans;

pub(crate) mod connections;
