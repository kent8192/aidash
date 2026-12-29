//! Native persistence and authority adapters for the application agent executor.
use crate::{
	authorization::execution::{Guard, InferenceRecheck},
	database::visibility::VisibilityEpoch,
	federation::{Federation, Home},
	registry::AgentConfig,
	registry::Registry,
	store::{RunStore, Store},
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::{ModelProvider, execution::*},
};
use aidash_domain::{
	model::ModelConfig,
	provider::{
		ContentPart, ModelRequest, ModelResponse, ToolCall,
		progress::{InferenceAttemptId, InferenceProgress, ProgressOutcome},
		usage::{UsageDispatch, UsageOutcome},
	},
	registry::Entry,
	semantic::InputRead,
	*,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

/// Leaves of a Duty event only that it came, without what it says or what its
/// Router made of it.
fn withhold(event: &mut serde_json::Value) {
	if let Some(event) = event.as_object_mut() {
		event.remove("input");
		event.remove("router");
		event.insert("payload".into(), serde_json::Value::Null);
		event.insert(
			"unreadable".into(),
			aidash_domain::duties::skip::RESULT_UNREADABLE.into(),
		);
	}
}

/// What `run_id` was woken for after `after`, read from one snapshot, and which
/// of its Duty events report work of another Thread.
async fn read_wait_events(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	continuation: Option<&aidash_domain::WaitContinuation>,
	after: i64,
	filter: &WaitFilter,
) -> Result<(WaitEvents, Vec<Uuid>)> {
	use reinhardt::db::orm::execution::convert_values;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let upper_bound_gen = if let Some(page) = &continuation {
		page.upper_bound_gen
	} else {
		let (sql, values) = super::wait_events::matching(run_id, after, filter)
			.column(Alias::new("generation"))
			.order_by(Alias::new("generation"), Order::Desc)
			.limit(1)
			.build(PostgresQueryBuilder);
		match tx
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?
		{
			Some(row) => row
				.get("generation")
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?,
			None => after,
		}
	};
	let mut page = super::wait_events::Page::default();
	let mut next_cursor = after;
	'scan: while next_cursor < upper_bound_gen {
		let (sql, values) = super::wait_events::matching(run_id, next_cursor, filter)
			.columns([Alias::new("generation"), Alias::new("reason")])
			.and_where(Expr::col("generation").lte(Expr::value(upper_bound_gen)))
			.order_by(Alias::new("generation"), Order::Asc)
			.limit(64)
			.build(PostgresQueryBuilder);
		let rows = tx
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		if rows.is_empty() {
			break;
		}
		for row in rows {
			let generation = row
				.get("generation")
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
			let reason = row
				.get("reason")
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
			if !page.accept(generation, reason) {
				break 'scan;
			}
			next_cursor = generation;
		}
	}
	let mut events = Vec::new();
	let mut results = Vec::new();
	for (generation, reason) in page.entries {
		if let Some(event) =
			crate::apps::workspaces::repositories::duty_events::event_of_activation(&reason)
		{
			let delivered =
				crate::apps::workspaces::repositories::duty_events::event(tx, run_id, event)
					.await?;
			let (event, kind) = delivered.ok_or_else(|| {
				aidash_application::Error::Conflict("scheduled Duty delivery is unavailable".into())
			})?;
			if event.source.is_work_result() {
				results.push(event.id);
			}
			let mut duty_event = serde_json::json!({
				"kind": "duty_event",
				"event_id": event.id,
				"trigger_id": event.trigger_id,
				"trigger": kind,
				"received_at": event.received_at,
				"payload": event.payload,
			});
			// What the Duty's Router handed this Task, data like the
			// event itself (#1011 D3).
			use aidash_domain::duties::scripts::RouterAction;
			match &event.router {
				Some(RouterAction::Deliver { input, .. }) => {
					duty_event["input"] = serde_json::json!(input);
				}
				// An event under the key this Task was started with (#1659).
				Some(RouterAction::Task {
					title, description, ..
				}) => {
					duty_event["router"] =
						serde_json::json!({"title": title, "description": description});
				}
				Some(RouterAction::Drop {} | RouterAction::Act {}) | None => {}
			}
			events.push(ThreadEvent {
				generation,
				task_id: Uuid::nil(),
				thread_id: None,
				completion_message_id: None,
				status: "duty_event".into(),
				outcome: None,
				outcome_reason: None,
				duty_event: Some(duty_event),
			});
			continue;
		}
		if let Some((label, task)) = reason.split_once(':')
			&& context::recovery::Failure::TASK_INTERVENTIONS.contains(&label)
		{
			events.push(ThreadEvent {
				generation,
				task_id: Uuid::parse_str(task).map_err(|_| {
					aidash_application::Error::Invalid("invalid intervention task".into())
				})?,
				status: label.into(),
				thread_id: None,
				completion_message_id: None,
				outcome: None,
				outcome_reason: None,
				duty_event: None,
			});
			continue;
		}
		let (id, status) = reason
			.strip_prefix("thread_task:")
			.and_then(|value| value.split_once(':'))
			.ok_or_else(|| {
				aidash_application::Error::Invalid("invalid thread activation".into())
			})?;
		let task_id = Uuid::parse_str(id)
			.map_err(|_| aidash_application::Error::Invalid("invalid thread task".into()))?;
		let task = crate::apps::workspaces::repositories::goals::task(tx, task_id, false).await;
		let newest = if task
			.as_ref()
			.is_ok_and(|task| task.status.as_str() == status && task.status.is_terminal())
		{
			let (sql, values) = Query::select()
				.expr(Expr::value(1))
				.from(Alias::new("run_activations"))
				.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
				.and_where(Expr::col("generation").gt(Expr::value(generation)))
				.and_where(Expr::col("reason").like(format!(r"thread\_task:{task_id}:%")))
				.limit(1)
				.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values))
				.await
				.map_err(crate::Error::from)?
				.is_none()
		} else {
			false
		};
		let (thread_id, completion_message_id, outcome, outcome_reason) = match task {
			Ok(task) if newest => {
				let message =
					crate::apps::workspaces::repositories::goals::completion_message_id(tx, &task)
						.await?;
				(
					Some(task.thread_id),
					message,
					task.outcome,
					task.outcome_reason,
				)
			}
			Ok(task) => (Some(task.thread_id), None, None, None),
			Err(crate::Error::ForbiddenBecause(_)) => (None, None, None, None),
			Err(error) => return Err(error.into()),
		};
		events.push(ThreadEvent {
			thread_id,
			completion_message_id,
			generation,
			task_id,
			status: status.to_owned(),
			outcome,
			outcome_reason,
			duty_event: None,
		});
	}
	let events = WaitEvents {
		events,
		next_cursor,
		has_more: page.has_more,
		upper_bound_gen,
	};
	Ok((events, results))
}

impl RunStore {
	/// Save the Run within the step and adopt what was saved. The step's Home
	/// settles under the saved revision.
	async fn checkpoint(
		&self,
		run: &mut Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		*run = Store::save_run(&self.store, &self.scope, run, token, event).await?;
		self.checkpointed
			.store(run.revision, std::sync::atomic::Ordering::Release);
		Ok(())
	}
	/// [`beside_step`] with this Run's Store and scope. No method of the store's
	/// port opens a transaction on the step's own token (`step-lease`).
	async fn beside<T: Send + 'static>(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		work: impl for<'a> FnOnce(
			Store,
			TenancyScope,
			&'a mut aidash_application::OutsideTx,
		) -> futures_util::future::BoxFuture<'a, crate::Result<T>>
		+ Send
		+ 'static,
	) -> Result<T> {
		let (store, scope) = (self.store.clone(), self.scope.clone());
		beside_step(move |outside| work(store, scope, outside)).await
	}
}

