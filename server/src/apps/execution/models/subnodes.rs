//! Persistent Run-scoped Subnodes, membership, and Tenant limits.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "subnodes")]
#[derive(Serialize, Deserialize)]
pub struct SubnodeRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "subnodes_creator_run_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub creator_run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field]
	pub creator_task_id: Uuid,
	#[field(field_type = "text")]
	pub creator_agent_id: String,
	#[field(field_type = "text")]
	pub creator_agent_version: String,
	#[field(field_type = "text", null = true)]
	pub leader_agent_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub leader_agent_version: Option<String>,
	#[field]
	pub allowance: Json<Value>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "subnodes_thread_fkey",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text", null = true)]
	pub title: Option<String>,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub ended_reason: Option<String>,
	#[field(field_type = "text")]
	pub creation_key: String,
	#[field(field_type = "text")]
	pub creation_fingerprint: String,
}

impl SubnodeRecord {
	/// The Run's Subnodes and the Threads of its explicitly delivered inputs.
	/// The flag marks the latter so the provenance walk also checks Thread policy.
	pub(crate) async fn threads_of_run(
		tx: impl crate::database::native::Executor,
		tenant: &str,
		run: Uuid,
	) -> crate::Result<Vec<(Uuid, bool)>> {
		use reinhardt::query::{Condition, JoinType, TableRef};
		let own = Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned();
		crate::database::native::query_as(
			&Query::select()
				.column(Alias::new("thread_id"))
				.expr_as(Expr::val(false), Alias::new("delivered_input"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(
					Expr::col("creator_run_id")
						.eq(Expr::value(run))
						.or(Expr::col("thread_id").in_subquery(own.clone())),
				)
				.union_all(
					super::RunInput::delivered_inputs(run)
						.column(("messages", "thread_id"))
						.expr(Expr::val(true))
						.distinct()
						.to_owned(),
				)
				// A private link can be outside the inherited lease. Open it for
				// proof only when this Run actually read a delivered message.
				.union_all(
					Query::select()
						.column(("r", "thread_id"))
						.expr(Expr::val(true))
						.from_as("authorization_run_reads", "r")
						.join(
							JoinType::InnerJoin,
							TableRef::table_alias(Alias::new("authorization_run_inputs"), Alias::new("i")),
							Condition::all()
								.add(Expr::col(("i", "tenant")).equals(("r", "tenant")))
								.add(Expr::col(("i", "run_id")).equals(("r", "run_id")))
								.add(Expr::col(("i", "thread_id")).equals(("r", "thread_id")))
								.add(Expr::col(("i", "resource_kind")).equals(("r", "resource_kind")))
								.add(Expr::col(("i", "resource_id")).equals(("r", "resource_id"))),
						)
						.and_where(Expr::col(("r", "tenant")).eq(tenant))
						.and_where(Expr::col(("r", "run_id")).eq(Expr::value(run)))
						.and_where(Expr::col(("r", "resource_kind")).eq("message"))
						.and_where(Expr::col(("r", "thread_id")).not_in_subquery(own))
						.distinct()
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["thread_id", "delivered_input"])
		.fetch_all(tx)
		.await
	}

	/// The Run that created the Subnode owning `thread`, if a Subnode owns it.
	pub(crate) async fn creator_of_thread(
		tx: impl crate::database::native::Executor,
		tenant: &str,
		thread: Uuid,
	) -> crate::Result<Option<Uuid>> {
		crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("creator_run_id"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await
	}
}

#[model(app_label = "execution", table_name = "subnode_members")]
#[derive(Serialize, Deserialize)]
pub struct SubnodeMemberRecord {
	#[field(primary_key = true)]
	pub subnode_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub agent_version: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "subnode_members_added_by_fkey",
		db_index = false
	)]
	pub added_by_run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field]
	pub added_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "subnode_limits")]
#[derive(Serialize, Deserialize)]
pub struct SubnodeLimitRecord {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field]
	pub remote_runs_may_create: bool,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub updated_by: String,
}

