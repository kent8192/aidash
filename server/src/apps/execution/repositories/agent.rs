//! Native persistence and authority adapters for the application agent executor.
use crate::{
	authorization::execution::Guard,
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

/// How many of a Run's newest Thread task changes one wake reports.
const THREAD_EVENT_WINDOW: u64 = 32;

#[async_trait]
impl ExecutionStore for RunStore {
	async fn duty_script(&self, run: &Run) -> Result<aidash_domain::duties::scripts::TaskScript> {
		let task = run.task_id;
		Ok(self
			.store
			.pool
			.scoped(&self.scope, async |tx| {
				crate::apps::workspaces::repositories::duty_scripts::invocation(&mut **tx, task)
					.await
			})
			.await?)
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
		let mut tx = self.store.pool.begin(&self.scope).await?;
		let row = tx
			.fetch_one(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		let pending: i64 = row
			.get("pending")
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		tx.commit().await?;
		Ok(u64::try_from(pending).unwrap_or_default())
	}
	async fn held_work_revision(&self, run: &Run) -> Result<Option<u64>> {
		if run.agent_id == aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let mut tx = self.store.pool.begin(&self.scope).await?;
		let held = crate::authorization::execution::conductor::settlement::held_work_revision(
			&mut *tx, run,
		)
		.await?;
		tx.commit().await?;
		Ok(held)
	}
	async fn task_plan_activity(&self, run: &Run) -> Result<Option<PlanActivity>> {
		if run.agent_id != aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let mut tx = self.store.pool.begin(&self.scope).await?;
		// The receiving Run carries the Home IDs. Its Task Plan belongs to the
		// private Card associated with the local admission.
		let thread = if run.is_local(self.store.deployment.as_str()) {
			run.thread_id
		} else {
			crate::apps::workspaces::repositories::conducted::receiving_thread(&mut *tx, run.id)
				.await?
				.ok_or(crate::Error::Forbidden)?
		};
		let activity =
			crate::apps::identity::services::execution::conductor::plan::activity_cached(
				&mut *tx,
				thread,
				self.store.deployment.as_str(),
				&self.store.journal_cache,
			)
			.await?;
		tx.commit().await?;
		Ok(activity)
	}
	async fn workspace_events(&self, run: &Run, after: i64) -> Result<ThreadEvents> {
		use crate::apps::execution::activation::repositories::scheduling;
		use reinhardt::db::orm::execution::convert_values;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, Func, IntoIden, Order, PostgresQueryBuilder, Query,
			QueryStatementBuilder, SimpleExpr,
		};
		let watched = run.recovery.watched_tasks();
		let reasons = if let Some(tasks) = watched.as_deref() {
			scheduling::team_wait_event_condition(tasks)
		} else {
			reinhardt::query::Condition::any()
				.add(Expr::col("reason").like("thread_task:%"))
				.add(Expr::col("reason").like("context_retry_exhausted:%"))
				.add(scheduling::deliverable_duty_event_condition())
		};
		// When waiting on watched Tasks, keep only the newest terminal
		// activation per Task before taking the window so repeated transitions
		// of one Task (such as a reopened handoff) cannot crowd out another
		// watched member and advance the cursor past it (#2008).
		let deduped = watched.is_some().then(|| {
			let reason = Expr::col((Alias::new("run_activations"), Alias::new("reason")));
			let dedup_key: SimpleExpr = Expr::case()
				.when(
					reason.clone().like("thread_task:%"),
					SimpleExpr::FunctionCall(
						"substr".into_iden(),
						vec![
							reason.into(),
							Expr::value(1_i32).into(),
							Expr::value(48_i32).into(),
						],
					),
				)
				.else_result(
					SimpleExpr::from(Expr::col((
						Alias::new("run_activations"),
						Alias::new("generation"),
					)))
					.cast_as("text"),
				)
				.into();
			let mut eligible = Query::select();
			eligible
				.columns([Alias::new("generation"), Alias::new("reason")])
				.expr_as(dedup_key, Alias::new("dedup_key"))
				.from(Alias::new("run_activations"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("generation").gt(Expr::value(after)))
				.cond_where(reasons.clone());
			let mut latest = Query::select();
			latest
				.distinct_on([Alias::new("dedup_key")])
				.columns([Alias::new("generation"), Alias::new("reason")])
				.from_subquery(eligible, Alias::new("eligible"))
				.order_by(Alias::new("dedup_key"), Order::Asc)
				.order_by(Alias::new("generation"), Order::Desc);
			latest
		});
		let (sql, values) = if let Some(source) = deduped.clone() {
			Query::select()
				.columns([Alias::new("generation"), Alias::new("reason")])
				.from_subquery(source, Alias::new("latest"))
				.order_by(Alias::new("generation"), Order::Desc)
				.limit(THREAD_EVENT_WINDOW)
				.build(PostgresQueryBuilder)
		} else {
			Query::select()
				.columns([Alias::new("generation"), Alias::new("reason")])
				.from(Alias::new("run_activations"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("generation").gt(Expr::value(after)))
				.cond_where(reasons.clone())
				.order_by(Alias::new("generation"), Order::Desc)
				.limit(THREAD_EVENT_WINDOW)
				.build(PostgresQueryBuilder)
		};
		let mut tx = self.store.pool.begin(&self.scope).await?;
		let rows = tx
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		let decode = |row: reinhardt::db::backends::Row| -> crate::Result<(i64, String)> {
			Ok((
				row.get("generation")
					.map_err(reinhardt::core::exception::Error::from)?,
				row.get("reason")
					.map_err(reinhardt::core::exception::Error::from)?,
			))
		};
		let mut rows = rows
			.into_iter()
			.map(decode)
			.collect::<crate::Result<Vec<_>>>()?;
		let window_full = rows.len() as u64 == THREAD_EVENT_WINDOW;
		let oldest_generation = rows.last().map(|row| row.0);
		// A handoff remains pending until its own result is consumed. Reserve
		// a slot if other eligible changes filled the entire window first.
		if window_full
			&& let Some(child) = run.recovery.handoff_task
			&& let Some(oldest) = oldest_generation
		{
			let terminal = scheduling::terminal_task_reasons(child);
			if !rows.iter().any(|(_, reason)| terminal.contains(reason)) {
				let (sql, values) = Query::select()
					.columns([Alias::new("generation"), Alias::new("reason")])
					.from(Alias::new("run_activations"))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("generation").gt(Expr::value(after)))
					.and_where(Expr::col("generation").lt(Expr::value(oldest)))
					.and_where(Expr::col("reason").is_in(terminal))
					.order_by(Alias::new("generation"), Order::Desc)
					.limit(1)
					.build(PostgresQueryBuilder);
				if let Some(row) = tx
					.fetch_optional(&sql, convert_values(values))
					.await
					.map_err(crate::Error::from)?
				{
					rows.pop();
					rows.push(decode(row)?);
				}
			}
		}
		let mut events = Vec::with_capacity(rows.len());
		// A Task may be reopened and fail again before this wake. Only its
		// newest activation can refer to the Task's current completion key.
		let mut seen = std::collections::BTreeSet::new();
		for (generation, reason) in rows {
			if let Some(event) =
				crate::apps::workspaces::repositories::duty_events::event_of_activation(&reason)
			{
				let delivered = crate::apps::workspaces::repositories::duty_events::event(
					&mut *tx, run.id, event,
				)
				.await?;
				if let Some((event, kind)) = delivered {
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
					if let Some(aidash_domain::duties::scripts::RouterAction::Deliver {
						input,
						..
					}) = &event.router
					{
						duty_event["input"] = serde_json::json!(input);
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
				}
				continue;
			}
			if let Some(task) = reason.strip_prefix("context_retry_exhausted:") {
				// An Intervention is a notice, never a Task completion or an
				// invitation to read the child's private recovery details.
				events.push(ThreadEvent {
					generation,
					task_id: Uuid::parse_str(task).map_err(|_| {
						aidash_application::Error::Invalid("invalid intervention task".into())
					})?,
					thread_id: None,
					completion_message_id: None,
					status: context::recovery::Failure::ContextRetryExhausted
						.label()
						.into(),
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
			let task =
				crate::apps::workspaces::repositories::goals::task(&mut *tx, task_id, false).await;
			let newest = seen.insert(task_id);
			let (thread_id, completion_message_id, outcome, outcome_reason) = match task {
				Ok(task)
					if newest && task.status.as_str() == status && task.status.is_terminal() =>
				{
					let message =
						crate::apps::workspaces::repositories::goals::completion_message_id(
							&mut *tx, &task,
						)
						.await?;
					(
						Some(task.thread_id),
						message,
						task.outcome,
						task.outcome_reason,
					)
				}
				Ok(task) => (Some(task.thread_id), None, None, None),
				Err(crate::Error::Forbidden | crate::Error::ForbiddenBecause(_)) => {
					(None, None, None, None)
				}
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
		events.reverse();
		// Count before the original window. Swapping in an older handoff
		// displaces exactly one event, so the number dropped is unchanged.
		let mut dropped = 0;
		if window_full && let Some(oldest) = oldest_generation {
			let (sql, values) = if let Some(source) = deduped {
				Query::select()
					.expr_as(
						Func::count(Expr::col("generation").into()),
						Alias::new("dropped"),
					)
					.from_subquery(source, Alias::new("latest"))
					.and_where(Expr::col("generation").lt(Expr::value(oldest)))
					.build(PostgresQueryBuilder)
			} else {
				Query::select()
					.expr_as(
						Func::count(Expr::col("generation").into()),
						Alias::new("dropped"),
					)
					.from(Alias::new("run_activations"))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("generation").gt(Expr::value(after)))
					.and_where(Expr::col("generation").lt(Expr::value(oldest)))
					.cond_where(reasons)
					.build(PostgresQueryBuilder)
			};
			let row = tx
				.fetch_one(&sql, convert_values(values))
				.await
				.map_err(crate::Error::from)?;
			let count: i64 = row
				.get("dropped")
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
			dropped = u64::try_from(count).unwrap_or_default();
		}
		tx.commit().await?;
		Ok(ThreadEvents { events, dropped })
	}
	async fn observe_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.sources_observed",
		)
		.await?;
		Ok(())
	}
	async fn degrade_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.semantic_degraded",
		)
		.await?;
		Ok(())
	}
	async fn recover_sources(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.semantic_recovered",
		)
		.await?;
		Ok(())
	}
	async fn pin_skill_rendering(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.skill_rendering_pinned",
		)
		.await?;
		Ok(())
	}
	async fn pin_plugin_tools(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.plugin_tools_pinned",
		)
		.await?;
		Ok(())
	}
	async fn checkpoint_memory_notices(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.memory_notice",
		)
		.await?;
		Ok(())
	}
	async fn checkpoint_mcp(&self, run: &mut Run, token: Uuid) -> Result<()> {
		*run = Store::save_run(
			&self.store,
			&self.scope,
			run,
			token,
			"execution.mcp_checkpoint",
		)
		.await?;
		Ok(())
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

	async fn save_run(&self, run: &Run, token: Uuid, event: &str) -> Result<()> {
		crate::database::contention::operation(
			"save_run",
			Store::save_run(&self.store, &self.scope, run, token, event),
		)
		.await
		.map(|_| ())
		.map_err(Into::into)
	}
	async fn external_agent_allowance_end(
		&self,
		run: &Run,
		operation: Uuid,
	) -> Result<Option<ExternalAgentSeatHoldState>> {
		let Some(tenant) = self.scope.tenant_name() else {
			return Ok(None);
		};
		let mut tx = self.store.pool.begin(&self.scope).await?;
		let ended = crate::apps::execution::repositories::external_agent_profiles::allowance_end(
			tx.as_mut(),
			tenant.as_str(),
			run.id,
			operation,
		)
		.await?;
		tx.commit().await?;
		Ok(ended)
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
		crate::database::provider_io::isolated_task(async move {
			Store::append_inference_progress(&store, &scope, run_id, token, attempt, &batch)
				.await
				.map_err(Into::into)
		})
		.await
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
	async fn emit(&self, thread: Option<Uuid>, kind: &str, data: Value) -> Result<Event> {
		Store::emit(&self.store, &self.scope, thread, kind, data)
			.await
			.map_err(Into::into)
	}
	async fn run_inputs(&self, run: Uuid) -> Result<Vec<aidash_domain::run_input::RunInput>> {
		Store::run_inputs(&self.store, &self.scope, run)
			.await
			.map_err(Into::into)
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
		let result = Store::invocation_start(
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
			status: result.status,
			result: result.result,
			agent_refusal: result.agent_refusal,
			uncertain_reason: result.uncertain_reason,
			retrying: result.delivery_pending,
			unexecuted: false,
		})
	}
	async fn invocation_unplaced(&self, run: &Run, token: Uuid, key: &str) -> Result<()> {
		super::placement::unsent(&self.store, &self.scope, run.id, token, key).await?;
		Ok(())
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
		run: &Run,
		token: Uuid,
		key: &str,
		name: &str,
		input: &Value,
	) -> Result<Option<Value>> {
		self.store
			.pool
			.atomic(&self.scope, async |tx| {
				use crate::apps::execution::models::{
					Invocation as InvocationRecord, Run as RunRecord,
				};
				if !RunRecord::hold_worker_lease(tx, run.id, token).await? {
					return Err(crate::Error::Conflict(
						"worker lease lost while recalling sampling".into(),
					));
				}
				InvocationRecord::completed(tx, run.id, key, name, input).await
			})
			.await
			.map_err(Into::into)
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
		Ok(
			Store::invocation_start_batch(&self.store, &self.scope, run, token, &calls)
				.await?
				.into_iter()
				.map(|(invocation, unexecuted)| InvocationOutcome {
					status: invocation.status,
					result: invocation.result,
					agent_refusal: invocation.agent_refusal,
					uncertain_reason: invocation.uncertain_reason,
					retrying: invocation.delivery_pending,
					unexecuted,
				})
				.collect(),
		)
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
	async fn run_message_has_media(&self, messages: &[Uuid]) -> Result<bool> {
		Store::run_message_has_media(&self.store, &self.scope, messages)
			.await
			.map_err(Into::into)
	}
	async fn context_journal(
		&self,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<aidash_domain::context::HistoryEntry>> {
		Store::context_journal(&self.store, &self.scope, run, from, through)
			.await
			.map_err(Into::into)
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

struct NativeHome(Home);

#[async_trait]
impl ExecutionHome for NativeHome {
	async fn human_request(
		&self,
		_: &Run,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		self.0
			.human_request(kind, prompt, key)
			.await
			.map_err(Into::into)
	}
	async fn human_request_by_id(&self, id: Uuid) -> Result<HumanRequest> {
		self.0.human_request_by_id(id).await.map_err(Into::into)
	}
	async fn close_human_request(&self, id: Uuid, response: Value) -> Result<HumanRequest> {
		self.0
			.close_human_request(id, response)
			.await
			.map_err(Into::into)
	}

	async fn node_handoff_origin(&self) -> Result<Option<NodeHandoffOrigin>> {
		use aidash_application::ports::authorization::peer::PeerAdmissionRecords;
		use aidash_domain::federation::execution::Description;

		if self.0.local() {
			return Ok(None);
		}
		let f = &self.0.federation;
		let run = &self.0.run;
		let Some(record) = crate::bootstrap::peer_admission_records(&f.store)
			.record(run.id)
			.await?
		else {
			return Ok(None);
		};
		let description: Description = serde_json::from_value(record.description.clone())?;
		if !record.matches_run(run, &description) {
			return Err(aidash_application::Error::Forbidden);
		}
		let Some(handoff) = description.node_handoff else {
			return Ok(None);
		};
		// Identical Tenant names on different Deployments confer no trust.
		let sibling =
			f.tenant_of_node_address(&record.source_node)
				.await?
				.as_deref() == Some(record.tenant.as_str());
		Ok(Some(if sibling {
			NodeHandoffOrigin::SameTenant
		} else {
			NodeHandoffOrigin::OtherTenant { goal: handoff.goal }
		}))
	}

	async fn plan_wake(
		&self,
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
		Ok(authority.plan_wake(self.0.run.thread_id).await?)
	}

	async fn pending_playbook_omissions(&self) -> Result<Vec<String>> {
		let authority = self
			.0
			.authority
			.as_ref()
			.ok_or(aidash_application::Error::Forbidden)?;
		Ok(authority
			.pending_playbook_omissions(self.0.run.thread_id)
			.await?)
	}

	async fn task(&self) -> Result<Task> {
		let mut task = Home::task(&self.0).await?;
		if self.0.run.agent_id == aidash_domain::tool::conductor::ID && self.0.local() {
			let authority = self
				.0
				.authority
				.as_ref()
				.ok_or(aidash_application::Error::Forbidden)?;
			let context = authority.conductor_context(task.thread_id).await?;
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
	async fn claim(&self, task: &Task, agent: &Entry) -> Result<Task> {
		Home::claim(&self.0, task, agent).await.map_err(Into::into)
	}
	async fn transition(&self, next: TaskStatus) -> Result<Task> {
		Home::transition(&self.0, next).await.map_err(Into::into)
	}
	async fn read_record(&self, kind: &str, id: &str) -> Result<Value> {
		Home::read_record(&self.0, kind, id)
			.await
			.map_err(Into::into)
	}
	async fn read_record_chunk(
		&self,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		Home::read_record_chunk(&self.0, kind, id, offset, maximum)
			.await
			.map_err(Into::into)
	}
	async fn read_subnode_record_chunk(
		&self,
		thread: Uuid,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		Home::read_subnode_record_chunk(&self.0, thread, kind, id, offset, maximum)
			.await
			.map_err(Into::into)
	}
	async fn observation(&self, offset: usize, limit: usize) -> Result<Value> {
		Home::observation(&self.0, offset, limit)
			.await
			.map_err(Into::into)
	}
	async fn step_observation(&self, offset: usize, limit: usize) -> Result<Value> {
		Home::step_observation(&self.0, offset, limit)
			.await
			.map_err(Into::into)
	}
	async fn observation_fitted(
		&self,
		offset: usize,
		limit: usize,
		fits: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>> {
		self.0
			.observation_fitted(offset, limit, |count, value| {
				fits(count, value).map_err(crate::Error::from)
			})
			.await
			.map_err(Into::into)
	}
	async fn record_goal_verdict(
		&self,
		verdict: &aidash_domain::goal::VerdictRecord,
	) -> Result<aidash_domain::goal::VerdictRecord> {
		self.0
			.record_goal_verdict(verdict)
			.await
			.map_err(Into::into)
	}
	async fn handoff_answer(&self, task: Uuid) -> Result<Option<String>> {
		self.0
			.authority
			.as_ref()
			.or(self.0.receiver.as_ref())
			.ok_or(aidash_application::Error::Forbidden)?
			.handoff_answer(&self.0.run, task)
			.await
			.map_err(Into::into)
	}
	async fn child_summary(&self, parent: Uuid) -> Result<ChildTaskSummary> {
		Home::child_summary(&self.0, parent)
			.await
			.map_err(Into::into)
	}
	async fn complete(
		&self,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		Home::complete(&self.0, key, completion, abandon)
			.await
			.map_err(Into::into)
	}
	async fn abandon_unassigned(&self, parent: Uuid, ids: &[Uuid]) -> Result<Vec<Uuid>> {
		Home::abandon_unassigned(&self.0, parent, ids)
			.await
			.map_err(Into::into)
	}
	async fn report(&self, key: &str, kind: &str, data: Value) -> Result<()> {
		Home::report(&self.0, key, kind, data)
			.await
			.map_err(Into::into)
	}
	async fn response_message(
		&self,
		token: Uuid,
		input_sequence: i64,
		key: &str,
		text: &str,
	) -> Result<()> {
		Home::response_message(&self.0, token, input_sequence, key, text)
			.await
			.map_err(Into::into)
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
	async fn settle(self: Box<Self>, response: &ModelResponse) -> Result<()> {
		let Self(reservation) = *self;
		reservation.settle(response).await.map_err(Into::into)
	}
	async fn abort(self: Box<Self>) -> Result<()> {
		let Self(reservation) = *self;
		reservation.abort().await.map_err(Into::into)
	}
}
pub(crate) struct Visibility<'a> {
	pub visibility: &'a mut VisibilityEpoch,
	pub store: &'a Store,
	pub tenant: Option<&'a str>,
}
#[async_trait]
impl ExecutionVisibility for Visibility<'_> {
	async fn suspend(&mut self) -> Result<()> {
		self.visibility.suspend().await.map_err(Into::into)
	}
	/// After a model or plugin wait, the harness rechecks its Visibility Epoch
	/// before reacquiring authority. The Run can wait behind an Authority Change
	/// here without holding an authority transaction (ADR 0121).
	async fn resume(&mut self) -> Result<()> {
		if let Some(tenant) = self.tenant {
			crate::database::authority_change::enter(&self.store.pool, tenant).await;
		}
		self.visibility.resume(self.store).await.map_err(Into::into)
	}
}
#[cfg(test)]
#[path = "../tests/agent_recheck.rs"]
mod recheck_tests;

struct Authority<'a> {
	// The worker suspends or resumes after selecting the provider. Wait
	// for the aborted recheck to drop its transaction before proceeding.
	recheck: Arc<tokio::sync::Mutex<()>>,
	#[cfg(test)]
	rechecked: Option<Arc<tokio::sync::Notify>>,
	guard: &'a Guard,
	federation: &'a Federation,
}

#[async_trait]
impl ExecutionAuthority for Authority<'_> {
	async fn action(&self, action: &str, kind: &str, id: Uuid) -> Result<()> {
		self.guard
			.action(action, kind, id)
			.await
			.map_err(Into::into)
	}
	async fn inference(&self) -> Result<()> {
		self.guard.inference().await.map_err(Into::into)
	}
	async fn tool(
		&self,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		self.guard
			.tool_contract(call, contract)
			.await
			.map_err(Into::into)
	}
	async fn human_read(&self, id: Uuid) -> Result<()> {
		self.guard.human_read(id).await.map_err(Into::into)
	}
	async fn tool_call_approval(
		&self,
		run: &Run,
		request: aidash_application::ports::capabilities::approvals::ToolCallRequest,
	) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
		// A Run executing for another Node asks that Node through a human request
		// and never reaches this capability approval (ADR 0075).
		let authority = self
			.guard
			.local_authority()
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.tool_call_approval(&self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn sampling_approval(
		&self,
		run: &Run,
		request: aidash_application::ports::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
		// A Run executing for another Node asks that Node through a human request
		// and never reaches this capability approval (ADR 0075).
		let authority = self
			.guard
			.local_authority()
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.sampling_approval(&self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn connection_mode(
		&self,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.connection_mode(&self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn approval_mode(
		&self,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.approval_mode(&self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn auto_judging(&self, run: &Run) -> Result<bool> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(false);
		};
		authority
			.auto_judging(&self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn answer_deadline(&self, run: &Run) -> Result<Option<i64>> {
		// A Run executing for another Node is covered by nobody's settings here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.answer_deadline(&self.federation.store, run)
			.await
			.map_err(Into::into)
	}
	async fn approval_judgement(
		&self,
		run: &Run,
		approval: Uuid,
	) -> Result<Option<aidash_application::capabilities::approvals::JudgeRequest>> {
		// A Run executing for another Node is covered by nobody's mode here.
		let Some(authority) = self.guard.local_authority() else {
			return Ok(None);
		};
		authority
			.approval_judgement(&self.federation.store, run, approval)
			.await
			.map_err(Into::into)
	}
	async fn settle_judgement(
		&self,
		run: &Run,
		approval: Uuid,
		settlement: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		let authority = self
			.guard
			.local_authority()
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.settle_judgement(&self.federation.store, run, approval, settlement)
			.await
			.map_err(Into::into)
	}
	async fn model_media(&self, request: MediaRequest<'_>) -> Result<Vec<ContentPart>> {
		self.guard
			.model_media(&self.federation.store, request)
			.await
			.map_err(Into::into)
	}
	async fn human_message_media(
		&self,
		messages: &[(i64, Uuid)],
		model: &ModelConfig,
	) -> Result<HumanMediaBatch> {
		self.guard
			.human_message_media(&self.federation.store, messages, model)
			.await
			.map_err(Into::into)
	}
	async fn admit_inference(
		&self,
		token: Uuid,
		request: &ModelRequest,
	) -> Result<Option<Box<dyn InferenceReservation>>> {
		self.guard
			.admit_inference(&self.federation.store, token, request)
			.await
			.map(|value| {
				value.map(|reservation| {
					Box::new(Reservation(reservation)) as Box<dyn InferenceReservation>
				})
			})
			.map_err(Into::into)
	}
	async fn suspend(&self) -> Result<()> {
		let _idle = self.recheck.lock().await;
		self.guard.suspend().await.map_err(Into::into)
	}
	/// Hold the authority boundary only for this check so the provider call
	/// stays suspended, whether or not the Run may still infer.
	async fn recheck_inference(&self) -> Result<()> {
		#[cfg(test)]
		let rechecked = self.rechecked.clone();
		let completion = self.recheck.clone().lock_owned().await;
		let isolated = self.guard.for_inference_recheck().await;
		let federation = self.federation.clone();
		let (result, note) = crate::database::provider_io::isolated_task(
			aidash_application::authorization::refusal_note::scoped(async move {
				// Reverse drop order also applies when Tokio cancels this future.
				let _completion = completion;
				let guard = isolated;
				let authorized = match guard.resume(&federation).await {
					Ok(()) => guard.inference_after_resume().await,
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
				let suspended = guard.suspend().await;
				authorized?;
				suspended.map_err(Into::into)
			}),
		)
		.await;
		if let Some(note) = note {
			aidash_application::authorization::refusal_note::set(note);
		}
		result
	}
	async fn resume(&self) -> Result<()> {
		let _idle = self.recheck.lock().await;
		self.guard.resume(self.federation).await.map_err(Into::into)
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
	fn native_home(&self) -> Home {
		Home::new(self.federation.clone(), self.step_run.clone())
			.with_authority(
				self.authority
					.as_ref()
					.and_then(|authority| authority.guard.local_authority()),
			)
			.with_receiver_authority(
				self.authority
					.as_ref()
					.and_then(|authority| authority.guard.receiver_authority()),
			)
	}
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
		let store = &self.federation.store;
		let scope = &self.run_store.scope;
		let Some(tenant) = scope.tenant_name().map(|name| name.as_str().to_owned()) else {
			return Ok(Vec::new());
		};
		let mut tx = store.pool.begin(scope).await?;
		let lines = crate::apps::workspaces::repositories::scratch::usable_lines(
			store,
			&mut tx,
			&tenant,
			authority.guard.scratch_space_id,
		)
		.await;
		// Only reads happened; the transaction ends without keeping anything.
		tx.rollback().await?;
		Ok(lines?)
	}
	async fn run_start_memory(&self, run: &Run, task: &Task) -> Result<Option<StartMemory>> {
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
			let config: AgentBindings = serde_json::from_value(agent.definition.config.clone())?;
			if config.excludes_document_lookup(&snapshot.agent) {
				return Ok(None);
			}
		}
		let share_intended =
			run.context.share_intended || task_requests_share_intended(&task.requirements);
		// Remote Grant Runs fetch L0 only from their Home's authorized
		// partitions (ADR 0126, 0217, 0218); never read the receiver's Personal.
		if !run.is_local(self.federation.store.deployment.as_str()) {
			let value: Value = self
				.native_home()
				.command(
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
				.memory_start_l0(&self.federation.store, run, task)
				.await
		} else {
			crate::apps::knowledge::services::memory_lookup::l0::start_l0(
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
		run: &Run,
		documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<Value> {
		if !run.is_local(self.federation.store.deployment.as_str()) {
			return self
				.native_home()
				.command(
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
				.memory_hydrate_l0(&self.federation.store, run, documents)
				.await
		} else {
			crate::apps::knowledge::services::memory_lookup::l0::hydrate_l0(
				&self.federation.store,
				run,
				documents,
			)
			.await
		};
		result.map_err(Into::into)
	}

	async fn hydrate_start_memory(
		&self,
		run: &Run,
		sources: &[aidash_domain::memory::Evidence],
	) -> Result<Value> {
		let result = if let Some(authority) = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
		{
			authority
				.memory_hydrate(&self.federation.store, run, sources)
				.await
		} else {
			let mut lease = crate::semantic::service::Lease::within(
				&self.federation.store,
				&self.run_store.scope,
			)
			.await?;
			let result = async {
				if let Some(access) = lease.access()
					&& crate::apps::knowledge::services::memory_lookup::lookup_disabled(
						&mut **access.tx,
						&access.identity.tenant,
						run.context.binding_snapshot.as_deref(),
					)
					.await?
				{
					return Ok(serde_json::json!({"status": "disabled"}));
				}
				crate::semantic::native_memory::run_hydrate(
					&self.federation.store,
					&mut lease,
					run,
					sources,
				)
				.await
			}
			.await;
			lease.finish(result).await
		};
		result.map_err(Into::into)
	}
	async fn memory_deletion_notices(
		&self,
		run: &Run,
	) -> Result<Vec<aidash_domain::memory::DeletionNotice>> {
		if let Some(authority) = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
		{
			return authority
				.memory_deletion_notices(&self.federation.store, run)
				.await
				.map_err(Into::into);
		}
		if !run.is_local(self.federation.store.deployment.as_str()) {
			let notices = self
				.native_home()
				.command(
					"memory_deletion_notices",
					serde_json::json!({"run_id": run.id}),
				)
				.await?;
			let mut lease = crate::semantic::service::Lease::within(
				&self.federation.store,
				&self.run_store.scope,
			)
			.await?;
			let result = crate::apps::knowledge::repositories::deletion_marks::undelivered(
				&mut lease, run.id, notices,
			)
			.await;
			return lease.finish(result).await.map_err(Into::into);
		}
		let mut lease =
			crate::semantic::service::Lease::within(&self.federation.store, &self.run_store.scope)
				.await?;
		let result =
			crate::apps::knowledge::repositories::deletion_marks::notices(&mut lease, run.id).await;
		lease.finish(result).await.map_err(Into::into)
	}
	fn context_source_plan(&self, run: &Run) -> Result<Vec<PlannedContextSource>> {
		self.native_context_source_plan(run)
	}
	async fn context_source(
		&self,
		run: &Run,
		source: &ContextSourceHandle,
		worker: Uuid,
		frame: ContextSourceFrame<'_>,
	) -> SemanticContextRead {
		self.collect_context_source(run, source, worker, frame)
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
		Box::new(NativeHome(self.native_home()))
	}
	fn agent(&self, entry: &Entry) -> Result<ExecutionAgent> {
		let _ = entry;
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
			model: config.required_model()?.clone(),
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
			prompt_cache: config.prompt_cache.unwrap_or_default(),
		})
	}
	fn tool_slots(&self) -> Option<&ToolSlots> {
		Some(&self.federation.store.tool_slots)
	}
	fn tool_call<'a>(
		&self,
		call: futures_util::future::BoxFuture<'a, ()>,
	) -> futures_util::future::BoxFuture<'a, ()> {
		Box::pin(crate::database::held::flow(call))
	}
	async fn collect_deliverable(
		&self,
		run: &Run,
		completion: &mut aidash_domain::deliverable::Completion,
		attachments: &[String],
	) -> Result<()> {
		use aidash_application::deliverables::DeliverablePort;
		self.federation.store.stdio_sessions.close(run.id).await;
		completion.deliverable.outside_versions = self
			.federation
			.store
			.outside_versions(&self.run_store.scope, run.task_id)
			.await?;
		if run.is_local(self.federation.store.deployment.as_str()) {
			let tenant = self
				.run_store
				.scope
				.tenant_name()
				.ok_or(aidash_application::Error::Forbidden)?;
			completion.deliverable.drive_versions = super::deliverables::DriveVersions {
				store: &self.federation.store,
				tenant: tenant.as_str(),
			}
			.published_versions(run.task_id)
			.await?;
		}
		if !attachments.is_empty() {
			let home = self.native_home();
			let authority = home
				.tool_authority()
				.ok_or(aidash_application::Error::Forbidden)?;
			completion.attachments = authority
				.completion_attachments(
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
		run: &Run,
		goal: Option<&str>,
		attachments: &[String],
	) -> Result<aidash_domain::goal::evidence::Evidence> {
		super::goal_evidence::collect(
			&self.federation.store,
			&self.run_store.scope,
			self.authority
				.as_ref()
				.map(|authority| authority.guard.authority()),
			run,
			goal,
			attachments,
		)
		.await
	}
	async fn goal_judge_model(&self, run: &Run) -> Result<Option<Entry>> {
		use crate::apps::identity::repositories::goal_judge;
		let scope = self.federation.store.run_tenancy(run.id).await?;
		let Some(tenant) = scope.tenant_name() else {
			return Ok(None);
		};
		let mut tx = self.federation.store.pool.begin(&scope).await?;
		let result = match goal_judge::read(&mut *tx, tenant.as_str()).await? {
			Some(reference) => goal_judge::registered(&mut *tx, &reference).await?,
			None => None,
		};
		tx.commit().await?;
		Ok(result)
	}
	async fn delivery_credential(&self, model: &ModelConfig) -> Option<(Uuid, i64)> {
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
	async fn poll_operation(&self, run: &Run, operation: &str, input: Value) -> Result<Value> {
		if run.id != self.step_run.id
			|| !matches!(
				operation,
				"shell_poll"
					| "python_poll" | "document_poll"
					| aidash_domain::external_agent::POLL
			) {
			return Err(aidash_application::Error::Forbidden);
		}
		let home = self.native_home();
		let authority = home
			.authority
			.as_ref()
			.ok_or(aidash_application::Error::Forbidden)?;
		if operation == aidash_domain::external_agent::POLL {
			return authority
				.external_agent(&self.federation.store, run, operation, input, "")
				.await
				.map_err(Into::into);
		}
		authority
			.core_tool(&self.federation.store, run, operation, input, "", false)
			.await
			.map_err(Into::into)
	}
	async fn deliverable_correction(&self, run: &Run, task: &Task) -> Result<Option<Value>> {
		if task.id != run.task_id || run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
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
			.ok_or(aidash_application::Error::Forbidden)?;
		Ok(Some(
			authority
				.deliverable_correction(self.federation, run, &request)
				.await?,
		))
	}

	async fn external_agent_findings_input(
		&self,
		run: &Run,
		target: deliverable::ExternalAgentFindingsRequest,
	) -> Result<Option<ExternalAgentFindingsInput>> {
		let Some(authority) = self
			.authority
			.as_ref()
			.filter(|_| run.id == self.step_run.id)
		else {
			return Err(aidash_application::Error::Forbidden);
		};
		if target.run_id != run.id {
			let local = authority
				.guard
				.local_authority()
				.ok_or(aidash_application::Error::Forbidden)?;
			return Ok(Some(
				local.external_agent_findings(run, target, None).await?,
			));
		}
		let tenant = authority.guard.tenant().await;
		let mut tx = self
			.federation
			.store
			.pool
			.begin(&self.run_store.scope)
			.await?;
		let report =
			match super::external_agent_history::get(&mut tx, &tenant, run.id, target.exchange_id)
				.await
			{
				Ok(report) => report,
				Err(crate::Error::NotFound(_)) => return Ok(None),
				Err(error) => return Err(error.into()),
			};
		tx.commit().await?;
		Ok(Some(super::external_agent_history::findings_input(report)))
	}
	async fn save_external_agent_findings(
		&self,
		run: &Run,
		target: deliverable::ExternalAgentFindingsRequest,
		findings: aidash_application::external_agent::findings::Findings,
	) -> Result<aidash_application::external_agent::findings::Findings> {
		let Some(authority) = self
			.authority
			.as_ref()
			.filter(|_| run.id == self.step_run.id)
		else {
			return Err(aidash_application::Error::Forbidden);
		};
		if target.run_id != run.id {
			let local = authority
				.guard
				.local_authority()
				.ok_or(aidash_application::Error::Forbidden)?;
			return local
				.external_agent_findings(run, target, Some(findings))
				.await?
				.saved
				.ok_or_else(|| {
					aidash_application::Error::Conflict(
						"External Agent findings were not saved".into(),
					)
				});
		}
		let tenant = authority.guard.tenant().await;
		let mut tx = self
			.federation
			.store
			.pool
			.begin(&self.run_store.scope)
			.await?;
		crate::apps::execution::models::HumanRequest::require_active_run(tx.as_mut(), run.id)
			.await?;
		let saved = super::external_agent_history::save_findings(
			&mut tx,
			&tenant,
			run.id,
			target.exchange_id,
			findings,
		)
		.await?;
		tx.commit().await?;
		Ok(saved)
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
		run: &Run,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		let snapshot = run.context.binding_snapshot.as_deref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		aidash_application::plugin_tools::pin_for_run(
			&super::mcp_connections::Sessions {
				home: self.native_home(),
				store: self.federation.store.clone(),
				run: run.clone(),
				scope: self.run_store.scope.clone(),
				stdio: self.stdio_sessions(run),
			},
			run.id,
			snapshot,
		)
		.await
		.map(Some)
	}
	async fn reconnect_plugin_tools(
		&self,
		run: &Run,
		resource: &str,
	) -> Result<Option<aidash_domain::agent_plugin::PluginTools>> {
		let Some(pinned) = &run.context.plugin_tools else {
			return Ok(None);
		};
		let snapshot = run.context.binding_snapshot.as_deref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		aidash_application::plugin_tools::reconnect_for_run(
			&super::mcp_connections::Sessions {
				home: self.native_home(),
				store: self.federation.store.clone(),
				run: run.clone(),
				scope: self.run_store.scope.clone(),
				// Reconnecting re-lists only remote servers.
				stdio: None,
			},
			run.id,
			snapshot,
			pinned,
			resource,
		)
		.await
		.map(Some)
	}
	async fn close_plugin_sessions(&self, run: Uuid) {
		use aidash_application::ports::tools::PluginSessions;
		// The Run's Agent Browser ends with it and its state is saved for the person (ADR 0164).
		// It closes first: closing stdio sessions stops every Runner MCP session of the Run,
		// the browser's supervisor included, and its state could no longer be exported.
		self.federation.store.browser_sessions.close(run).await;
		self.federation.store.plugin_sessions.close(run).await;
		self.federation.store.stdio_sessions.close(run).await;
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

	async fn recheck_source_observation(&self, run: &Run, content: &Value) -> Result<()> {
		if let Some(authority) = &self.authority {
			authority
				.guard
				.recheck_source_observation(&self.federation.store, content)
				.await?;
			if let Some(observed) = content.get("deliverable_correction") {
				let request = aidash_domain::deliverable::Correction::from_requirements(
					&content["task"]["requirements"],
				)?
				.ok_or(aidash_application::Error::Forbidden)?;
				let local = authority
					.guard
					.local_authority()
					.ok_or(aidash_application::Error::Forbidden)?;
				local
					.recheck_deliverable_correction(run, &request, observed)
					.await?;
			}
		} else if let Some(semantic) = content.get("semantic_memory").filter(|v| !v.is_null()) {
			let mut lease = crate::semantic::service::Lease::within(
				&self.federation.store,
				&self.run_store.scope,
			)
			.await?;
			let result = crate::semantic::services::memory_context::recheck(
				&self.federation.store,
				&mut lease,
				run,
				semantic,
			)
			.await;
			lease.finish(result).await?;
		}
		let _ = run;
		Ok(())
	}

	async fn direct_skills(&self, run: &Run) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		match self
			.authority
			.as_ref()
			.map(|authority| authority.guard.authority())
		{
			Some(authority) => authority
				.direct_skills(&self.federation.store, run)
				.await
				.map_err(Into::into),
			None => Ok(vec![]),
		}
	}
	async fn direct_skill_body(
		&self,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		self.authority
			.as_ref()
			.map(|authority| authority.guard.authority())
			.ok_or_else(|| aidash_application::Error::NotFound("skill unavailable".into()))?
			.direct_skill_body(&self.federation.store, run, skill_id, digest)
			.await
			.map_err(Into::into)
	}
	async fn source_revision(
		&self,
		source: &ContextSourceHandle,
		run: &Run,
	) -> Result<Option<i64>> {
		if !matches!(
			self.planned_context_slot(run, source)?,
			sources::Slot::Skills
		) {
			return Ok(None);
		}
		super::skills::revision(&self.federation.store, run.id).await
	}
	async fn source_retrieval_key(
		&self,
		run: &Run,
		bindings: &str,
		frame: ContextSourceFrame<'_>,
	) -> Result<aidash_domain::context::sources::RetrievalKey> {
		aidash_application::execution::semantic_context::retrieval_key(
			run,
			bindings,
			frame,
			self.retrieval_scope(run).await?,
		)
	}
	async fn retrieval_scope(
		&self,
		run: &Run,
	) -> Result<aidash_domain::context::sources::RetrievalScope> {
		if let Some(authority) = &self.authority {
			return authority
				.guard
				.retrieval_scope(&self.federation.store)
				.await
				.map_err(Into::into);
		}
		// Operator Runs carry no subject policy snapshot; their Tenant is the
		// one whose provider cache this Run already shares.
		let tenant = self.cache_scope(run).await?.tenant;
		let revisions = crate::semantic::services::memory_context::source_revisions(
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
	async fn cache_scope(&self, run: &Run) -> Result<aidash_domain::projection::CacheScope> {
		// The executing node's local Tenant: the worker's Access for scoped and
		// remote Runs (the receiver's mapped Tenant), otherwise the Tenant that
		// owns the local thread.
		let tenant = match &self.authority {
			Some(authority) => authority.guard.tenant().await,
			None => self.federation.store.thread_tenant(run.thread_id).await?,
		};
		self.federation
			.store
			.native_cache_scope(run.context.cache_pin, tenant)
	}

	async fn run_message_limit(&self, run: &Run) -> Result<usize> {
		self.federation
			.run_message_limit(run)
			.await
			.map_err(Into::into)
	}
	async fn url_intents(
		&self,
		run: &Run,
	) -> Result<Vec<aidash_domain::research::intent::UrlIntent>> {
		self.federation
			.store
			.url_intents(&self.run_store.scope, run.id)
			.await
			.map_err(Into::into)
	}
	async fn deliver_run_messages(&self, run: &Run) -> Result<()> {
		self.federation
			.deliver_run_messages(run)
			.await
			.map_err(Into::into)
	}
	async fn reconcile_run_messages(&self, run: &Run) -> Result<()> {
		self.federation
			.reconcile_run_messages(run)
			.await
			.map_err(Into::into)
	}
	async fn require_terminal_safe_delivery(&self, run: &Run) -> Result<()> {
		self.federation
			.require_terminal_safe_delivery(run)
			.await
			.map_err(Into::into)
	}
	async fn transition_terminal_run_messages(&self, run: &Run, status: TaskStatus) -> Result<()> {
		self.federation
			.transition_terminal_run_messages(run, status)
			.await
			.map(|_| ())
			.map_err(Into::into)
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
	async fn summary_dependencies_current(
		&self,
		run: &Run,
		dependencies: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool> {
		if dependencies.message_ids.is_empty() {
			return Ok(true);
		}
		if let Some(authority) = &self.authority {
			if run.id != self.step_run.id {
				return Err(aidash_application::Error::Forbidden);
			}
			return authority
				.guard
				.messages_readable(&dependencies.message_ids)
				.await
				.map_err(Into::into);
		}
		// Trusted local execution has no worker policy: a dependency is current
		// while the message still exists in the Run's Thread.
		for id in &dependencies.message_ids {
			match self
				.federation
				.store
				.thread_record(&self.run_store.scope, run.thread_id, "message", *id)
				.await
			{
				Ok(_) => {}
				Err(
					crate::Error::NotFound(_)
					| crate::Error::Forbidden
					| crate::Error::ForbiddenBecause(_),
				) => return Ok(false),
				Err(error) => return Err(error.into()),
			}
		}
		Ok(true)
	}
	async fn external_agent_seat_attempt_context(
		&self,
		run: &Run,
		task: &Task,
	) -> Result<ExternalAgentSeatAttemptContext> {
		if run.id != self.step_run.id || task.id != run.task_id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.external_agent_seat_attempt_context(run, task)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_work(
		&self,
		run: &Run,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatWork> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.external_agent_seat_work(run)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_return(
		&self,
		run: &Run,
		answer: aidash_application::ports::execution::ExternalAgentSeatReturn,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatReturned> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.external_agent_seat_return(self.federation, run, answer)
			.await
			.map_err(Into::into)
	}
	async fn submit_external_agent_seat_job(
		&self,
		run: &Run,
		request: ExternalAgentSeatJobRequest,
	) -> Result<ExternalAgentSeatJobStatus> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.submit_external_agent_seat_job(&self.federation.store, run, request)
			.await
			.map_err(Into::into)
	}
	async fn poll_external_agent_seat_job(
		&self,
		run: &Run,
		operation_id: Uuid,
	) -> Result<ExternalAgentSeatJobStatus> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.poll_external_agent_seat_job(run, operation_id)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_hold(
		&self,
		run: &Run,
		hold_id: uuid::Uuid,
		hold_generation: u64,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldState> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.external_agent_seat_hold(run, hold_id, hold_generation)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_seat_reconciled(&self, run: &Run, request_id: Uuid) -> Result<bool> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.external_agent_seat_reconciled(&self.federation.store, run, request_id)
			.await
			.map_err(Into::into)
	}
	async fn handle_external_agent_seat_signal(
		&self,
		run: &Run,
		operation_id: Uuid,
		signal: &aidash_domain::external_agent::ExternalAgentSignal,
		needs_reconciliation: bool,
	) -> Result<ExternalAgentSeatHoldOutcome> {
		if run.id != self.step_run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let authority = self
			.authority
			.as_ref()
			.and_then(|authority| authority.guard.local_authority())
			.ok_or(aidash_application::Error::Forbidden)?;
		authority
			.handle_external_agent_seat_signal(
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
	async fn tools(&self, run: &Run) -> Result<Tools> {
		let providers = Arc::new(super::bindings::Providers {
			federation: self.federation.clone(),
			home: self.native_home(),
			scope: self.run_store.scope.clone(),
		});
		let Some(authority) = &self.authority else {
			return Err(aidash_application::Error::Forbidden);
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
		.tools(run)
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
		let handed = super::context_journal::handed_to_run(
			&self.federation.store,
			&self.run_store.scope,
			run,
		)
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
			.subnode_tool_filter(&mut tools)
			.await?
		{
			for name in &coordination {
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
				tools.insert((*name).to_owned(), providers.coordination_tool(run, name)?);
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
		if !run.is_local(self.federation.store.deployment.as_str()) {
			use aidash_application::ports::authorization::peer::PeerAdmissionRecords;
			if let Some(record) = crate::bootstrap::peer_admission_records(&self.federation.store)
				.record(run.id)
				.await?
			{
				let desc: aidash_domain::federation::execution::Description =
					serde_json::from_value(record.description.clone())?;
				if record.matches_run(&run.metadata(), &desc)
					&& desc
						.node_handoff
						.is_some_and(|route| !route.delivery_refs.is_empty())
				{
					for name in ["queue_delivery_read", "queue_delivery_decide"] {
						if tools.contains_key(name) {
							return Err(aidash_application::Error::Conflict(format!(
								"Delivery tool alias is already bound: {name}"
							)));
						}
						tools.insert(name.to_owned(), providers.coordination_tool(run, name)?);
					}
				}
			}
		}
		// Last, so the coordination and journal tools added above are filtered too.
		self.authority
			.as_ref()
			.expect("checked above")
			.guard
			.remote_tool_filter(&mut tools)
			.await?;
		Ok(tools)
	}
}

impl Environment<'_> {
	async fn documents(&self, _entry: &Entry) -> Result<Value> {
		let snapshot = self
			.step_run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| {
				aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
			})?;
		let tenant = self.federation.store.run_tenant(self.step_run.id).await?;
		self.federation
			.registry
			.automatic_documents(&tenant, snapshot)
			.await
			.map_err(Into::into)
	}
	async fn skill_context(&self, run: &Run) -> Result<String> {
		let settings =
			AgentConfig::automatic_context(run.context.binding_snapshot.as_ref().ok_or_else(
				|| aidash_application::Error::Invalid("Run has no Binding snapshot".into()),
			)?)?;
		// Support-tool availability does not opt in to mounted Skill Sources.
		if !settings.core_capabilities.skills
			|| settings.skill_attachments.is_empty() && settings.skill_roots.is_empty()
		{
			return Ok(String::new());
		}
		if let Some(authority) = self
			.authority
			.as_ref()
			.map(|authority| authority.guard.authority())
		{
			authority
				.skill_context(&self.federation.store, run)
				.await
				.map_err(Into::into)
		} else {
			Ok(String::new())
		}
	}
	// Keep the native retrieval boundary's admission, query, and budget inputs explicit.
	#[allow(clippy::too_many_arguments)]
	async fn semantic_context(
		&self,
		run: &Run,
		task: &Task,
		inputs: &[(InputRead, String)],
		budget: usize,
		entry: &Entry,
		key: Option<&aidash_domain::context::sources::RetrievalKey>,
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
						&self.federation.store,
						task,
						inputs,
						budget,
						key,
						degrade_on_outage,
					)
					.await;
				thread_retrieved = read.thread_retrieved;
				return read.result;
			}
			let _ = entry;
			let agent = settings;
			let mut lease = crate::semantic::service::Lease::within(
				&self.federation.store,
				&self.run_store.scope,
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
				&mut lease,
				run,
				&query,
				crate::semantic::services::memory_context::thread_budget(budget)?,
				&agent,
				degrade,
			)
			.await;
			let result = async {
				let semantic = match semantic? {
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
				thread_retrieved = semantic.as_ref().is_some_and(|value| {
					aidash_domain::semantic::degraded::degraded(value).is_none()
				});
				let reserved =
					serde_json::to_vec(&serde_json::json!({"thread":semantic,"memory":null}))?
						.len();
				let memory = crate::semantic::services::memory_context::retrieve(
					&self.federation.store,
					&mut lease,
					run,
					task,
					inputs,
					budget.saturating_sub(reserved),
					&agent,
					key,
				)
				.await?;
				crate::semantic::services::memory_context::complete(
					&mut lease, run, semantic, memory, budget,
				)
				.await
			}
			.await;
			lease.finish(result).await.map_err(Into::into)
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