#[async_trait]
impl ExecutionStore for RunStore {
	async fn duty_script(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::duties::scripts::TaskScript> {
		use crate::apps::registry::repositories::script_tools::invocation_of_task;
		let task = run.task_id;
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				let tenant = scope.tenant_name().cloned();
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						if let Some(tenant) = tenant
							&& let Some(call) =
								invocation_of_task(&mut **tx, tenant.as_str(), task).await?
						{
							return Ok(aidash_domain::duties::scripts::TaskScript::Tool(call.id));
						}
						crate::apps::workspaces::repositories::duty_scripts::invocation(
							&mut **tx, task,
						)
						.await
					})
					.await
			})
		})
		.await
	}
	async fn unfinished_owned_tasks(&self, run: &Run) -> Result<u64> {
		use crate::apps::workspaces::models::child_flags::unstarted_open;
		use reinhardt::db::orm::execution::convert_values;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let created = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("authorization_task_origins"))
			.and_where(Expr::col("source_run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("task_id").equals((Alias::new("tasks"), Alias::new("id"))))
			.to_owned();
		let delegated = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("authorization_run_outputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("resource_kind").eq("delegated_task"))
			.and_where(Expr::col("resource_id").equals((Alias::new("tasks"), Alias::new("id"))))
			.to_owned();
		let (sql, values) = Query::select()
			.expr_as(Func::count(Expr::col("id").into()), Alias::new("pending"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("status").is_not_in(["COMPLETED", "ABANDONED"]))
			.and_where(Expr::exists(created).or(Expr::exists(delegated)))
			// An Unassigned Task is not unfinished work: nobody is on it.
			.and_where(unstarted_open().not())
			.build(PostgresQueryBuilder);
		let store = self.store.clone();
		let scope = self.scope.clone();
		let values = convert_values(values);
		let pending = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let row = tx
							.fetch_one(&sql, values)
							.await
							.map_err(crate::Error::from)?;
						let pending: i64 = row
							.get("pending")
							.map_err(reinhardt::core::exception::Error::from)
							.map_err(crate::Error::from)?;
						Ok(pending)
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value?;
		Ok(u64::try_from(pending).unwrap_or_default())
	}
	async fn held_work_revision(&self, run: &Run) -> Result<Option<u64>> {
		if run.agent_id == aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let store = self.store.clone();
		let scope = self.scope.clone();
		let run = run.clone();
		let held = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						crate::authorization::execution::conductor::settlement::held_work_revision(
							tx, &run,
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value?;
		Ok(held)
	}
	async fn task_plan_activity(&self, run: &Run) -> Result<Option<PlanActivity>> {
		if run.agent_id != aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let store = self.store.clone();
		let scope = self.scope.clone();
		let run = run.clone();
		let activity = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						// The receiving Run carries the Home IDs. Its Task Plan belongs to the
						// private Card associated with the local admission.
						let thread = if run.is_local(store.deployment.as_str()) {
							run.thread_id
						} else {
							crate::apps::workspaces::repositories::conducted::receiving_thread(
								tx, run.id,
							)
							.await?
							.ok_or(crate::Error::Internal(
								"a Conductor Run has no receiving Thread".into(),
							))?
						};
						crate::apps::identity::services::execution::conductor::plan::activity_cached(
							tx,
							thread,
							store.deployment.as_str(),
							&store.journal_cache,
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value?;
		Ok(activity)
	}
	async fn wait_events(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: &Run,
		after: i64,
		filter: &WaitFilter,
	) -> Result<WaitEvents> {
		let store = self.store.clone();
		let scope = self.scope.clone();
		let run_id = run.id;
		let continuation = run.recovery.wait_continuation.clone();
		let filter = filter.clone();
		let (mut events, results) =
			crate::database::provider_io::try_isolated_root(move |outside| {
				Box::pin(async move {
					// Read eligibility, payloads and current completion records from one snapshot.
					let mut tx = store.pool.begin_serializable_with(outside, &scope).await?;
					match read_wait_events(
						tx.as_mut(),
						run_id,
						continuation.as_ref(),
						after,
						&filter,
					)
					.await
					{
						Ok(events) => {
							tx.commit().await?;
							Ok::<_, aidash_application::Error>(events)
						}
						Err(error) => Err(tx.abandon(error.into()).await.into()),
					}
				})
			})
			.await
			.map_err(|error| aidash_application::Error::Conflict(error.to_string()))??;
		if results.is_empty() {
			return Ok(events);
		}
		let store = self.store.clone();
		let reader = run.clone();
		let refused = crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				crate::apps::workspaces::services::duty_events::unreadable_results(
					outside, &store, &reader, results,
				)
				.await
			})
		})
		.await
		.map_err(|error| aidash_application::Error::Conflict(error.to_string()))??;
		for event in events
			.events
			.iter_mut()
			.filter_map(|event| event.duty_event.as_mut())
		{
			if refused
				.iter()
				.any(|id| event["event_id"] == serde_json::json!(id))
			{
				withhold(event);
			}
		}
		Ok(events)
	}
	async fn observe_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
	}
	async fn degrade_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SemanticDegraded,
		)
		.await
	}
	async fn recover_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SemanticRecovered,
		)
		.await
	}
	async fn pin_skill_rendering(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::SkillRenderingPinned,
		)
		.await
	}
	async fn pin_plugin_tools(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::PluginToolsPinned,
		)
		.await
	}
	/// Keep the worker lease and adopt the saved revision before continuing judgment.
	async fn checkpoint_goal(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::GoalCheckpoint,
		)
		.await
	}
	async fn checkpoint_memory_recall(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::MemoryRecallPinned,
		)
		.await
	}
	async fn checkpoint_mcp(&self, run: &mut Run, token: Uuid) -> Result<()> {
		self.checkpoint(
			run,
			token,
			aidash_domain::run_state::RunEventKind::McpCheckpoint,
		)
		.await
	}
	async fn finish_sampling(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		result: &Value,
		attempt: InferenceAttemptId,
	) -> Result<Value> {
		self.store
			.finish_invocation(&self.scope, run, token, key, result, Some(attempt), false)
			.await
			.map_err(Into::into)
	}

	async fn save_run(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		crate::database::contention::operation(
			"save_run",
			Store::save_step_run(&self.store, &self.scope, run, token, event),
		)
		.await
		.map(|_| ())
		.map_err(Into::into)
	}
	async fn save_local_goal_progress(
		&self,
		candidate: &Run,
		token: Uuid,
		revision: aidash_domain::goal::scope::GoalRevision,
		prompt: Option<&str>,
	) -> Result<Option<Run>> {
		let save = super::store::RunSave::LocalGoal {
			revision,
			prompt: prompt.map(str::to_owned),
		};
		crate::database::contention::operation(
			"save_local_goal_progress",
			self.store.save_step(&self.scope, candidate, token, save),
		)
		.await
		.map_err(Into::into)
	}
	async fn save_gated_wait(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
		gate: WaitGate,
	) -> Result<GatedSave> {
		let mut saving = run.clone();
		let (saved, outcome) = crate::database::contention::operation(
			"save_gated_wait",
			self.beside(outside, move |store, scope, outside| {
				Box::pin(async move {
					let outcome = store
						.save_gated_wait(outside, &scope, &mut saving, token, event, gate)
						.await;
					Ok((saving, outcome))
				})
			}),
		)
		.await?;
		*run = saved;
		outcome.map_err(Into::into)
	}
	async fn conductor_reply(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request: aidash_domain::conductor_request::ConductorRequestId,
	) -> Result<ConductorReplyGate> {
		let run = run.clone();
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move { store.conductor_reply(outside, &scope, &run, request).await })
		})
		.await
	}
	async fn outage_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		outage_id: &str,
		now: chrono::DateTime<chrono::Utc>,
	) -> Result<aidash_application::ports::activation::OutageTurn> {
		let outage_id = outage_id.to_owned();
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				store
					.outage_turn(outside, &scope, run, &outage_id, now)
					.await
			})
		})
		.await
	}
	async fn release_lease(&self, run: Uuid, token: Uuid) -> Result<()> {
		self.store
			.release_lease(&self.scope, run, token)
			.await
			.map_err(Into::into)
	}
	async fn conductor_completion_gate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<Box<aidash_domain::conductor_wait::ConductorWaitDenial>>> {
		let run = run.clone();
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move { store.conductor_completion_gate(outside, &scope, &run).await })
		})
		.await
	}
	async fn external_agent_allowance_end(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		operation: Uuid,
	) -> Result<Option<ExternalAgentSeatHoldState>> {
		let Some(tenant) = self.scope.tenant_name().cloned() else {
			return Ok(None);
		};
		let run = run.id;
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				let mut tx = store.pool.begin_with(outside, &scope).await?;
				let ended =
					crate::apps::execution::repositories::external_agent_profiles::allowance_end(
						tx.as_mut(),
						tenant.as_str(),
						run,
						operation,
					)
					.await?;
				tx.commit().await?;
				Ok(ended)
			})
		})
		.await
	}
	async fn closing_prefix_enabled(&self, run: &Run) -> Result<bool> {
		Ok(crate::apps::knowledge::repositories::closing_prefixes::enabled(self, run.id).await?)
	}
	async fn retain_closing_prefix(
		&self,
		run: &Run,
		attempt: InferenceAttemptId,
		request: aidash_domain::memory::closing::WireRequest,
	) -> Result<()> {
		Ok(
			crate::apps::knowledge::repositories::closing_prefixes::retain(
				self, run.id, attempt, request,
			)
			.await?,
		)
	}
	async fn start_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
	) -> Result<()> {
		Store::start_inference(&self.store, &self.scope, run.id, token, attempt)
			.await
			.map_err(Into::into)
	}
	async fn start_main_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		included_input_seq: i64,
	) -> Result<()> {
		self.store
			.start_inference_with_input(
				&self.scope,
				run.id,
				token,
				attempt,
				Some(included_input_seq),
			)
			.await
			.map_err(Into::into)
	}
	async fn append_inference_progress(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		batch: &[InferenceProgress],
	) -> Result<()> {
		let store = self.store.clone();
		let scope = self.scope.clone();
		let run_id = run.id;
		let batch = batch.to_vec();
		crate::database::provider_io::try_isolated_task(async move {
			Store::append_inference_progress(&store, &scope, run_id, token, attempt, &batch)
				.await
				.map_err(Into::into)
		})
		.await
		.map_err(|error| aidash_application::Error::Conflict(error.to_string()))?
	}
	fn progress_writer(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
	) -> Option<Arc<dyn InferenceProgressWriter>> {
		struct Writer {
			store: Store,
			scope: TenancyScope,
			run_id: Uuid,
			token: Uuid,
			attempt: InferenceAttemptId,
		}
		#[async_trait]
		impl InferenceProgressWriter for Writer {
			async fn append(&self, batch: &[InferenceProgress]) -> Result<()> {
				Store::append_inference_progress(
					&self.store,
					&self.scope,
					self.run_id,
					self.token,
					self.attempt,
					batch,
				)
				.await
				.map_err(Into::into)
			}
		}
		Some(Arc::new(Writer {
			store: self.store.clone(),
			scope: self.scope.clone(),
			run_id: run.id,
			token,
			attempt,
		}))
	}
	async fn finish_inference(
		&self,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
		outcome: ProgressOutcome,
	) -> Result<()> {
		Store::finish_inference(&self.store, &self.scope, run.id, token, attempt, outcome)
			.await
			.map_err(Into::into)
	}
	async fn emit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Event> {
		let kind = kind.to_owned();
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move { store.emit(outside, &scope, thread, &kind, data).await })
		})
		.await
	}
	async fn run_inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<Vec<aidash_domain::run_input::RunInput>> {
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move { store.run_inputs(outside, &scope, run).await })
		})
		.await
	}
	async fn begin_final_completion(&self, run: &Run, token: Uuid) -> Result<bool> {
		Store::begin_final_completion(&self.store, &self.scope, run, token)
			.await
			.map_err(Into::into)
	}
	async fn human_request(
		&self,
		run: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		Store::human_request(&self.store, &self.scope, run, kind, prompt, key)
			.await
			.map_err(Into::into)
	}
	async fn human_request_by_id(&self, id: Uuid) -> Result<HumanRequest> {
		Store::human_request_by_id(&self.store, &self.scope, id)
			.await
			.map_err(Into::into)
	}
	async fn invocation_start(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		name: &str,
		input: &Value,
		replay_safe: bool,
	) -> Result<InvocationOutcome> {
		let (result, unexecuted) = Store::invocation_open(
			&self.store,
			&self.scope,
			run,
			token,
			key,
			name,
			input,
			replay_safe,
		)
		.await?;
		Ok(InvocationOutcome {
			status: result.status.parse()?,
			result: result.result,
			agent_refusal: result.agent_refusal,
			uncertain_reason: result.uncertain_reason,
			retrying: result.delivery_pending,
			unexecuted,
		})
	}
	async fn invocation_dispatched(&self, run: &Run, _token: Uuid, key: &str) -> Result<bool> {
		Store::invocation_dispatched(&self.store, &self.scope, run, key)
			.await
			.map_err(Into::into)
	}
	async fn invocation_unplaced(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		token: Uuid,
		key: &str,
	) -> Result<()> {
		let (run, key) = (run.id, key.to_owned());
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				super::placement::unsent(outside, &store, &scope, run, token, &key).await
			})
		})
		.await
	}
	async fn invocation_not_delivered(&self, run: &Run, token: Uuid, key: &str) -> Result<u32> {
		self.store
			.invocation_not_delivered(&self.scope, run, token, key)
			.await
			.map_err(Into::into)
	}
	async fn invocation_refused(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		self.store
			.invocation_refused(&self.scope, run, token, key, refusal)
			.await
			.map_err(Into::into)
	}
	async fn batch_admission_refused(
		&self,
		run: &Run,
		token: Uuid,
		refused_key: &str,
		undispatched: &[&str],
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		self.store
			.invocations_refused(&self.scope, run, token, refused_key, undispatched, refusal)
			.await
			.map_err(Into::into)
	}
	async fn invocation_answer_lost(&self, run: &Run, token: Uuid, key: &str) -> Result<()> {
		self.store
			.invocation_answer_lost(&self.scope, run, token, key)
			.await
			.map_err(Into::into)
	}
	async fn completed_invocation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		token: Uuid,
		key: &str,
		name: &str,
		input: &Value,
	) -> Result<Option<Value>> {
		let run = run.id;
		let (key, name, input) = (key.to_owned(), name.to_owned(), input.clone());
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				store
					.pool
					.atomic_with(outside, &scope, async |tx| {
						use crate::apps::execution::models::{
							Invocation as InvocationRecord, Run as RunRecord,
						};
						if !RunRecord::hold_worker_lease(tx, run, token).await? {
							return Err(crate::Error::Conflict(
								"worker lease lost while recalling sampling".into(),
							));
						}
						InvocationRecord::completed(tx, run, &key, &name, &input).await
					})
					.await
			})
		})
		.await
	}
	async fn invocation_start_batch(
		&self,
		run: &Run,
		token: Uuid,
		calls: &[BatchInvocation<'_>],
	) -> Result<Vec<InvocationOutcome>> {
		let calls: Vec<_> = calls
			.iter()
			.map(|call| (call.key, call.name, call.input))
			.collect();
		Store::invocation_start_batch(&self.store, &self.scope, run, token, &calls)
			.await?
			.into_iter()
			.map(|(invocation, unexecuted)| {
				Ok(InvocationOutcome {
					status: invocation.status.parse()?,
					result: invocation.result,
					agent_refusal: invocation.agent_refusal,
					uncertain_reason: invocation.uncertain_reason,
					retrying: invocation.delivery_pending,
					unexecuted,
				})
			})
			.collect()
	}
	async fn connection_refused(&self, run: &Run, token: Uuid, key: &str) -> Result<()> {
		self.store
			.connection_refused(&self.scope, run, token, key)
			.await
			.map_err(Into::into)
	}
	async fn finish_tool_result(
		&self,
		run: &Run,
		token: Uuid,
		key: &str,
		output: &Value,
		agent_refusal: bool,
	) -> Result<Value> {
		self.store
			.finish_invocation(&self.scope, run, token, key, output, None, agent_refusal)
			.await
			.map_err(Into::into)
	}
	/// The step holds its authority lease here, and the receipt is a call to the
	/// Runner. The worker sends it once the step has ended (ADR 0224); if the
	/// step fails first, the reaper of discarded outputs sends it.
	async fn acknowledge_journal_query(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<()> {
		self.receipt_due
			.store(true, std::sync::atomic::Ordering::Relaxed);
		Ok(())
	}
	async fn reconciliation_request(
		&self,
		run: &mut Run,
		token: Uuid,
		key: &str,
		prompt: &str,
	) -> Result<()> {
		Store::reconciliation_request(&self.store, &self.scope, run, token, key, prompt)
			.await
			.map_err(Into::into)
	}
	async fn record_usage_dispatch(
		&self,
		run: &Run,
		token: Uuid,
		dispatch: &UsageDispatch,
	) -> Result<()> {
		Store::record_usage_dispatch(&self.store, &self.scope, run, token, dispatch)
			.await
			.map_err(Into::into)
	}
	async fn previous_cache_request(
		&self,
		run: &Run,
		attempt: Uuid,
		purpose: aidash_domain::provider::usage::UsagePurpose,
		role: Option<aidash_domain::model_call::Purpose>,
	) -> Result<aidash_domain::provider::cache::Previous> {
		self.store
			.previous_cache_request(&self.scope, run.id, attempt, purpose, role)
			.await
			.map_err(Into::into)
	}
	async fn record_cache_diagnostic(
		&self,
		run: &Run,
		attempt: Uuid,
		diagnostic: &aidash_domain::provider::cache::Diagnostic,
	) -> Result<()> {
		self.store
			.record_cache_diagnostic(&self.scope, run.id, attempt, diagnostic)
			.await
			.map_err(Into::into)
	}
	fn cache_diagnostic_task(
		&self,
		run: &Run,
		attempt: Uuid,
		diagnostic: &aidash_domain::provider::cache::Diagnostic,
	) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>>>
	{
		let store = self.store.clone();
		let scope = self.scope.clone();
		let run_id = run.id;
		let diagnostic = diagnostic.clone();
		Some(Box::pin(async move {
			store
				.record_cache_diagnostic(&scope, run_id, attempt, &diagnostic)
				.await
				.map_err(Into::into)
		}))
	}
	async fn complete_usage_record(
		&self,
		run: &Run,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<()> {
		Store::complete_usage_record(&self.store, &self.scope, run, attempt, outcome)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn complete_model_call(
		&self,
		run: &Run,
		attempt: Uuid,
		usage: &UsageOutcome,
		outcome: aidash_domain::model_call::Outcome,
	) -> Result<()> {
		self.store
			.complete_model_call(&self.scope, run, attempt, usage, outcome)
			.await
			.map_err(Into::into)
	}
	async fn run_message_has_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		messages: &[Uuid],
	) -> Result<bool> {
		let messages = messages.to_vec();
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				store
					.run_message_has_media(outside, &scope, &messages)
					.await
			})
		})
		.await
	}
	async fn context_journal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<aidash_domain::context::HistoryEntry>> {
		self.beside(outside, move |store, scope, outside| {
			Box::pin(async move {
				store
					.context_journal(outside, &scope, run, from, through)
					.await
			})
		})
		.await
	}
	async fn journal_context(&self, run: &Run, token: Uuid) -> Result<()> {
		Store::journal_context(&self.store, &self.scope, run, token)
			.await
			.map_err(Into::into)
	}
	async fn results_offloaded(
		&self,
		run: &Run,
		ranges: &[aidash_application::context::offload::JournalRange],
	) -> Result<()> {
		use aidash_domain::registry::bindings::memory_defaults;
		let builtin = run
			.context
			.binding_snapshot
			.as_ref()
			.is_some_and(|snapshot| {
				snapshot.bindings.iter().any(|binding| {
					binding.excluded_reason.is_none()
						&& binding.definition.kind == "memory"
						&& binding.definition.id == memory_defaults::MEMORY_ID
						&& binding.definition.version == memory_defaults::VERSION
				})
			});
		if !builtin || ranges.is_empty() {
			return Ok(());
		}
		self.offloaded
			.lock()
			.unwrap_or_else(|error| error.into_inner())
			.extend_from_slice(ranges);
		Ok(())
	}
	async fn begin_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: &aidash_domain::context::recovery::Attempt,
		allowance: aidash_domain::context::recovery::SummaryAllowance,
	) -> Result<()> {
		Store::begin_compaction(&self.store, &self.scope, run, token, attempt, allowance)
			.await
			.map_err(Into::into)
	}
	async fn settle_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: Uuid,
		settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()> {
		Store::settle_compaction(&self.store, &self.scope, run, token, attempt, settlement)
			.await
			.map_err(Into::into)
	}
	async fn adopt_compaction(
		&self,
		run: &Run,
		token: Uuid,
		attempt: Uuid,
		settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()> {
		Store::adopt_compaction(&self.store, &self.scope, run, token, attempt, settlement)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl ExecutionCatalog for Registry {
	async fn get_for_run(&self, run: &Run, id: &str, version: &str) -> Result<Entry> {
		// An External Agent seat has no Binding snapshot. Its Run pins which
		// definition it is, and a registered version never changes (ADR 0252).
		if let Some(seat) = run.context.external_agent_seat() {
			if seat.entry.id != id || seat.entry.version != version {
				return Err(aidash_application::Error::Invalid(
					"definition is outside the admitted Run closure".into(),
				));
			}
			let (registry, run, seat) = (self.clone(), run.id, seat.entry.clone());
			return beside_step(move |outside| {
				Box::pin(async move { registry.seat_definition(outside, run, &seat).await })
			})
			.await;
		}
		let snapshot = run.context.binding_snapshot.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		snapshot
			.definitions
			.iter()
			.find(|d| {
				d.identity.id == id
					&& d.identity.version == version
					&& d.identity.registry_deployment == snapshot.agent.registry_deployment
			})
			.map(|d| d.definition.clone())
			.ok_or_else(|| {
				aidash_application::Error::Invalid(
					"definition is outside the admitted Run closure".into(),
				)
			})
	}
	fn skill_instructions(&self, entry: &Entry) -> Result<String> {
		crate::registry::skill_instructions(entry).map_err(Into::into)
	}
	fn content_digest(&self, content: &str) -> String {
		crate::semantic::service::content_digest(content)
	}
}

/// Run work of the step itself on a task root of its own. A step that calls
/// tools holds the Run's authority lease (ADR 0010), so it cannot open a
/// transaction on its own token, and `work` opens beside that lease instead, as
/// saving the Run does. The step waits for it, so the lease outlives it.
pub(super) async fn beside_step<T: Send + 'static>(
	work: impl for<'a> FnOnce(
		&'a mut aidash_application::OutsideTx,
	) -> futures_util::future::BoxFuture<'a, crate::Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	output_beside_step(work).await?.map_err(Into::into)
}