use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use aidash_domain::{
	registry::EntityRef,
	subnodes::{EndReason, Member, State, Subnode, SubnodeId, SubnodeLimits},
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

impl SubnodeRecord {
	/// Caller holds the transaction and its thread or creator lock.
	pub(crate) async fn domain(self, tx: &mut dyn TransactionExecutor) -> Result<Subnode> {
		let members = SubnodeMemberRecord::objects()
			.filter(SubnodeMemberRecord::field_tenant().eq(self.tenant.clone()))
			.filter(SubnodeMemberRecord::field_subnode_id().eq(self.id))
			.order_by(&["agent_id"])
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.into_iter()
			.map(|member| Member {
				agent_id: member.agent_id,
				agent_version: member.agent_version,
				added_by_run_id: member.added_by_run_id,
				added_at: member.added_at,
			})
			.collect();
		let state = match self.state.as_str() {
			"active" => State::Active,
			"dissolved" => State::Dissolved,
			_ => return Err(Error::Invalid("invalid persisted Subnode state".into())),
		};
		let ended_reason: Option<EndReason> = self
			.ended_reason
			.map(|value| serde_json::from_value(Value::String(value)))
			.transpose()?;
		Ok(Subnode {
			id: SubnodeId(self.id),
			tenant: self.tenant,
			node: self.node,
			creator_run_id: self.creator_run_id,
			creator_task_id: self.creator_task_id,
			creator_agent: EntityRef {
				id: self.creator_agent_id,
				version: self.creator_agent_version,
			},
			leader: self
				.leader_agent_id
				.zip(self.leader_agent_version)
				.map(|(id, version)| EntityRef { id, version }),
			members,
			allowance: serde_json::from_value(self.allowance.0)?,
			thread_id: self.thread_id,
			title: self.title,
			state,
			created_at: self.created_at,
			ended_at: self.ended_at,
			ended_reason,
		})
	}

	pub(crate) async fn by_key(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		key: &str,
	) -> Result<Option<Self>> {
		Ok(Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.filter(Self::field_creator_run_id().eq(run))
			.filter(Self::field_creation_key().eq(key.to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.pop())
	}

	pub(crate) async fn insert_active(
		tx: &mut dyn TransactionExecutor,
		value: &Subnode,
		key: &str,
		fingerprint: &str,
	) -> Result<()> {
		if value.state != State::Active || value.ended_at.is_some() || value.ended_reason.is_some()
		{
			return Err(Error::Invalid("new Subnode must be active".into()));
		}
		let allowance = serde_json::to_value(&value.allowance)?;
		// The id and the Thread are new, and the caller holds the creator Run that
		// scopes the creation key, so this insert waits for nobody. No other
		// transaction sees the row yet: locking it again here, in any mode, follows
		// no lock order (ADR 0256).
		lock_order::execute_fresh_row(
			tx,
			LockResource::Subnodes,
			LockKey::Uuid(value.id.0),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"creator_run_id",
							"creator_task_id",
							"creator_agent_id",
							"creator_agent_version",
							"leader_agent_id",
							"leader_agent_version",
							"allowance",
							"thread_id",
							"title",
							"state",
							"created_at",
							"creation_key",
							"creation_fingerprint",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(value.id.0),
						Expr::value(value.tenant.clone()),
						Expr::value(value.node.clone()),
						Expr::value(value.creator_run_id),
						Expr::value(value.creator_task_id),
						Expr::value(value.creator_agent.id.clone()),
						Expr::value(value.creator_agent.version.clone()),
						Expr::value(value.leader.as_ref().map(|agent| agent.id.clone())),
						Expr::value(value.leader.as_ref().map(|agent| agent.version.clone())),
						Expr::value(allowance),
						Expr::value(value.thread_id),
						Expr::value(value.title.clone()),
						Expr::value("active"),
						Expr::value(value.created_at),
						Expr::value(key.to_owned()),
						Expr::value(fingerprint.to_owned()),
					]);
			},
		)
		.await?;
		for member in &value.members {
			let row = SubnodeMemberRecord::build()
				.subnode_id(value.id.0)
				.tenant(value.tenant.clone())
				.agent_id(member.agent_id.clone())
				.agent_version(member.agent_version.clone())
				.added_by_run(member.added_by_run_id)
				.added_at(member.added_at)
				.finish();
			SubnodeMemberRecord::objects()
				.insert_with_executor(tx, &row)
				.await
				.map_err(framework)?;
		}
		Ok(())
	}
}

