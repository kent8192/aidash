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

mod connections;