/// [`beside_step`] for a caller that maps the error of `work` itself.
pub(in crate::apps) async fn output_beside_step<T: Send + 'static>(
	work: impl for<'a> FnOnce(
		&'a mut aidash_application::OutsideTx,
	) -> futures_util::future::BoxFuture<'a, T>
	+ Send
	+ 'static,
) -> Result<T> {
	let output = crate::database::provider_io::try_isolated_root_scoped(work)
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?;
	output.apply_refusal_note();
	Ok(output.value)
}

use super::task_pods::fold::gate;
struct NativeHome(Arc<Home>, std::sync::Mutex<Option<Arc<gate::Prepared>>>);

impl NativeHome {
	/// Reach the Run's Home [beside the step](beside_step). What a local Run
	/// reads under its authority goes through the lease itself; a request to
	/// another Home, and some checks of this Node, open transactions of their own.
	async fn ask<T: Send + 'static>(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		work: impl for<'a> FnOnce(
			Arc<Home>,
			&'a mut aidash_application::OutsideTx,
		) -> futures_util::future::BoxFuture<'a, crate::Result<T>>
		+ Send
		+ 'static,
	) -> Result<T> {
		let home = self.0.clone();
		beside_step(move |outside| work(home, outside)).await
	}
}

async fn node_handoff_origin(
	home: &Home,
	outside: &mut aidash_application::OutsideTx,
) -> crate::Result<Option<NodeHandoffOrigin>> {
	use aidash_application::ports::authorization::peer::PeerAdmissionRecords;
	use aidash_domain::federation::execution::Description;

	let f = &home.federation;
	let run = &home.run;
	let Some(record) = crate::bootstrap::peer_admission_records(&f.store)
		.record(outside, run.id)
		.await?
	else {
		return Ok(None);
	};
	let description: Description = serde_json::from_value(record.description.clone())?;
	if !record.matches_run(run, &description) {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let Some(handoff) = description.node_handoff else {
		return Ok(None);
	};
	// Identical Tenant names on different Deployments confer no trust.
	let sibling = f
		.tenant_of_node_address(outside, &record.source_node)
		.await?
		.as_deref()
		== Some(record.tenant.as_str());
	Ok(Some(if sibling {
		NodeHandoffOrigin::SameTenant
	} else {
		NodeHandoffOrigin::OtherTenant { goal: handoff.goal }
	}))
}

#[async_trait]
impl ExecutionHome for NativeHome {
	async fn human_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		_: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let (kind, prompt, key) = (kind.to_owned(), prompt.to_owned(), key.to_owned());
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.human_request(outside, &kind, &prompt, &key).await })
		})
		.await
	}
	async fn human_request_by_id(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<HumanRequest> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.human_request_by_id(outside, id).await })
		})
		.await
	}
	async fn close_human_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.close_human_request(outside, id, response).await })
		})
		.await
	}

	async fn node_handoff_origin(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<NodeHandoffOrigin>> {
		if self.0.local() {
			return Ok(None);
		}
		self.ask(outside, move |home, outside| {
			Box::pin(async move { node_handoff_origin(&home, outside).await })
		})
		.await
	}

	async fn plan_wake(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<aidash_application::ports::execution::PlanActivity>> {
		if self.0.run.agent_id != aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let authority =
			self.0
				.authority
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))?;
		Ok(authority.plan_wake(outside, self.0.run.thread_id).await?)
	}

	async fn pending_playbook_omissions(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<String>> {
		let authority =
			self.0
				.authority
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		Ok(authority
			.pending_playbook_omissions(outside, self.0.run.thread_id)
			.await?)
	}

	async fn task(&self, outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		let mut task = self
			.ask(outside, move |home, outside| {
				Box::pin(async move { home.task(outside).await })
			})
			.await?;
		if self.0.run.agent_id == aidash_domain::tool::conductor::ID && self.0.local() {
			let authority =
				self.0
					.authority
					.as_ref()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					))?;
			let context = authority.conductor_context(outside, task.thread_id).await?;
			if !context.references.is_empty() {
				task.requirements["referenced_threads"] = serde_json::to_value(context.references)?;
			}
			// A chosen Playbook reaches the Conductor as reference material,
			// apart from the requester's instructions (contract section 3).
			if let Some(envelopes) = context.playbook_envelopes {
				task.requirements["playbooks"] = envelopes;
			}
		}
		Ok(task)
	}
	async fn task_for_judgment(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<(Task, aidash_domain::goal::scope::GoalRevision)> {
		if !self.0.local() {
			let value: Value = self
				.ask(outside, move |home, outside| {
					Box::pin(async move {
						home.command(
							outside,
							"task",
							serde_json::json!({"with_goal_revision": true}),
						)
						.await
					})
				})
				.await?;
			return aidash_application::authorization::commands::effects::remote_judgment_target(
				value,
			);
		}
		let mut task = self.task(outside).await?;
		let task_id = task.id;
		let (goal, revision) = if let Some(authority) = &self.0.authority {
			authority.judgment_target(outside, task_id).await?
		} else {
			self.ask(outside, move |home, outside| {
				Box::pin(async move {
					let scope = home.tenancy(outside).await?;
					home.federation
						.store
						.pool
						.atomic_with(outside, &scope, async |tx| {
							crate::apps::workspaces::repositories::goals::judgment_target(
								tx, task_id,
							)
							.await
						})
						.await
				})
			})
			.await?
		};
		task.goal = goal;
		Ok((task, revision))
	}
	async fn claim(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: &Task,
		agent: &Entry,
	) -> Result<Task> {
		let (task, agent) = (task.clone(), agent.clone());
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.claim(outside, &task, &agent).await })
		})
		.await
	}
	async fn transition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
	) -> Result<Task> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.transition(outside, next).await })
		})
		.await
	}
	async fn prerequisite_status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<TaskStatus> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.prerequisite_status(outside, id).await })
		})
		.await
	}
	async fn read_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: &str,
	) -> Result<Value> {
		let (kind, id) = (kind.to_owned(), id.to_owned());
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.read_record(outside, &kind, &id).await })
		})
		.await
	}
	async fn read_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		let (kind, id) = (kind.to_owned(), id.to_owned());
		self.ask(outside, move |home, outside| {
			Box::pin(async move {
				home.read_record_chunk(outside, &kind, &id, offset, maximum)
					.await
			})
		})
		.await
	}
	async fn read_subnode_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		let (kind, id) = (kind.to_owned(), id.to_owned());
		self.ask(outside, move |home, outside| {
			Box::pin(async move {
				home.read_subnode_record_chunk(outside, thread, &kind, &id, offset, maximum)
					.await
			})
		})
		.await
	}
	async fn observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.observation(outside, offset, limit).await })
		})
		.await
	}
	async fn step_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.step_observation(outside, offset, limit).await })
		})
		.await
	}
	async fn observation_fitted(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
		fits: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>> {
		let fits = |count, value: &Value| fits(count, value).map_err(crate::Error::from);
		if self.0.local() {
			return self
				.0
				.observation_fitted(outside, offset, limit, fits)
				.await
				.map_err(Into::into);
		}
		let limit = Home::remote_observation_limit(limit);
		let observation = self.observation(outside, offset, limit).await?;
		Home::fit_remote_observation(&observation, offset, limit, fits).map_err(Into::into)
	}
	async fn record_goal_verdict(
		&self,
		outside: &mut aidash_application::OutsideTx,
		verdict: &aidash_domain::goal::VerdictRecord,
		revision: aidash_domain::goal::scope::GoalRevision,
	) -> Result<aidash_domain::goal::VerdictRecord> {
		let verdict = verdict.clone();
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.record_goal_verdict(outside, &verdict, revision).await })
		})
		.await
	}
	async fn handoff_answer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
	) -> Result<Option<aidash_domain::deliverable::ReturnedWork>> {
		self.0
			.authority
			.as_ref()
			.or(self.0.receiver.as_ref())
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			))?
			.handoff_answer(outside, &self.0.run, task)
			.await
			.map_err(Into::into)
	}
	async fn child_summary(
		&self,
		outside: &mut aidash_application::OutsideTx,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.child_summary(outside, parent).await })
		})
		.await
	}
	async fn prepare_completion(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		completion: &aidash_domain::deliverable::Completion,
	) -> Result<PreCompletionOutcome> {
		let _ = outside;
		let (home, run, completion) = (self.0.clone(), run.clone(), completion.clone());
		let (outcome, prepared) = beside_step(move |outside| {
			Box::pin(async move { gate::prepare(outside, &home, &run, &completion).await })
		})
		.await?;
		*self
			.1
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = prepared.map(Arc::new);
		Ok(outcome)
	}
	async fn completion_review_status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		id: Uuid,
	) -> Result<CompletionReviewDecisionState> {
		let _ = outside;
		let (home, run) = (self.0.clone(), run.clone());
		beside_step(move |outside| {
			Box::pin(async move { gate::decision(outside, &home, &run, id).await })
		})
		.await
	}
	async fn complete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		let prepared = self
			.1
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		let result = if self.0.local() {
			// A local completion gives the step's lease up itself where it has to.
			self.0
				.complete_prepared(outside, key, completion, abandon, prepared.clone())
				.await
				.map_err(Into::into)
		} else {
			let (key, completion, abandon, prepared) = (
				key.to_owned(),
				completion.clone(),
				abandon.to_vec(),
				prepared.clone(),
			);
			self.ask(outside, move |home, outside| {
				Box::pin(async move {
					home.complete_prepared(outside, &key, &completion, &abandon, prepared)
						.await
				})
			})
			.await
		};
		if let Some(prepared) = prepared.and_then(Arc::into_inner) {
			prepared.release().await;
		}
		result
	}
	async fn abandon_unassigned(
		&self,
		outside: &mut aidash_application::OutsideTx,
		parent: Uuid,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		let ids = ids.to_vec();
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.abandon_unassigned(outside, parent, &ids).await })
		})
		.await
	}
	async fn report(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		kind: &str,
		data: Value,
	) -> Result<()> {
		let (key, kind) = (key.to_owned(), kind.to_owned());
		self.ask(outside, move |home, outside| {
			Box::pin(async move { home.report(outside, &key, &kind, data).await })
		})
		.await
	}
	async fn response_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		input_sequence: i64,
		key: &str,
		text: &str,
	) -> Result<()> {
		let _ = outside;
		let (home, key, text) = (self.0.clone(), key.to_owned(), text.to_owned());
		beside_step(move |outside| {
			Box::pin(async move {
				home.response_message(outside, token, input_sequence, &key, &text)
					.await
			})
		})
		.await
	}
	fn local(&self) -> bool {
		self.0.local()
	}
	fn has_local_authority(&self) -> bool {
		self.0.authority.is_some()
	}
}