impl SubnodeLimitRecord {
	/// Holds the Tenant whose limits are read or replaced. A caller that also
	/// checks an administrator's identity calls this before that check.
	pub(crate) async fn lock_tenant(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		exclusive: bool,
	) -> Result<()> {
		let mut query = Query::select();
		query
			.column(Alias::new("name"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant.to_owned()));
		lock_order::scalar_optional::<String>(
			tx,
			LockResource::Tenants,
			vec![LockKey::Text(tenant.to_owned())],
			if exclusive {
				LockMode::Update
			} else {
				LockMode::Share
			},
			None,
			query,
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		Ok(())
	}
	pub(crate) async fn get(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<SubnodeLimits> {
		Self::lock_tenant(tx, tenant, false).await?;
		let Some(row) = Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.pop()
		else {
			return Ok(SubnodeLimits::default());
		};
		Ok(SubnodeLimits {
			remote_runs_may_create: row.remote_runs_may_create,
		})
	}
	pub(crate) async fn put(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		updated_by: &str,
		limits: SubnodeLimits,
	) -> Result<SubnodeLimits> {
		Self::lock_tenant(tx, tenant, true).await?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("subnode_limits"))
			.columns(
				[
					"tenant",
					"remote_runs_may_create",
					"updated_at",
					"updated_by",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(tenant),
				IntoValue::into_value(limits.remote_runs_may_create),
				IntoValue::into_value(Utc::now()),
				IntoValue::into_value(updated_by),
			])
			.on_conflict(
				OnConflict::columns(["tenant"])
					.update_columns(["remote_runs_may_create", "updated_at", "updated_by"])
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(limits)
	}
}

/// A completed model tool call. Effects and receipt commit in one transaction.
#[model(app_label = "execution", table_name = "subnode_operation_receipts")]
#[derive(Serialize, Deserialize)]
pub struct SubnodeOperationReceipt {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub call_key: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub fingerprint: String,
	#[field]
	pub result: Json<Value>,
	#[field]
	pub created_at: DateTime<Utc>,
}
impl SubnodeOperationReceipt {
	pub(crate) async fn replay(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		key: &str,
		fingerprint: &str,
	) -> Result<Option<Value>> {
		let row = Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.filter(Self::field_run_id().eq(run))
			.filter(Self::field_call_key().eq(key.to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.pop();
		match row {
			Some(row) if row.fingerprint != fingerprint => Err(Error::Conflict(
				"Subnode call key was reused with different input".into(),
			)),
			Some(row) => Ok(Some(row.result.0)),
			None => Ok(None),
		}
	}
	pub(crate) async fn save(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		key: &str,
		fingerprint: &str,
		result: Value,
	) -> Result<()> {
		let row = Self {
			run_id: run,
			call_key: key.into(),
			tenant: tenant.into(),
			fingerprint: fingerprint.into(),
			result: Json(result),
			created_at: Utc::now(),
		};
		Self::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(framework)
			.map_err(super::subnode_journal::batch::receipt_error)?;
		Ok(())
	}
	/// Replace the result of a receipt saved earlier in this transaction, when
	/// a later step of the same call adds to what it reports (the Conductor
	/// Requests a change resolved, ADR 0240 §3).
	pub(crate) async fn amend(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		key: &str,
		result: Value,
	) -> Result<()> {
		use reinhardt::db::orm::execution::convert_values;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let (sql, values) = Query::update()
			.table(Alias::new(<Self as reinhardt::db::orm::Model>::table_name()))
			.value_expr(Alias::new("result"), Expr::value(result))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("call_key").eq(Expr::value(key)))
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Internal(
				"the receipt to amend is missing in this transaction".into(),
			));
		}
		Ok(())
	}
}
