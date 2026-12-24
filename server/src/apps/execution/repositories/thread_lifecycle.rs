//! Native tombstones and thread locks retain the original ordered query expressions.
use crate::apps::execution::capabilities::serializers::thread_lifecycle::DeleteThread as NativeDeleteThread;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{Error as NativeError, Result as NativeResult};
use crate::{
	apps::execution::capabilities::services::{records, sessions},
	authorization::access::Access,
	store::Store,
};
use aidash_application::{Result, ports::capabilities::thread_lifecycle::ThreadScope};
use aidash_domain::capabilities::thread_lifecycle::DeleteThread;
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, IntoIden as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) store: &'a Store,
	pub(crate) access: &'a mut Access,
}

fn card_threads(thread: Uuid) -> reinhardt::query::SelectStatement {
	Query::select()
		.column("id")
		.from("threads")
		.cond_where(
			Condition::any()
				.add(Expr::col("id").eq(Expr::value(thread)))
				.add(Expr::col("card_thread_id").eq(Expr::value(thread))),
		)
		.to_owned()
}

pub(crate) async fn visible(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> NativeResult<()> {
	let tombstone: Option<Uuid> = {
		let query_bind_1 = thread;
		crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("core_records"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("kind")))
						.eq(Expr::cust("'thread_tombstone'")),
				)
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
	};
	if tombstone.is_some() {
		return Err(NativeError::NotFound("thread unavailable".into()));
	}
	Ok(())
}
impl From<NativeDeleteThread> for DeleteThread {
	fn from(value: NativeDeleteThread) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
		}
	}
}
#[async_trait]
impl aidash_application::ports::capabilities::thread_lifecycle::DeletionAuthority for Scope<'_> {
	async fn decide(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		action: &str,
	) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn node_resource(&mut self, thread: Uuid) -> Result<aidash_domain::policy::Resource> {
		let node = self.access.thread_node(thread).await?;
		Ok(self
			.access
			.resource("node", node.as_str(), serde_json::json!({})))
	}
}
#[async_trait]
impl ThreadScope for Scope<'_> {
	fn principal(&self) -> &str {
		&self.access.identity.subject
	}
	async fn serialize(&mut self) -> Result<()> {
		serialize(self.access).await.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<aidash_domain::policy::Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn require(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		action: &str,
	) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn visible_thread(&mut self, thread: Uuid) -> Result<()> {
		visible(&mut self.access.tx, thread)
			.await
			.map_err(Into::into)
	}
	async fn record_tombstone(&mut self, thread: Uuid) -> Result<()> {
		records::insert(
			self.access,
			thread,
			None,
			"thread_tombstone",
			"deleted",
			serde_json::json!({"thread_id":thread}),
			None,
		)
		.await?;
		Ok(())
	}
	async fn cached(&mut self, key: Uuid, digest: &str) -> Result<Option<Value>> {
		sessions::cached(self.access, key, digest)
			.await
			.map_err(Into::into)
	}
	async fn cache(&mut self, key: Uuid, digest: &str, result: &Value) -> Result<()> {
		sessions::cache(self.access, key, digest, result)
			.await
			.map_err(Into::into)
	}
	async fn lock_for_deletion(&mut self, thread: Uuid) -> Result<()> {
		// Serialization has already taken the Tenant sharing lock. Cancelling
		// the work below writes the Card's team, so the heads come first (ADR
		// 0256). A caller that locked the Thread's authority is refused instead
		// of waiting for a busy Card.
		let cards: Vec<Uuid> = crate::database::native::query_scalar(
			&card_threads(thread).to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **self.access.tx)
		.await?;
		crate::apps::execution::models::CardHead::lock_all_ordered(self.access.tx.as_mut(), cards)
			.await?;
		// Reserve the Card and then its trigger targets without waiting.
		let mut root_query = Query::select();
		root_query
			.column("id")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.and_where(Expr::col("deleted_at").is_null());
		let root: Option<Uuid> = lock_order::scalar_optional(
			self.access.tx.as_mut(),
			LockResource::Threads,
			vec![LockKey::Uuid(thread)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			root_query,
		)
		.await?;
		if root.is_none() {
			return Err(NativeError::NotFound("thread".into()).into());
		}
		let mut nested_query = Query::select();
		nested_query
			.column("id")
			.from("threads")
			.and_where(Expr::col("card_thread_id").eq(Expr::value(thread)))
			.order_by("id", Order::Asc);
		lock_order::locked_ids(
			self.access.tx.as_mut(),
			LockResource::Threads,
			vec![LockKey::Uuid(thread)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			nested_query,
			"id",
		)
		.await?;
		Ok(())
	}
	async fn mark_deleted(&mut self, thread: Uuid) -> Result<()> {
		// Mark the Card first. Its trigger propagates the tombstone and its
		// child rows stay locked while their storage cleanup is scheduled.
		lock_order::execute_update_for_mode(
			self.access.tx.as_mut(),
			LockResource::Threads,
			vec![LockKey::Uuid(thread)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value(Alias::new("scratch_wipe_requested"), true)
					.value_expr(Alias::new("deleted_at"), Expr::cust("CURRENT_TIMESTAMP"))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.and_where(Expr::col("deleted_at").is_null());
			},
		)
		.await?;
		let nested_ids: Vec<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column("id")
				.from("threads")
				.and_where(Expr::col("card_thread_id").eq(Expr::value(thread)))
				.order_by("id", Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **self.access.tx)
		.await?;
		if !nested_ids.is_empty() {
			lock_order::execute_update_for_mode(
				self.access.tx.as_mut(),
				LockResource::Threads,
				nested_ids.iter().copied().map(LockKey::Uuid).collect(),
				LockMode::NoKeyUpdate,
				false,
				|update| {
					update
						.value(Alias::new("scratch_wipe_requested"), true)
						.and_where(
							Expr::col("id").is_in(nested_ids.iter().copied().map(Expr::value)),
						);
				},
			)
			.await?;
		}
		Ok(())
	}
	async fn delete_attachments(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<()> {
		let ids = crate::database::native::query_scalar::<Uuid>(
			&card_threads(thread).to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **self.access.tx)
		.await?;
		crate::apps::knowledge::repositories::memory_documents::phase2::delete_inputs(
			outside,
			self.access.tx.native_mut(),
			&self.access.identity.tenant,
			&ids,
			false,
		)
		.await?;

		let affected = card_threads(thread);
		// Indexed images leave their own Thread index with their attachments.
		let images = Query::select()
			.columns(["id", "thread_id"])
			.from("channel_attachments")
			.and_where(Expr::col("thread_id").in_subquery(affected.clone()))
			.and_where(Expr::col("media_type").like("image/%"))
			.to_string(PostgresQueryBuilder);
		let images = crate::database::native::query_as::<(Uuid, Uuid)>(&images)
			.columns(&["id", "thread_id"])
			.fetch_all(&mut **self.access.tx)
			.await?;
		{
			let mut lease =
				crate::apps::knowledge::repositories::access::Lease::Inherited(&mut *self.access);
			for (image, source) in images {
				crate::apps::knowledge::repositories::attachment_images::retire(
					&mut lease, source, image,
				)
				.await?;
			}
		}
		let query = Query::delete()
			.from_table("channel_attachments")
			.and_where(Expr::col("thread_id").in_subquery(affected))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query)
			.execute(&mut **self.access.tx)
			.await?;
		Ok(())
	}
	async fn stop_schedules(&mut self, thread: Uuid) -> Result<()> {
		let tenant = self.access.identity.tenant.clone();
		crate::apps::workspaces::services::duties::stop_for_thread(
			&mut **self.access.tx,
			&tenant,
			thread,
		)
		.await?;
		Ok(())
	}
	async fn stop_work(&mut self, thread: Uuid) -> Result<()> {
		let store = self.store;
		let result: NativeResult<()> = async {
			use super::store::finalization;
			let tasks = finalization::active(
				&mut **self.access.tx,
				Expr::col("thread_id").eq(Expr::value(thread)),
			)
			.await?;
			// The Runs of every Task share one key order.
			finalization::task_inboxes(
				&mut **self.access.tx,
				&tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
			)
			.await?;
			let terminal = ["COMPLETED", "FAILED", "CANCELLED"];
			let mut runs_query = Query::select();
			runs_query
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("thread_id").in_subquery(card_threads(thread)))
				.and_where(Expr::col(Alias::new("phase")).is_not_in(terminal))
				.order_by(Alias::new("id"), Order::Asc);
			let runs: Vec<Uuid> = lock_order::locked_ids(
				self.access.tx.as_mut(),
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(thread)],
				LockMode::Update,
				Some(NonBlocking::Nowait),
				runs_query,
				"id",
			)
			.await?;
			// Lock every end before the first control event takes the event
			// lock, as a Node's cancellation does.
			for run in &runs {
				super::subnodes::lock_for_end(&mut **self.access.tx, *run).await?;
			}
			for task in &tasks {
				finalization::after_runs(&mut **self.access.tx, task).await?;
			}
			for run in runs {
				// A creator's cascade may
				// already have cancelled the Run.
				let open: bool = crate::database::native::query_scalar(
					&Query::select()
						.expr(Expr::exists(
							Query::select()
								.expr(Expr::value(1_i32))
								.from(Alias::new("task_executions"))
								.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)))
								.and_where(Expr::col(Alias::new("phase")).is_not_in(terminal))
								.and_where(
									Expr::col(Alias::new("control")).ne(Expr::value("CANCELLED")),
								)
								.to_owned(),
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **self.access.tx)
				.await?;
				if open
					&& !super::subnodes::protected_child(
						&mut **self.access.tx,
						run,
						aidash_domain::ControlSource::Tenant,
					)
					.await?
				{
					store
						.control_in_as(
							&mut **self.access.tx,
							run,
							aidash_domain::RunControlAction::Cancel,
							aidash_domain::ControlSource::Tenant,
						)
						.await?;
				}
			}
			for task in tasks {
				if super::interventions::task_protected(&mut **self.access.tx, task.id, true)
					.await?
				{
					continue;
				}
				store
					.transition_in(
						&mut self.access.tx,
						task.id,
						task.revision,
						task.owner.as_deref().unwrap_or("thread-deletion"),
						aidash_domain::TaskStatus::Cancelled,
						// Whoever deletes a Thread ends its Tasks.
						&super::settlement::terminal::Ending::cancelled(
							aidash_domain::settlement::CancelReason::RequesterCancelled,
						),
					)
					.await?;
			}
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		self.store
			.event(&mut self.access.tx, Some(thread), kind, data)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}

async fn serialize(access: &mut Access) -> NativeResult<()> {
	let key = format!("core-share:{}", access.identity.tenant);
	lock_order::advisory_xact(
		access.tx.as_mut(),
		LockResource::AdvisoryCoreShare,
		LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await
}