struct Reservation(crate::generation::budget::InferenceReservation);
#[async_trait]
impl InferenceReservation for Reservation {
	async fn settle(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
		response: &ModelResponse,
	) -> Result<()> {
		let Self(reservation) = *self;
		reservation
			.settle(outside, response)
			.await
			.map_err(Into::into)
	}
	async fn abort(self: Box<Self>, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let Self(reservation) = *self;
		let _ = outside;
		// A refusal at the provider's gate takes the lease back before it aborts.
		beside_step(move |outside| Box::pin(reservation.abort(outside))).await
	}
}
pub(crate) struct Visibility<'a> {
	pub visibility: &'a mut VisibilityEpoch,
	pub store: &'a Store,
	pub tenant: Option<&'a str>,
}
#[async_trait]
impl ExecutionVisibility for Visibility<'_> {
	fn expected_epoch(&self) -> Option<aidash_application::task_group::ExpectedVisibilityEpoch> {
		Some(aidash_application::task_group::ExpectedVisibilityEpoch(
			self.visibility.commit_epoch(),
		))
	}
	async fn suspend(&mut self) -> Result<()> {
		self.visibility.suspend().await.map_err(Into::into)
	}
	/// After a model or plugin wait, the harness rechecks its Visibility Epoch
	/// before reacquiring authority. The Run can wait behind an Authority Change
	/// here without holding an authority transaction (ADR 0121).
	async fn resume(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		if let Some(tenant) = self.tenant {
			crate::database::authority_change::enter(&self.store.pool, tenant).await;
		}
		self.visibility
			.resume(outside, self.store)
			.await
			.map_err(Into::into)
	}
	async fn resume_in_flight(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		self.visibility
			.resume(outside, self.store)
			.await
			.map_err(Into::into)
	}
}

struct NativeInFlightHold(crate::database::authority_change::InFlightHoldGuard);

#[async_trait]
impl InFlightHold for NativeInFlightHold {
	async fn release(self: Box<Self>) {
		self.0.release().await;
	}
}
#[cfg(test)]
#[path = "../tests/agent_recheck.rs"]
mod recheck_tests;
#[cfg(test)]
#[path = "../tests/tool_batch_drain.rs"]
mod tool_batch_drain_tests;

struct Authority<'a> {
	// The worker suspends or resumes after selecting the provider. Wait
	// for the aborted recheck to drop its transaction before proceeding.
	recheck: Arc<tokio::sync::Mutex<()>>,
	// Surviving cleanup owner that aborts and drains any cancelled recheck child
	// before advancing generation and re-acquiring authority (ADR 0234, #1967).
	recheck_drain: Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
	#[cfg(test)]
	rechecked: Option<Arc<tokio::sync::Notify>>,
	guard: &'a Guard,
	federation: &'a Federation,
}

impl Authority<'_> {
	async fn drain_recheck(&self) {
		let mut slot = self.recheck_drain.lock().await;
		let drained = slot.abort_and_drain().await;
		let next = slot
			.next_generation(drained)
			.expect("recheck drain supervisor advances once after draining");
		*slot = next;
	}
	async fn release_if_held(&self) -> Result<bool> {
		self.drain_recheck().await;
		let _idle = self.recheck.lock().await;
		self.guard.release().await.map_err(Into::into)
	}
	async fn rejoin(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.drain_recheck().await;
		let _idle = self.recheck.lock().await;
		self.guard.rejoin(outside).await.map_err(Into::into)
	}
}

async fn run_recheck_once(
	recheck: Arc<tokio::sync::Mutex<()>>,
	recheck_drain: Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
	isolated: InferenceRecheck,
	federation: Federation,
	#[cfg(test)] rechecked: Option<Arc<tokio::sync::Notify>>,
) -> Result<()> {
	let completion = recheck.lock_owned().await;
	let supervisor = recheck_drain.lock().await.clone();
	let outcome = std::panic::AssertUnwindSafe(crate::database::provider_io::isolated_root_under(
		&supervisor,
		move |outside| {
			Box::pin(async move {
				// Reverse drop order also applies when Tokio cancels this future.
				let _completion = completion;
				let guard = isolated.begin().await;
				let authorized = match guard.resume(outside, &federation).await {
					Ok(()) => guard.inference_after_resume(outside).await,
					Err(error) => Err(error),
				};
				#[cfg(test)]
				if authorized.is_ok()
					&& let Some(latch) = rechecked
				{
					assert!(guard.transaction_active().await);
					assert_eq!(crate::database::provider_io::open(), 1);
					latch.notify_one();
					std::future::pending::<()>().await;
				}
				let released = guard.release().await;
				authorized?;
				released.map(drop).map_err(Into::into)
			})
		},
	));
	let output = futures_util::FutureExt::catch_unwind(outcome).await;
	let output = match output {
		Ok(result) => {
			result.map_err(|error| aidash_application::Error::Conflict(error.to_string()))?
		}
		Err(panic) => {
			let mut slot = recheck_drain.lock().await;
			let drained = slot.abort_and_drain().await;
			let next = slot
				.next_generation(drained)
				.expect("recheck drain supervisor advances once after draining");
			*slot = next;
			std::panic::resume_unwind(panic);
		}
	};
	output.apply_refusal_note();
	output.value
}

#[async_trait]
impl ExecutionAuthority for Authority<'_> {
	async fn independent_page_origins(
		&self,
		run: &Run,
	) -> Result<Option<Vec<(aidash_domain::media::MediaSourceRef, u32)>>> {
		let Some(local) = self.guard.local_authority() else {
			return Ok(None);
		};
		match local.independent_page_origins(self.federation, run).await {
			Ok(pages) => Ok(pages),
			Err(crate::Error::ForbiddenBecause(_) | crate::Error::NotFound(_)) => Ok(None),
			Err(error) => Err(error.into()),
		}
	}
	async fn share_lease(&self) -> aidash_application::task_group::LentLease {
		self.guard.share_lease().await
	}
	async fn action(
		&self,
		outside: &mut aidash_application::OutsideTx,
		action: &str,
		kind: &str,
		id: Uuid,
	) -> Result<()> {
		self.guard
			.action(outside, action, kind, id)
			.await
			.map_err(Into::into)
	}
	async fn inference(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.guard.inference(outside).await.map_err(Into::into)
	}
	async fn tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		self.guard
			.tool_contract(outside, call, contract)
			.await
			.map_err(Into::into)
	}
	async fn human_read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<()> {
		self.guard.human_read(outside, id).await.map_err(Into::into)
	}
	async fn tool_call_approval(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request: aidash_application::ports::capabilities::approvals::ToolCallRequest,
	) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
		// A Run executing for another Node asks that Node through a human request
		// and never reaches this capability approval (ADR 0075).
		let authority =
			self.guard
				.local_authority()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		authority
			.tool_call_approval(outside, &self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn sampling_approval(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request: aidash_application::ports::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
		// A Run executing for another Node asks that Node through a human request
		// and never reaches this capability approval (ADR 0075).
		let authority =
			self.guard
				.local_authority()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		authority
			.sampling_approval(outside, &self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn connection_mode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.connection_mode(outside, &self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn approval_mode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.approval_mode(outside, &self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn auto_judging(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<bool> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(false);
		};
		authority
			.auto_judging(outside, &self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn answer_deadline(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<i64>> {
		// A Run executing for another Node is covered by nobody's settings here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.answer_deadline(outside, &self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn approval_judgement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		approval: Uuid,
	) -> Result<Option<aidash_application::capabilities::approvals::JudgeRequest>> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.approval_judgement(outside, &self.federation.store, run, approval)
			.await
			.map_err(Into::into)
	}
	async fn settle_judgement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		approval: Uuid,
		settlement: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		let authority =
			self.guard
				.local_authority()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		authority
			.settle_judgement(outside, &self.federation.store, run, approval, settlement)
			.await
			.map_err(Into::into)
	}
	async fn model_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: MediaRequest<'_>,
	) -> Result<Vec<ContentPart>> {
		self.guard
			.model_media(outside, &self.federation.store, request)
			.await
			.map_err(Into::into)
	}
	async fn human_message_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		messages: &[(i64, Uuid)],
		model: &ModelConfig,
	) -> Result<HumanMediaBatch> {
		self.guard
			.human_message_media(outside, &self.federation.store, messages, model)
			.await
			.map_err(Into::into)
	}
	async fn admit_inference(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		request: &ModelRequest,
	) -> Result<Option<Box<dyn InferenceReservation>>> {
		self.guard
			.admit_inference(outside, &self.federation.store, token, request)
			.await
			.map(|value| {
				value.map(|reservation| {
					Box::new(Reservation(reservation)) as Box<dyn InferenceReservation>
				})
			})
			.map_err(Into::into)
	}
	async fn release(&self) -> Result<()> {
		self.release_if_held().await.map(drop)
	}
	/// Hold the authority boundary only for this check so the provider call
	/// stays suspended, whether or not the Run may still infer.
	async fn recheck_inference(&self) -> Result<()> {
		run_recheck_once(
			self.recheck.clone(),
			self.recheck_drain.clone(),
			self.guard.for_inference_recheck().await,
			self.federation.clone(),
			#[cfg(test)]
			self.rechecked.clone(),
		)
		.await
	}
	async fn watch_inference_refusal(
		&self,
		mut stop: tokio::sync::oneshot::Receiver<()>,
	) -> Result<
		std::pin::Pin<
			Box<
				dyn std::future::Future<Output = Option<aidash_application::Error>>
					+ Send
					+ 'static,
			>,
		>,
	> {
		let interval = std::time::Duration::from_secs(if self.is_remote() { 10 } else { 1 });
		let recheck = self.recheck.clone();
		let recheck_drain = self.recheck_drain.clone();
		let base_guard = self.guard.for_inference_recheck().await;
		let federation = self.federation.clone();
		#[cfg(test)]
		let rechecked = self.rechecked.clone();
		Ok(Box::pin(async move {
			loop {
				tokio::select! {
					biased;
					_ = &mut stop => return None,
					() = tokio::time::sleep(interval) => {}
				}
				let result = run_recheck_once(
					recheck.clone(),
					recheck_drain.clone(),
					base_guard.again().await,
					federation.clone(),
					#[cfg(test)]
					rechecked.clone(),
				)
				.await;
				if let Err(error) = result {
					return Some(error);
				}
			}
		}))
	}
	async fn begin_in_flight_call(&self) -> Result<Option<Box<dyn InFlightHold>>> {
		Ok(self
			.guard
			.begin_in_flight_call()
			.await?
			.map(|hold| Box::new(NativeInFlightHold(hold)) as Box<dyn InFlightHold>))
	}
	async fn resume(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.drain_recheck().await;
		let _idle = self.recheck.lock().await;
		self.guard
			.resume(outside, self.federation)
			.await
			.map_err(Into::into)
	}
	fn is_remote(&self) -> bool {
		self.guard.is_remote()
	}
}

#[cfg(test)]
#[path = "../tests/agent_step_tenant.rs"]
mod step_tenant_tests;

/// The Tenant whose Provider Credential pin a step's inference reads: the
/// Tenant of the step's scope. A remote Run's scope names the executing node's
/// mapped Tenant, where its peer admission pinned the Run's credentials. No
/// usable Tenant yields the empty name, which keeps keyless inference working
/// and refuses a Tenant credential.
fn step_tenant(scope: Option<&TenancyScope>) -> String {
	scope
		.and_then(TenancyScope::tenant_name)
		.map(|name| name.as_str().to_owned())
		.unwrap_or_default()
}

pub(crate) struct Environment<'a> {
	federation: &'a Federation,
	authority: Option<Authority<'a>>,
	step_run: Run,
	run_store: RunStore,
}
/// How long one Decision Attempt may wait for Jev.
const DECIDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

impl Environment<'_> {
	/// The Decider's ports for one step: Jev within the version's byte budget,
	/// its Catalog Approval and the Run's Decision Journal.
	async fn decision_ports<'a>(
		&'a self,
		authority: &'a Authority<'a>,
		run: &Run,
		decider: aidash_domain::decision::BoundDecider,
		definition: Entry,
		journal: Box<dyn aidash_application::ports::decision::DecisionJournal + 'a>,
	) -> Result<aidash_application::ports::decision::DecisionPorts<'a>> {
		let provider = aidash_integrations::decision::RouteDecisionProvider::new(
			decider.config.clone(),
			aidash_application::registry::validation::decision_implementation_id(),
			Arc::new(
				crate::apps::identity::repositories::provider_credentials::AdmittedAccess {
					store: self.federation.store.clone(),
				},
			),
			aidash_application::provider_access::Context {
				tenant: authority.guard.tenant().await,
				run: Some(run.id),
				..Default::default()
			},
			Arc::new(aidash_integrations::decision::ByteBudget),
			DECIDER_TIMEOUT,
		)?;
		let tenant = authority.guard.tenant().await;
		let recovery = super::outages::Gate::new(
			&self.federation.store.pool,
			&tenant,
			"Decider",
			&[
				&decider.pin.configuration_digest,
				&decider.config.provider_credential,
			],
			run.id,
		);
		Ok(aidash_application::ports::decision::DecisionPorts {
			recovery: Some(Box::new(recovery)),
			authority: Box::new(
				crate::apps::execution::repositories::decisions::ApprovalAuthority {
					config: decider.config.clone(),
				},
			),
			journal,
			provider: Box::new(provider),
			decider,
			definition,
		})
	}
}

impl Environment<'_> {
	/// The authority a direct External Agent seat acts with. Only the Run of this step
	/// has one, and only where its Task lives.
	fn seat_authority(
		&self,
		run: &Run,
	) -> Result<crate::authorization::execution::WorkerAuthority> {
		self.authority
			.as_ref()
			.filter(|_| run.id == self.step_run.id)
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			))
	}
}

impl<'a> Environment<'a> {
	/// The Run's stdio MCP sessions under this step's authority (ADR 0073). None without it.
	fn stdio_sessions(
		&self,
		run: &Run,
	) -> Option<Arc<dyn aidash_application::ports::tools::StdioPluginSessions>> {
		let authority = self.authority.as_ref()?;
		let store = &self.federation.store;
		Some(
			store
				.stdio_sessions
				.bind(run.id, authority.guard.stdio_host(store)),
		)
	}
	pub(crate) fn new(federation: &'a Federation, guard: Option<&'a Guard>, run: &Run) -> Self {
		// A step runs after its Run's authority is admitted. Without it, no Tenant
		// is usable, and the database refuses every statement.
		let scope = guard.map_or(TenancyScope::NoTenant, |guard| guard.tenancy().clone());
		Self {
			federation,
			authority: guard.map(|guard| Authority {
				recheck: Default::default(),
				recheck_drain: Arc::new(tokio::sync::Mutex::new(
					aidash_application::task_group::DrainSupervisor::new(1),
				)),
				guard,
				federation,
				#[cfg(test)]
				rechecked: None,
			}),
			step_run: run.clone(),
			run_store: federation.store.for_run(scope),
		}
	}
	pub(crate) fn take_offloaded(&self) -> Vec<aidash_application::context::offload::JournalRange> {
		std::mem::take(
			&mut *self
				.run_store
				.offloaded
				.lock()
				.unwrap_or_else(|error| error.into_inner()),
		)
	}
	pub(crate) fn take_receipt_due(&self) -> bool {
		self.run_store
			.receipt_due
			.swap(false, std::sync::atomic::Ordering::Relaxed)
	}
	/// The step's authority of a Run executing for another Home.
	fn receiver_authority(&self) -> Option<crate::authorization::execution::WorkerAuthority> {
		self.authority
			.as_ref()
			.and_then(|authority| authority.guard.receiver_authority())
	}
	fn native_home(&self) -> Home {
		Home::new(self.federation.clone(), self.step_run.clone())
			.with_authority(
				self.authority
					.as_ref()
					.and_then(|authority| authority.guard.local_authority()),
			)
			.with_receiver_authority(self.receiver_authority())
			.with_checkpointed(self.run_store.checkpointed.clone())
	}
}

/// The Goal judge models that the Tenant of `access` admits, and its family rule.
async fn tenant_goal_judge_config(
	access: &mut crate::authorization::access::Access,
) -> crate::Result<aidash_application::ports::execution::TenantGoalJudgeConfig> {
	use crate::apps::identity::repositories::goal_judge;
	let tenant = access.identity.tenant.clone();
	let policy = goal_judge::read_policy(&mut **access.tx, &tenant).await?;
	let mut models = Vec::with_capacity(policy.models.len());
	for reference in &policy.models {
		// Enforce current Node catalog approval and `model.infer`
		// authority before a candidate can receive a transcript.
		match crate::authorization::catalog::entry(access, reference, "model.infer").await {
			Ok(entry) => models.push(entry),
			Err(crate::Error::NotFound(_) | crate::Error::ForbiddenBecause(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(
		aidash_application::ports::execution::TenantGoalJudgeConfig {
			models,
			require_distinct_judge_family: policy.require_distinct_judge_family,
		},
	)
}

#[async_trait]
impl ExecutionEnvironment for Environment<'_> {
	async fn external_services(&self, _run: &Run) -> Result<Vec<ExternalServiceLine>> {
		// The Scratch Space the worker resolved for this Run, the one whose
		// Execution Pod its tools reach; a Remote Grant's Run has a derived
		// one. Without local authority there is nothing to list.
		let Some(authority) = &self.authority else {
			return Ok(Vec::new());
		};
		let store = self.federation.store.clone();
		let scope = self.run_store.scope.clone();
		let Some(tenant) = scope.tenant_name().map(|name| name.as_str().to_owned()) else {
			return Ok(Vec::new());
		};
		let scratch_space_id = authority.guard.scratch_space_id;
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						crate::apps::workspaces::repositories::scratch::usable_lines(
							&store,
							tx,
							&tenant,
							scratch_space_id,
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value
		.map_err(Into::into)
	}
	async fn run_start_memory(
		&self,
		// The read opens and ends its own transaction before it returns.
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		task: &Task,
	) -> Result<Option<StartMemory>> {
		use aidash_domain::{
			memory::l0::{task_requests_share_intended, uses_builtin_memory_l0},
			registry::bindings::AgentBindings,
		};
		let Some(snapshot) = run.context.binding_snapshot.as_deref() else {
			return Ok(None);
		};
		// Explicit non-built-in memory providers opt out of Built-in L0.
		if !uses_builtin_memory_l0(snapshot) {
			return Ok(None);
		}
		if let Some(agent) = snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
		{
			let config: AgentBindings =
				AgentBindings::from_stored(agent.definition.config.clone())?;
			if config.excludes_document_lookup(&snapshot.agent) {
				return Ok(None);
			}
		}
		let share_intended =
			run.context.share_intended || task_requests_share_intended(&task.requirements);
		// Remote Grant Runs fetch L0 only from their Home's authorized
		// partitions (ADR 0126, 0241, 0242); never read the receiver's Personal.
		if !run.is_local(self.federation.store.deployment.as_str()) {
			let value: Value = self
				.native_home()
				.command(
					outside,
					"memory_start_l0",
					serde_json::json!({
						"run_id": run.id,
						"share_intended": share_intended,
					}),
				)
				.await?;
			if value.is_null() {
				return Ok(None);
			}
			let memory: StartMemory = serde_json::from_value(value)?;
			return Ok(Some(memory));
		}
		let outcome = if let Some(authority) = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
		{
			authority
				.memory_start_l0(outside, &self.federation.store, run, task)
				.await
		} else {
			crate::apps::knowledge::services::memory_lookup::l0::start_l0(
				outside,
				&self.federation.store,
				run,
				task,
			)
			.await
		};
		outcome.map_err(aidash_application::Error::from)
	}

	async fn hydrate_start_l0(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<Value> {
		if !run.is_local(self.federation.store.deployment.as_str()) {
			return self
				.native_home()
				.command(
					outside,
					"memory_hydrate_l0",
					serde_json::json!({
						"run_id": run.id,
						"documents": documents,
					}),
				)
				.await
				.map_err(Into::into);
		}
		let result = if let Some(authority) = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
		{
			authority
				.memory_hydrate_l0(outside, &self.federation.store, run, documents)
				.await
		} else {
			crate::apps::knowledge::services::memory_lookup::l0::hydrate_l0(
				outside,
				&self.federation.store,
				run,
				documents,
			)
			.await
		};
		result.map_err(Into::into)
	}

	fn context_source_plan(&self, run: &Run) -> Result<Vec<PlannedContextSource>> {
		self.native_context_source_plan(run)
	}
	async fn context_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		source: &ContextSourceHandle,
		worker: Uuid,
		frame: ContextSourceFrame<'_>,
	) -> SemanticContextRead {
		self.collect_context_source(outside, run, source, worker, frame)
			.await
	}

	fn node_id(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	fn store(&self) -> &dyn ExecutionStore {
		&self.run_store
	}
	fn catalog(&self) -> &dyn ExecutionCatalog {
		&self.federation.registry
	}
	fn authority(&self) -> Option<&dyn ExecutionAuthority> {
		self.authority
			.as_ref()
			.map(|authority| authority as &dyn ExecutionAuthority)
	}
	fn home(&self, _run: &Run) -> Box<dyn ExecutionHome> {
		Box::new(NativeHome(Arc::new(self.native_home()), Default::default()))
	}
	fn agent(&self, entry: &Entry) -> Result<ExecutionAgent> {
		let snapshot = self
			.step_run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| {
				aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
			})?;
		let config = AgentConfig::from_snapshot(snapshot)?;
		Ok(ExecutionAgent {
			model: config.run_model(&entry.id, &entry.version)?.cloned(),
			instructions: config.instructions,
			knowledge_digest: config.knowledge_digest,
			reference_files: config.reference_attachments.len(),
			tools: config.tools,
			skills: config.skills,
			conversation_memory: config.conversation_memory,
			context_policy: None,
			tool_parallelism: usize::from(aidash_domain::registry::bindings::MAX_TOOL_PARALLELISM),
			harness_contract: aidash_domain::registry::execution_contract(
				config.projection_version,
				config.harness_contract,
			)
			.map_err(aidash_application::Error::ProjectionRetired)?,
			prompt_cache: config.prompt_cache,
			prompt_cache_ttl: config.prompt_cache_ttl,
		})
	}
	fn tool_slots(&self) -> Option<&ToolSlots> {
		Some(&self.federation.store.tool_slots)
	}
	async fn collect_deliverable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		completion: &mut aidash_domain::deliverable::Completion,
		attachments: &[String],
	) -> Result<()> {
		use aidash_application::deliverables::DeliverablePort;
		let held = match &self.authority {
			Some(authority) => authority.release_if_held().await?,
			None => false,
		};
		self.federation
			.store
			.close_run_sessions(outside, run.id)
			.await;
		let task = run.task_id;
		let run_copy = run.clone();
		if held && let Some(authority) = &self.authority {
			authority.rejoin(outside).await?;
		}
		completion.deliverable.outside_versions = self
			.run_store
			.beside(outside, move |store, scope, outside| {
				Box::pin(async move { store.outside_versions(outside, &scope, &run_copy).await })
			})
			.await?;
		if run.is_local(self.federation.store.deployment.as_str()) {
			let tenant = self.run_store.scope.tenant_name().cloned().ok_or(
				aidash_application::Error::Internal("a local Run has no Tenant scope".into()),
			)?;
			completion.deliverable.drive_versions = self
				.run_store
				.beside(outside, move |store, _, outside| {
					Box::pin(async move {
						super::deliverables::DriveVersions {
							store: &store,
							tenant: tenant.as_str(),
						}
						.published_versions(outside, task)
						.await
						.map_err(Into::into)
					})
				})
				.await?;
		}
		if !attachments.is_empty() {
			let home = self.native_home();
			let authority =
				home.tool_authority()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
			completion.attachments = authority
				.completion_attachments(
					outside,
					&self.federation.store,
					run,
					&home,
					completion.message_id,
					attachments,
				)
				.await?;
		}

		Ok(())
	}
	async fn goal_evidence(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		goal: Option<&str>,
		attachments: &[String],
	) -> Result<aidash_domain::goal::evidence::Evidence> {
		let held = match &self.authority {
			Some(authority) => authority.release_if_held().await?,
			None => false,
		};
		let collected = super::goal_evidence::collect_without_attachments(
			outside,
			&self.federation.store,
			&self.run_store.scope,
			run,
			self.receiver_authority().as_ref(),
			goal,
		)
		.await;
		if held && let Some(authority) = &self.authority {
			authority.rejoin(outside).await?;
		}
		let mut evidence = collected?;
		if goal.is_some() && !attachments.is_empty() {
			(evidence.attachments, evidence.attachment_digests) = self
				.authority
				.as_ref()
				.map(|authority| authority.guard.authority())
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?
				.goal_attachments(outside, &self.federation.store, run, attachments)
				.await?;
		}
		Ok(evidence)
	}
	fn has_judgment_runner(&self) -> bool {
		self.federation.store.capabilities.0.runner.is_some()
	}
	async fn judgment_settings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::goal::investigation::Settings> {
		let store = self.federation.store.clone();
		let scope = store.run_tenancy(outside, run.id).await?;
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			))?
			.as_str()
			.to_owned();
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				crate::apps::identity::repositories::goal_judge::settings(tx, &tenant).await
			})
			.await
			.map_err(Into::into)
	}

	async fn judge_journal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		query: &investigation::Journal,
		model: &aidash_domain::registry::EntityRef,
	) -> Result<Option<Vec<aidash_domain::context::HistoryEntry>>> {
		let held = match &self.authority {
			Some(a) => a.release_if_held().await?,
			None => false,
		};
		let store = &self.federation.store;
		let result = crate::authorization::execution::with_run_access(
			outside,
			store,
			&run.metadata(),
			true,
			async |access| {
				crate::authorization::catalog::entry(access, model, "model.infer").await?;
				super::goal_evidence::judge_journal(access, store, run, query).await
			},
		)
		.await;
		if held && let Some(a) = &self.authority {
			a.rejoin(outside).await?
		}
		result.map_err(aidash_application::Error::from)?.ok_or(
			aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			),
		)
	}
	async fn judge_check(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		suite: investigation::Suite,
		operation: Uuid,
		remaining_ms: u64,
	) -> Result<Option<(Value, u64)>> {
		let held = match &self.authority {
			Some(a) => a.release_if_held().await?,
			None => false,
		};
		let result = super::task_pods::judgment::check(
			outside,
			&self.federation.store,
			run,
			run,
			suite,
			operation,
			remaining_ms,
		)
		.await;
		if held && let Some(a) = &self.authority {
			a.rejoin(outside).await?
		}
		result.map_err(Into::into)
	}
	async fn recheck_judgment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		model: &aidash_domain::registry::EntityRef,
	) -> Result<()> {
		let held = match &self.authority {
			Some(a) => a.release_if_held().await?,
			None => false,
		};
		let result = super::goal_evidence::recheck_judgment(
			outside,
			&self.federation.store,
			run,
			self.receiver_authority().as_ref(),
			model,
		)
		.await;
		if held && let Some(a) = &self.authority {
			a.rejoin(outside).await?
		}
		result.map_err(Into::into)
	}
	async fn judge_file(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		file: &aidash_application::ports::execution::investigation::File,
	) -> Result<Option<(Uuid, Value)>> {
		let held = match &self.authority {
			Some(a) => a.release_if_held().await?,
			None => false,
		};
		let result =
			super::goal_evidence::judge_file(outside, &self.federation.store, run, run, file).await;
		if held && let Some(a) = &self.authority {
			a.rejoin(outside).await?
		}
		result.map_err(Into::into)
	}
	async fn goal_judge_config(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_application::ports::execution::TenantGoalJudgeConfig> {
		let metadata = run.metadata();
		let store = self.federation.store.clone();
		let remote = self.receiver_authority();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				// The executing Tenant decides for a remote Run too (ADR 0270). Such a
				// Run has no grant of this Node's own, only its step's authority.
				if let Some(remote) = remote {
					let mut call = remote.call(outside).await?;
					let config = match call.access_mut() {
						Ok(access) => tenant_goal_judge_config(access).await,
						Err(error) => Err(error),
					};
					return call.end(config).await;
				}
				crate::authorization::execution::with_run_access(
					outside,
					&store,
					&metadata,
					true,
					async |access| tenant_goal_judge_config(access).await,
				)
				.await?
				.ok_or_else(|| {
					crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted)
				})
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value
		.map_err(Into::into)
	}
	async fn delivery_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		model: &ModelConfig,
	) -> Option<(Uuid, i64)> {
		if !model.is_openrouter()
			|| !model
				.media_routes
				.iter()
				.any(|route| route.compression_opt_out.is_some())
		{
			return None;
		}
		let tenant = self.authority.as_ref()?.guard.tenancy().tenant_name()?;
		crate::apps::identity::repositories::provider_credentials::delivery_credential(
			outside,
			&self.federation.store,
			tenant.as_str(),
			self.step_run.id,
		)
		.await
		.ok()
		.flatten()
	}

	fn worker_spool(&self) -> Arc<aidash_application::worker_budget::WorkerSpool> {
		self.federation.store.step_admission.spool().clone()
	}

	fn provider(&self, model: ModelConfig) -> Result<Arc<dyn ModelProvider>> {
		// Carries this node's Cache Salt Keys for Native Runs.
		// The Provider Credential pin is read in the step's own Tenant scope
		// (#521); without an admitted authority no Tenant is usable.
		let tenant = step_tenant(
			self.authority
				.as_ref()
				.map(|authority| authority.guard.tenancy()),
		);
		let media_opener = (!tenant.is_empty()).then(|| {
			Arc::new(
				crate::apps::workspaces::repositories::media::handle_opener::StoreMediaOpener {
					store: self.federation.store.clone(),
					run: self.step_run.clone(),
					tenant: tenant.clone(),
					home: self
						.authority
						.as_ref()
						.filter(|authority| authority.guard.is_remote())
						.map(|_| self.native_home()),
				},
			) as Arc<dyn aidash_application::ports::execution::media::MediaOpener>
		});
		let inner = crate::bootstrap::admitted_model_provider_with_media(
			&self.federation.store,
			model.clone(),
			Some(self.step_run.id),
			tenant.clone(),
			None,
			media_opener,
		)?;
		if tenant.is_empty() {
			return Ok(inner);
		}
		Ok(Arc::new(super::outages::RunProvider {
			store: self.federation.store.clone(),
			run: self.step_run.id,
			tenant,
			config: model,
			inner,
		}))
	}
	async fn poll_operation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		operation: &str,
		input: Value,
	) -> Result<Value> {
		if run.id != self.step_run.id
			|| !matches!(
				operation,
				"shell_poll"
					| "python_poll" | "document_poll"
					| aidash_domain::external_agent::POLL
			) {
			return Err(aidash_application::Error::Internal(
				"the operation is not a poll operation".into(),
			));
		}
		let home = self.native_home();
		let authority =
			home.authority
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		if operation == aidash_domain::external_agent::POLL {
			return authority
				.external_agent(outside, &self.federation.store, run, operation, input, "")
				.await
				.map_err(Into::into);
		}
		authority
			.host_poll(outside, &self.federation.store, run, operation, input)
			.await
			.map_err(Into::into)
	}
	async fn run_script_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		invocation: Uuid,
	) -> Result<Value> {
		use super::tools::script::command::{ScriptEnd, execute};
		use crate::authorization::execution::script_command::ScriptCall;
		use aidash_application::Error;
		if run.id != self.step_run.id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		let home = self.native_home();
		let authority = home.authority.as_ref().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
		let call = ScriptCall::Own(invocation);
		match execute(outside, &self.federation.store, authority, run, call)
			.await
			.map_err(Error::from)
		{
			Ok(ScriptEnd::Succeeded(output)) => Ok(output),
			Ok(
				ScriptEnd::Refused(reason)
				| ScriptEnd::Failed(reason)
				| ScriptEnd::Uncertain { reason, .. },
			) => Err(Error::Invalid(reason)),
			// The Pod could not be reached, so nothing ran and the step is retried.
			Err(Error::ToolNotDelivered { message, .. }) => Err(Error::Unavailable(message)),
			Err(error) => Err(error),
		}
	}
	async fn deliverable_correction(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		task: &Task,
	) -> Result<Option<Value>> {
		if task.id != run.task_id || run.id != self.step_run.id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let Some(request) =
			aidash_domain::deliverable::Correction::from_requirements(&task.requirements)?
		else {
			return Ok(None);
		};
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			))?;
		Ok(Some(
			authority
				.deliverable_correction(outside, self.federation, run, &request)
				.await?,
		))
	}

	async fn external_agent_findings_input(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		target: deliverable::ExternalAgentFindingsRequest,
	) -> Result<Option<ExternalAgentFindingsInput>> {
		let Some(authority) = self
			.authority
			.as_ref()
			.filter(|_| run.id == self.step_run.id)
		else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		};
		if target.run_id != run.id {
			let local = authority.guard.local_authority().ok_or(
				aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				),
			)?;
			return Ok(Some(
				local
					.external_agent_findings(outside, run, target, None)
					.await?,
			));
		}
		let tenant = authority.guard.tenant().await;
		let store = self.federation.store.clone();
		let scope = self.run_store.scope.clone();
		let run_id = run.id;
		let exchange_id = target.exchange_id;
		let report = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						match super::external_agent_history::get(tx, &tenant, run_id, exchange_id)
							.await
						{
							Ok(report) => Ok(Some(report)),
							Err(crate::Error::NotFound(_)) => Ok(None),
							Err(error) => Err(error),
						}
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value?;
		Ok(report.map(super::external_agent_history::findings_input))
	}
	async fn save_external_agent_findings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		target: deliverable::ExternalAgentFindingsRequest,
		findings: aidash_application::external_agent::findings::Findings,
	) -> Result<aidash_application::external_agent::findings::Findings> {
		let Some(authority) = self
			.authority
			.as_ref()
			.filter(|_| run.id == self.step_run.id)
		else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		};
		if target.run_id != run.id {
			let local = authority.guard.local_authority().ok_or(
				aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				),
			)?;
			return local
				.external_agent_findings(outside, run, target, Some(findings))
				.await?
				.saved
				.ok_or_else(|| {
					aidash_application::Error::Conflict(
						"External Agent findings were not saved".into(),
					)
				});
		}
		let tenant = authority.guard.tenant().await;
		let store = self.federation.store.clone();
		let scope = self.run_store.scope.clone();
		let run_id = run.id;
		let exchange_id = target.exchange_id;
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						crate::apps::execution::models::HumanRequest::require_active_run(
							tx.as_mut(),
							run_id,
						)
						.await?;
						super::external_agent_history::save_findings(
							tx,
							&tenant,
							run_id,
							exchange_id,
							findings,
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value
		.map_err(Into::into)
	}
	fn binding_resolver(&self) -> &dyn aidash_application::ports::bindings::BindingResolver {
		self
	}
	fn mcp_limits(&self) -> aidash_domain::agent_plugin::interaction::InteractionLimits {
		let profile = &self.federation.store.capabilities.0;
		let mut limits = profile.mcp;
		limits.human_wait_seconds = limits.human_wait_seconds.min(profile.approval_seconds);
		limits
	}

	async fn pin_plugin_tools(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		let snapshot = run.context.binding_snapshot.as_deref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		let sessions: std::sync::Arc<dyn aidash_application::ports::tools::PluginSessions> =
			std::sync::Arc::new(super::mcp_connections::Sessions {
				home: self.native_home(),
				store: self.federation.store.clone(),
				run: run.clone(),
				scope: self.run_store.scope.clone(),
				stdio: self.stdio_sessions(run),
			});
		aidash_application::plugin_tools::pin_for_run(outside, &sessions, run.id, snapshot)
			.await
			.map(Some)
	}
	async fn reconnect_plugin_tools(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		resource: &str,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		let Some(pinned) = &run.context.plugin_tools else {
			return Ok(None);
		};
		let snapshot = run.context.binding_snapshot.as_deref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		let sessions: std::sync::Arc<dyn aidash_application::ports::tools::PluginSessions> =
			std::sync::Arc::new(super::mcp_connections::Sessions {
				home: self.native_home(),
				store: self.federation.store.clone(),
				run: run.clone(),
				scope: self.run_store.scope.clone(),
				// Reconnecting re-lists only remote servers.
				stdio: None,
			});
		aidash_application::plugin_tools::reconnect_for_run(
			outside, &sessions, run.id, snapshot, pinned, resource,
		)
		.await
		.map(Some)
	}
	async fn close_plugin_sessions(&self, outside: &mut aidash_application::OutsideTx, run: Uuid) {
		if let Some(authority) = &self.authority
			&& let Err(error) = authority.guard.authority().release().await
		{
			tracing::warn!(%run, %error, "step authority release failed before session teardown");
			return;
		}
		self.federation.store.close_run_sessions(outside, run).await;
	}
	async fn approval_decider(
		&self,
		run: &Run,
		_token: Uuid,
	) -> Result<Option<aidash_application::ports::decision::DecisionPorts<'_>>> {
		use crate::apps::execution::repositories::decisions::{ChainAllowance, RunDecisionJournal};
		use aidash_domain::decision::{BoundDecider, DeciderConfig, DeciderPin};
		// Only a worker holding the Run's authority on its home Node may call a
		// Decider for it. A Run executing for another Node asks that Node.
		let Some(authority) = &self.authority else {
			return Ok(None);
		};
		if authority.guard.local_authority().is_none() {
			return Ok(None);
		}
		let definition = aidash_application::registry::system::approval_decider()?;
		let config: DeciderConfig = serde_json::from_value(definition.config.clone())?;
		let identity = aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: self.node_id().to_owned(),
			id: definition.id.clone(),
			version: definition.version.clone(),
		};
		let restrictions = Default::default();
		let decider = BoundDecider {
			pin: DeciderPin {
				definition_digest: aidash_domain::registry::rules::digest(&serde_json::to_value(
					&definition,
				)?),
				configuration_digest: config.digest()?,
				provider_implementation:
					aidash_application::registry::validation::decision_implementation_id(),
				identity,
			},
			config,
			restrictions,
		};
		let journal = RunDecisionJournal::new(
			&self.federation.store,
			run.clone(),
			decider.allowance(),
			ChainAllowance(decider.allowance()),
		)?;
		self.decision_ports(authority, run, decider, definition, Box::new(journal))
			.await
			.map(Some)
	}

	async fn recheck_source_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		content: &Value,
	) -> Result<()> {
		if let Some(authority) = &self.authority {
			authority
				.guard
				.recheck_source_observation(outside, &self.federation.store, content)
				.await?;
			if let Some(observed) = content.get("deliverable_correction") {
				let request = aidash_domain::deliverable::Correction::from_requirements(
					&content["task"]["requirements"],
				)?
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))?;
				let local = authority.guard.local_authority().ok_or(
					aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					),
				)?;
				local
					.recheck_deliverable_correction(outside, run, &request, observed)
					.await?;
			}
		} else if let Some(semantic) = content.get("semantic_memory").filter(|v| !v.is_null()) {
			let store = self.federation.store.clone();
			let scope = self.run_store.scope.clone();
			let semantic = semantic.clone();
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					crate::semantic::service::Lease::scoped_within(
						outside,
						&store,
						&scope,
						async |lease| {
							crate::semantic::services::memory_context::recheck(
								&store, lease, &semantic,
							)
							.await
						},
					)
					.await
				})
			})
			.await
			.map_err(|error| aidash_application::Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			output.value?;
		}
		let _ = run;
		Ok(())
	}

	async fn direct_skills(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		match self
			.authority
			.as_ref()
			.map(|authority| authority.guard.authority())
		{
			Some(authority) => authority
				.direct_skills(outside, &self.federation.store, run)
				.await
				.map_err(Into::into),
			None => Ok(vec![]),
		}
	}
	async fn direct_skill_body(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		self.authority
			.as_ref()
			.map(|authority| authority.guard.authority())
			.ok_or_else(|| aidash_application::Error::NotFound("skill unavailable".into()))?
			.direct_skill_body(outside, &self.federation.store, run, skill_id, digest)
			.await
			.map_err(Into::into)
	}
	async fn source_revision(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		source: &ContextSourceHandle,
		run: &Run,
	) -> Result<Option<i64>> {
		self.planned_context_slot(run, source)?;
		Ok(None)
	}
	async fn source_retrieval_key(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		bindings: &str,
		frame: ContextSourceFrame<'_>,
	) -> Result<aidash_domain::context::sources::RetrievalKey> {
		aidash_application::execution::semantic_context::retrieval_key(
			run,
			bindings,
			frame,
			self.retrieval_scope(outside, run).await?,
		)
	}
	async fn retrieval_scope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::context::sources::RetrievalScope> {
		if let Some(authority) = &self.authority {
			return authority
				.guard
				.retrieval_scope(outside, &self.federation.store)
				.await
				.map_err(Into::into);
		}
		// Operator Runs carry no subject policy snapshot; their Tenant is the
		// one whose provider cache this Run already shares.
		let tenant = self.cache_scope(outside, run).await?.tenant;
		let revisions = crate::semantic::services::memory_context::source_revisions(
			outside,
			&self.federation.store,
			run,
		)
		.await?;
		Ok(aidash_domain::context::sources::RetrievalScope {
			tenant,
			subject: "deployment_administrator".into(),
			authorization_revision: None,
			index_revision: revisions.index,
			participant_revision: revisions.participant,
			corpus_digest: Some(revisions.corpus),
		})
	}
	async fn cache_scope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::projection::CacheScope> {
		// The executing node's local Tenant: the worker's Access for scoped and
		// remote Runs (the receiver's mapped Tenant), otherwise the Tenant that
		// owns the local thread.
		let tenant = match &self.authority {
			Some(authority) => authority.guard.tenant().await,
			None => {
				self.federation
					.store
					.thread_tenant(outside, run.thread_id)
					.await?
			}
		};
		self.federation
			.store
			.native_cache_scope(run.context.cache_pin, tenant)
	}

	async fn run_message_limit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<usize> {
		self.federation
			.run_message_limit(outside, run)
			.await
			.map_err(Into::into)
	}
	async fn url_intents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Vec<aidash_domain::research::intent::UrlIntent>> {
		self.federation
			.store
			.url_intents(outside, &self.run_store.scope, run.id)
			.await
			.map_err(Into::into)
	}
	async fn deliver_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		// Only the Home of a Run that executes for another Node is asked.
		if run.is_local(self.node_id()) {
			return Ok(());
		}
		let (federation, run) = (self.federation.clone(), run.clone());
		let _ = outside;
		beside_step(move |outside| {
			Box::pin(async move { federation.deliver_run_messages(outside, &run).await })
		})
		.await
	}
	async fn reconcile_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		// Only the Home of a Run that executes for another Node is asked.
		if run.is_local(self.node_id()) {
			return Ok(());
		}
		let (federation, run) = (self.federation.clone(), run.clone());
		let _ = outside;
		beside_step(move |outside| {
			Box::pin(async move { federation.reconcile_run_messages(outside, &run).await })
		})
		.await
	}
	async fn require_terminal_safe_delivery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		// Only the Home of a Run that executes for another Node is asked.
		if run.is_local(self.node_id()) {
			return Ok(());
		}
		let (federation, run) = (self.federation.clone(), run.clone());
		let _ = outside;
		beside_step(move |outside| {
			Box::pin(async move {
				federation
					.require_terminal_safe_delivery(outside, &run)
					.await
			})
		})
		.await
	}
	async fn transition_terminal_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		status: TaskStatus,
	) -> Result<TaskStatus> {
		let (federation, run) = (self.federation.clone(), run.clone());
		let _ = outside;
		beside_step(move |outside| {
			Box::pin(async move {
				federation
					.transition_terminal_run_messages(outside, &run, status)
					.await
					.map(|task| task.status)
			})
		})
		.await
	}

	fn capture_task_scope(
		&self,
	) -> Arc<dyn aidash_application::ports::execution::worker::TaskScope> {
		Arc::new(crate::database::task_scope::CapturedTaskScope::capture())
	}
	async fn wait_for_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> Result<InferenceInterruption> {
		super::super::services::runtime::wait_for_inference_interruption(
			&self.federation.store,
			&self.run_store.scope,
			run,
			included_input_seq,
		)
		.await
		.map_err(Into::into)
	}
	fn watch_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<InferenceInterruption>> + Send + 'static>,
	> {
		let store = self.federation.store.clone();
		let scope = self.run_store.scope.clone();
		Box::pin(async move {
			super::super::services::runtime::wait_for_inference_interruption(
				&store,
				&scope,
				run,
				included_input_seq,
			)
			.await
			.map_err(Into::into)
		})
	}
	async fn summary_dependencies_current(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		dependencies: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool> {
		if dependencies.message_ids.is_empty() {
			return Ok(true);
		}
		if let Some(authority) = &self.authority {
			if run.id != self.step_run.id {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			return authority
				.guard
				.messages_readable(outside, &dependencies.message_ids)
				.await
				.map_err(Into::into);
		}
		// Trusted local execution has no worker policy: a dependency is current
		// while the message still exists in the Run's Thread.
		for id in &dependencies.message_ids {
			match self
				.federation
				.store
				.thread_record(
					outside,
					&self.run_store.scope,
					run.thread_id,
					"message",
					*id,
				)
				.await
			{
				Ok(_) => {}
				Err(crate::Error::NotFound(_) | crate::Error::ForbiddenBecause(_)) => {
					return Ok(false);
				}
				Err(error) => return Err(error.into()),
			}
		}
		Ok(true)
	}
	async fn external_agent_seat_attempt_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		task: &Task,
	) -> Result<ExternalAgentSeatAttemptContext> {
		if task.id != run.task_id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		self.seat_authority(run)?
			.external_agent_seat_attempt_context(outside, run, task)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_work(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatWork> {
		self.seat_authority(run)?
			.external_agent_seat_work(outside, run)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_return(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		answer: aidash_application::ports::execution::ExternalAgentSeatReturn,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatReturned> {
		self.seat_authority(run)?
			.external_agent_seat_return(outside, self.federation, run, answer)
			.await
			.map_err(Into::into)
	}
	async fn submit_external_agent_seat_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request: ExternalAgentSeatJobRequest,
	) -> Result<ExternalAgentSeatJobStatus> {
		self.seat_authority(run)?
			.submit_external_agent_seat_job(outside, &self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn poll_external_agent_seat_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		operation_id: Uuid,
	) -> Result<ExternalAgentSeatJobStatus> {
		self.seat_authority(run)?
			.poll_external_agent_seat_job(outside, run, operation_id)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_hold(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		hold_id: uuid::Uuid,
		hold_generation: u64,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldState> {
		self.seat_authority(run)?
			.external_agent_seat_hold(outside, run, hold_id, hold_generation)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_reconciled(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request_id: Uuid,
	) -> Result<bool> {
		self.seat_authority(run)?
			.external_agent_seat_reconciled(outside, &self.federation.store, run, request_id)
			.await
			.map_err(Into::into)
	}
	async fn handle_external_agent_seat_signal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		operation_id: Uuid,
		signal: &aidash_domain::external_agent::ExternalAgentSignal,
		needs_reconciliation: bool,
	) -> Result<ExternalAgentSeatHoldOutcome> {
		self.seat_authority(run)?
			.handle_external_agent_seat_signal(
				outside,
				&self.federation.store,
				run,
				operation_id,
				signal,
				needs_reconciliation,
			)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl aidash_application::ports::bindings::BindingResolver for Environment<'_> {
	async fn tools(&self, outside: &mut aidash_application::OutsideTx, run: &Run) -> Result<Tools> {
		let providers = Arc::new(super::bindings::Providers {
			federation: self.federation.clone(),
			home: self.native_home(),
			scope: self.run_store.scope.clone(),
		});
		let Some(authority) = &self.authority else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		};
		let authority = authority.guard.binding_authority();
		let mut tools = aidash_application::registry::bindings::execution::PinnedResolver {
			providers: providers.clone(),
			authority,
			sessions: Some(Arc::new(super::mcp_connections::Sessions {
				home: self.native_home(),
				store: self.federation.store.clone(),
				run: run.clone(),
				scope: self.run_store.scope.clone(),
				stdio: self.stdio_sessions(run),
			})),
		}
		.tools(outside, run)
		.await?;
		// Journal retrieval is intrinsic, but becomes available only after the
		// offloader has removed something from this Run's projection.
		tools.retain(|_, tool| {
			let contract = tool.contract();
			let journal = match &contract.identity {
				aidash_domain::tool::ToolIdentity::Builtin(id) => {
					["journal_query", "journal_search", "journal_read"]
						.iter()
						.any(|name| id == &format!("builtin:{name}"))
				}
				aidash_domain::tool::ToolIdentity::Descriptor(id) => run
					.context
					.binding_snapshot
					.as_ref()
					.is_some_and(|snapshot| {
						snapshot.bindings.iter().any(|binding| {
							&binding.identity == id
								&& serde_json::from_value::<
									aidash_domain::tool::providers::ToolDescriptor,
								>(binding.definition.config.clone())
								.is_ok_and(|descriptor| descriptor.provider == "core.journal@1")
						})
					}),
				_ => false,
			};
			!journal
		});
		let reader = run.clone();
		let handed = self
			.run_store
			.beside(outside, move |store, scope, outside| {
				Box::pin(async move {
					super::context_journal::handed_to_run(outside, &store, &scope, &reader).await
				})
			})
			.await?;
		// Before the Subnode filter, so a conducted member is never offered a journal
		// tool its authority refuses: a refused call pauses the Run for a person (#1379).
		if handed.is_some() || aidash_domain::context::journal_query::offloaded_any(&run.context) {
			for name in aidash_application::registry::system::journal_tools(
				self.federation.store.capabilities.0.runner.is_some(),
			) {
				if tools.contains_key(*name) {
					return Err(aidash_application::Error::Conflict(format!(
						"Journal tool alias is already bound: {name}"
					)));
				}
				let note = handed.map(|(creator, range)| format!(" The creating Run handed this Task journal range {} through {}. Set run_id to {} and request only this range to inspect it. Omit run_id to inspect your own Journal.", range.from_seq, range.through_seq, creator));
				tools.insert((*name).to_owned(), providers.intrinsic_tool(name, note)?);
			}
		}
		if let Some(coordination) = self
			.authority
			.as_ref()
			.expect("checked above")
			.guard
			.subnode_tool_filter(outside, &mut tools)
			.await?
		{
			for name in &coordination.tools {
				if let Some(existing) = tools.get(*name) {
					// Only the matching builtin may occupy a mandatory alias.
					let is_matching = match existing.contract().identity {
						aidash_domain::tool::ToolIdentity::Builtin(ref identity) => {
							identity == &format!("builtin:{name}")
						}
						aidash_domain::tool::ToolIdentity::Descriptor(ref identity) => run
							.context
							.binding_snapshot
							.as_ref()
							.is_some_and(|snapshot| {
								snapshot.bindings.iter().any(|binding| {
									&binding.identity == identity
										&& serde_json::from_value::<
											aidash_domain::tool::providers::ToolDescriptor,
										>(binding.definition.config.clone())
										.is_ok_and(|descriptor| {
											descriptor.provider.starts_with("core.")
												&& descriptor.operation == *name
										})
								})
							}),
						_ => false,
					};
					if !is_matching {
						return Err(aidash_application::Error::Conflict(format!(
							"Subnode coordination alias is already bound: {name}"
						)));
					}
				}
				tools.insert(
					(*name).to_owned(),
					providers.coordination_tool(run, name, coordination.tool_shape)?,
				);
			}
		}
		if run.agent_id == aidash_domain::tool::conductor::ID {
			// The snapshot has already checked each operation against the
			// Conductor's role. Drop intrinsic tools added after that check.
			let snapshot = run.context.binding_snapshot.as_deref().ok_or_else(|| {
				aidash_application::Error::Invalid("Conductor has no Binding snapshot".into())
			})?;
			tools.retain(|name, _| {
				snapshot.bindings.iter().any(|binding| {
					binding.excluded_reason.is_none()
						&& binding.alias.as_deref() == Some(name.as_str())
				})
			});
		}
		// A Node executor acts as a recipient only for results in its own
		// authenticated admission. The Home checks the Task and route on use.
		let delivery = if run.is_local(self.federation.store.deployment.as_str()) {
			&[][..]
		} else {
			let (providers, run) = (providers.clone(), run.clone());
			self.run_store
				.beside(outside, move |_, _, outside| {
					Box::pin(async move {
						providers
							.remote_delivery_tools(outside, &run)
							.await
							.map_err(Into::into)
					})
				})
				.await?
		};
		for name in delivery {
			if tools.contains_key(*name) {
				return Err(aidash_application::Error::Conflict(format!(
					"Delivery tool alias is already bound: {name}"
				)));
			}
			tools.insert(
				(*name).to_owned(),
				providers.coordination_tool(run, name, None)?,
			);
		}
		// Last, so the coordination and journal tools added above are filtered too.
		self.authority
			.as_ref()
			.expect("checked above")
			.guard
			.remote_tool_filter(outside, &mut tools)
			.await?;
		Ok(tools)
	}
}

impl Environment<'_> {
	async fn documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		_entry: &Entry,
	) -> Result<Value> {
		let snapshot = self
			.step_run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| {
				aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
			})?;
		let tenant = self
			.federation
			.store
			.run_tenant(outside, self.step_run.id)
			.await?;
		self.federation
			.registry
			.automatic_documents(outside, &tenant, snapshot)
			.await
			.map_err(Into::into)
	}
	// Keep the native retrieval boundary's admission, query, and budget inputs explicit.
	#[allow(clippy::too_many_arguments)]
	async fn semantic_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		task: &Task,
		inputs: &[(InputRead, String)],
		budget: usize,
		entry: &Entry,
		degrade_on_outage: bool,
	) -> SemanticContextRead {
		let mut thread_retrieved = false;
		let result: Result<Option<Value>> = async {
			let settings =
				AgentConfig::automatic_context(run.context.binding_snapshot.as_ref().ok_or_else(
					|| aidash_application::Error::Invalid("Run has no Binding snapshot".into()),
				)?)?;
			if !settings.semantic_memory && !settings.thread_context {
				return Ok(None);
			}
			if let Some(authority) = &self.authority {
				let read = authority
					.guard
					.semantic_context(
						outside,
						&self.federation.store,
						task,
						inputs,
						budget,
						degrade_on_outage,
					)
					.await;
				thread_retrieved = read.thread_retrieved;
				return read.result;
			}
			let _ = entry;
			let agent = settings;
			let saved = crate::semantic::service::Lease::scoped_within(
				outside,
				&self.federation.store,
				&self.run_store.scope,
				async |lease| crate::semantic::native_memory::SavedLease::from_scoped(lease),
			)
			.await?;
			let query = aidash_domain::context::source::QueryMaterial::for_task(
				task,
				inputs,
				aidash_domain::context::source::MAX_SOURCE_BYTES,
			)
			.text;
			let degrade = degrade_on_outage && agent.thread_degrades;
			let semantic = crate::semantic::service::context_in(
				&self.federation.store,
				outside,
				&saved,
				run,
				&query,
				crate::semantic::services::memory_context::thread_budget(budget)?,
				&agent,
				degrade,
			)
			.await?;
			let semantic = match semantic {
				// Optional thread context may degrade; memory still follows
				// and still fails closed (ADR 0059).
				// A Data Protection refusal never clears by waiting, so an
				// optional slot degrades at once instead of after retries (#963).
				aidash_application::semantic::retrieval::ThreadContext::Unavailable(cause)
					if degrade
						|| (cause
							== aidash_domain::semantic::degraded::OutageCause::DataProtection
							&& agent.thread_degrades) =>
				{
					Some(aidash_domain::semantic::degraded::marker(cause))
				}
				// Only the READY part of an incomplete index (ADR 0129).
				aidash_application::semantic::retrieval::ThreadContext::Partial(result)
					if degrade =>
				{
					Some(aidash_domain::semantic::degraded::partial(
						serde_json::to_value(result)?,
					))
				}
				thread => thread.required()?.map(serde_json::to_value).transpose()?,
			};
			thread_retrieved = semantic
				.as_ref()
				.is_some_and(|value| aidash_domain::semantic::degraded::degraded(value).is_none());
			crate::semantic::services::memory_context::envelope(semantic, budget)
				.map_err(Into::into)
		}
		.await;
		SemanticContextRead {
			selections: vec![],
			contributions: vec![],
			thread_retrieved,
			result,
		}
	}
}

mod sources;
