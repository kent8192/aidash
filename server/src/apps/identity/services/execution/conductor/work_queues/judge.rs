use super::super::{Access, Error, Federation, Result, Saved, teams};
use super::{
	ItemExecution, ItemParticipantStatus, ItemPhase, PendingItemNotice,
	complete_item_participants_in_tx, deliver_pending_item_work, dispatch_queue_batch,
	fail_item_in_tx, persist_state_in_tx, retry_participant_in_item,
	terminate_item_participants_in_tx,
};
use crate::{
	apps::{
		execution::{models::subnode_journal::batch, repositories::model_calls},
		identity::repositories::{budgets, goal_judge},
		workspaces::repositories::goals,
	},
	database::native,
	store::Publication,
};
use aidash_application::{ports::execution::completion::GOAL_JUDGE_PROMPT, tenancy::TenancyScope};
use aidash_domain::{
	Run, TaskStatus,
	deliverable::Completion,
	goal::{Judgment, Verdict, VerdictRecord},
	model::ModelConfig,
	model_call::Purpose,
	provider::{InputFormat, ModelContext, ModelRequest},
	registry::AgentConfig,
	topology::Topology,
};
use chrono::Utc;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

const MAX_JUDGE_NOT_YET: u32 = 3;
const MAX_SETTLE_PASSES: usize = 32;

struct JudgeCandidate {
	queue_name: String,
	item_id: String,
	item_task_id: Uuid,
	attempt: u32,
	judge_round: u32,
	goal: Option<String>,
	judge_run_id: Uuid,
	creator_run_id: Uuid,
	summary: String,
	participants_summary: Vec<Value>,
}

struct PreparedJudgeCall {
	tenant: String,
	scope: TenancyScope,
	run_id: Uuid,
	config: ModelConfig,
	request: ModelRequest,
	timeout: std::time::Duration,
	receipt: model_calls::Attempt,
	attribution: Option<crate::generation::budget::Attribution>,
}

/// Drive ready Work Queue items through cross-queue forwarding, retries, cancellation cleanup,
/// internal message delivery, Item Goal Judgment, Fold, and downstream release.
///
/// DB/Card locks are never held across Goal Judge provider I/O.
pub(crate) async fn settle_ready_items(
	f: &Federation,
	scope: &TenancyScope,
	root_thread_id: Uuid,
	nonblocking_lock: bool,
) -> Result<()> {
	let Some(creator_run_id) = active_subnode_creator(f, scope, root_thread_id).await? else {
		return Ok(());
	};

	for _pass in 0..MAX_SETTLE_PASSES {
		let candidate =
			advance_under_lock(f, scope, root_thread_id, creator_run_id, nonblocking_lock).await?;
		let Some(candidate) = candidate else {
			return Ok(());
		};

		let judgment = match &candidate.goal {
			None => Judgment {
				verdict: Verdict::Met,
				reason: "No acceptance criteria declared; item work completed cleanly.".into(),
			},
			Some(goal) => run_item_goal_judge(f, scope, &candidate, goal).await?,
		};

		apply_judgment_and_dispatch(
			f,
			scope,
			root_thread_id,
			creator_run_id,
			&candidate,
			judgment,
			nonblocking_lock,
		)
		.await?;
	}
	Ok(())
}

async fn active_subnode_creator(
	f: &Federation,
	scope: &TenancyScope,
	root_thread_id: Uuid,
) -> Result<Option<Uuid>> {
	let mut tx = f.store.pool.begin(scope).await?;
	let subnode = super::super::journal::read(&mut *tx, root_thread_id)
		.await?
		.and_then(|s| s.subnode);
	let creator = match subnode {
		Some(subnode) => {
			native::query_scalar(
				&Query::select()
					.column(Alias::new("creator_run_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode.0)))
					.and_where(Expr::col("state").eq("active"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
		}
		None => None,
	};
	tx.commit().await?;
	Ok(creator)
}

async fn lock_and_load_state(
	access: &mut Access,
	root_thread_id: Uuid,
	_nonblocking_lock: bool,
) -> Result<Option<Saved>> {
	if !teams::root_is_open(access, root_thread_id).await? {
		return Ok(None);
	}
	super::super::saved(access, root_thread_id).await
}

async fn advance_under_lock(
	f: &Federation,
	scope: &TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	nonblocking_lock: bool,
) -> Result<Option<JudgeCandidate>> {
	batch::retry!(async {
		let creator_run = match f.store.run(scope, creator_run_id).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => return Ok(None),
			Err(err) => return Err(err),
		};
		let Some(mut access) = crate::authorization::execution::access_for_run(
			&f.store,
			&creator_run.metadata(),
			true,
		)
		.await?
		else {
			return Ok(None);
		};

		let mut chosen: Option<JudgeCandidate> = None;
		let result: Result<()> = async {
			batch::begin(&mut **access.tx).await?;
			let Some(mut state) =
				lock_and_load_state(&mut access, root_thread_id, nonblocking_lock).await?
			else {
				return Ok(());
			};
			if state.runtime.stopped.is_some() {
				return Ok(());
			}

			// 1. Check runtime cross-boundary wait cycles and abort affected items cleanly.
			let mut changed = false;
			let cycles = super::deadlock::detect_runtime_cycles(&state);
			for (path, items) in cycles {
				let reason = format!("Runtime deadlock detected across Work Queue items: {path}");
				for (queue_name, item_id) in items {
					let active = state
						.runtime
						.queues
						.get(&queue_name)
						.and_then(|q| q.executions.get(&item_id))
						.is_some_and(|e| !e.phase.is_terminal());
					if !active {
						continue;
					}
					fail_item_in_tx(
						&f.store,
						access.tx.native_mut(),
						&mut state,
						root_thread_id,
						&queue_name,
						&item_id,
						&reason,
						false,
					)
					.await?;
					changed = true;
				}
			}

			// 2. Retry any transient Participant failures, deliver pending internal messages,
			//    and promote settled items to ReadyForCrossQueue / ReadyToJudge.
			if process_item_transitions(&mut access, f, &mut state, &creator_run, root_thread_id)
				.await?
			{
				changed = true;
			}

			// 3. Process corrective Back Pass / early cross-queue handoffs before dispatching
			//    so newly enqueued cross-queue items and freed slots start immediately.
			if process_cross_queue_handoffs(&mut access, f, &mut state, &creator_run).await? {
				changed = true;
			}

			// 4. Dispatch any Pending queue items freed by completions or cross-queue enqueues.
			let pending_queues: Vec<String> = state
				.runtime
				.queues
				.iter()
				.filter(|(_, q)| q.state.runnable_count() > 0)
				.map(|(name, _)| name.clone())
				.collect();
			for queue_name in pending_queues {
				let key = format!("wq-next:{}:{queue_name}", creator_run.id);
				if !dispatch_queue_batch(
					&mut access,
					f,
					&mut state,
					&creator_run,
					&queue_name,
					&key,
				)
				.await?
				.is_empty()
				{
					changed = true;
				}
			}

			if changed {
				persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
			}

			// 5. Find next `ReadyToJudge` item (no Goal -> settle immediately inside next iteration, or return for judge).
			chosen = next_judge_candidate(access.tx.native_mut(), &state, creator_run.id).await?;
			Ok(())
		}
		.await;

		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await?;
		Ok(chosen)
	})
	.await
}

fn select_transition_targets(state: &Saved) -> Vec<(String, String)> {
	state
		.runtime
		.queues
		.iter()
		.flat_map(|(q, rt)| {
			rt.executions
				.iter()
				.filter(|(_, exec)| {
					!exec.phase.is_terminal() && exec.phase != ItemPhase::AwaitingFold
				})
				.map(move |(id, _)| (q.clone(), id.clone()))
		})
		.collect()
}

async fn process_item_transitions(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	_root_thread_id: Uuid,
) -> Result<bool> {
	let mut changed = false;
	let targets = select_transition_targets(state);

	for (queue_name, item_id) in targets {
		let phase = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.map(|e| e.phase);
		if phase == Some(ItemPhase::Running) {
			// Retry any transient-failed Participant within this item without dropping sibling work.
			let retry_names: Vec<String> = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.executions.get(&item_id))
				.map(|e| {
					e.participants
						.iter()
						.filter(|(_, p)| p.status == ItemParticipantStatus::RetryPending)
						.map(|(n, _)| n.clone())
						.collect()
				})
				.unwrap_or_default();
			for participant_name in retry_names {
				retry_participant_in_item(
					access,
					f,
					state,
					creator_run,
					&queue_name,
					&item_id,
					&participant_name,
				)
				.await?;
				changed = true;
			}

			// Wake / start any Participants holding newly delivered internal messages in `exec.work`.
			if deliver_pending_item_work(access, f, state, creator_run, &queue_name, &item_id)
				.await?
			{
				changed = true;
			}

			// Check if item became ready to judge or ready for cross-queue handoff.
			let ready_check = state
				.runtime
				.queues
				.get_mut(&queue_name)
				.and_then(|q| q.executions.get_mut(&item_id))
				.map(|exec| {
					if exec.phase == ItemPhase::Running
						&& exec.work.is_empty()
						&& exec.open_requests.is_empty()
						&& !exec.participants.values().any(|p| {
							matches!(
								p.status,
								ItemParticipantStatus::Working
									| ItemParticipantStatus::RetryPending
							)
						}) {
						if exec.pending_cross_queue.is_some() {
							exec.phase = ItemPhase::ReadyForCrossQueue;
						} else {
							exec.phase = ItemPhase::ReadyToJudge;
						}
						true
					} else {
						false
					}
				})
				.unwrap_or(false);
			if ready_check {
				changed = true;
			}
		}
	}
	Ok(changed)
}

/// Extract `(id, revision)` pairs for terminal (`FAILED`/`CANCELLED`) descendants in bottom-up
/// order so nested child Tasks are abandoned before their parents.
fn terminal_children_to_abandon(levels: Vec<Vec<(Uuid, String, i64)>>) -> Vec<(Uuid, i64)> {
	levels
		.into_iter()
		.rev()
		.flat_map(|level| {
			level.into_iter().filter_map(|(id, status, revision)| {
				matches!(status.as_str(), "FAILED" | "CANCELLED").then_some((id, revision))
			})
		})
		.collect()
}

/// Abandon any terminal (`FAILED`/`CANCELLED`) descendant Tasks under `item_task_id` bottom-up so
/// `store.complete_in` can fold and finish after participant retries, remote Node failures, or
/// `Verdict::Impossible`.
async fn abandon_terminal_children_in_tx(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	item_task_id: Uuid,
	actor: &str,
	reason: &str,
) -> Result<()> {
	let mut frontier = vec![item_task_id];
	let mut visited = BTreeSet::from([item_task_id]);
	let mut levels = Vec::new();
	while !frontier.is_empty() {
		let rows: Vec<(Uuid, String, i64)> = native::query_as(
			&Query::select()
				.columns(["id", "status", "revision"].map(Alias::new))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("parent_id").is_in(frontier.iter().copied().map(Expr::value)))
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "status", "revision"])
		.fetch_all(&mut **tx)
		.await?;
		let mut next_frontier = Vec::new();
		let mut level = Vec::new();
		for row in rows {
			if visited.insert(row.0) {
				next_frontier.push(row.0);
				level.push(row);
			}
		}
		if !level.is_empty() {
			levels.push(level);
		}
		frontier = next_frontier;
	}
	for (child_id, revision) in terminal_children_to_abandon(levels) {
		store
			.abandon_task_in(tx, child_id, revision, reason, actor)
			.await?;
	}
	Ok(())
}

async fn process_cross_queue_handoffs(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
) -> Result<bool> {
	let ready: Vec<(String, String)> = state
		.runtime
		.queues
		.iter()
		.flat_map(|(q, rt)| {
			rt.executions
				.iter()
				.filter(|(_, exec)| exec.phase == ItemPhase::ReadyForCrossQueue)
				.map(move |(id, _)| (q.clone(), id.clone()))
		})
		.collect();
	if ready.is_empty() {
		return Ok(false);
	}

	let mut any_done = false;
	for (queue_name, item_id) in ready {
		let Some(item_task_id) = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.state.items.get(&item_id))
			.and_then(|r| r.child_task_id)
		else {
			continue;
		};
		let has_pending_cross = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.is_some_and(|exec| exec.pending_cross_queue.is_some());
		if !has_pending_cross {
			continue;
		}
		let task = goals::task(&mut **access.tx, item_task_id, false).await?;
		if task.status.is_terminal() {
			continue;
		}
		let owner = task
			.owner
			.clone()
			.unwrap_or_else(|| creator_run.executor_subject(f.config.deployment.as_str()));
		abandon_terminal_children_in_tx(
			&f.store,
			access.tx.native_mut(),
			item_task_id,
			&owner,
			"Abandoning terminal child task before cross-queue Work Queue handoff.",
		)
		.await?;
		// No terminal judgment or completion is valid until corrected
		// work returns. Keep the Item Task, its Goal and its bound parent work.
		let runtime = state
			.runtime
			.queues
			.get_mut(&queue_name)
			.ok_or(Error::Forbidden)?;
		let exec = runtime
			.executions
			.get_mut(&item_id)
			.ok_or(Error::Forbidden)?;
		let cross = exec.pending_cross_queue.take().ok_or(Error::Forbidden)?;
		let source = cross
			.source_member
			.as_ref()
			.and_then(|id| exec.participants.get(id))
			.map(|p| p.task)
			.unwrap_or(item_task_id);
		exec.phase = ItemPhase::WaitingForCorrection;
		let rec = runtime
			.state
			.items
			.get_mut(&item_id)
			.ok_or(Error::Forbidden)?;
		rec.status = super::QueueItemStatus::Pending;
		rec.awaiting_correction = true;
		let notices = cross
			.entries
			.iter()
			.map(|entry| super::Notice {
				recipient: Some(entry.clone()),
				messages: vec![cross.summary.clone()],
			})
			.collect::<Vec<_>>();
		let targets = super::enqueue_pass_notices(
			state,
			&notices,
			source,
			Some(&cross.work),
			Some(super::ItemSourceLink {
				from_queue: Some(queue_name),
				from_item_id: Some(item_id),
				member: cross.source_member,
				is_back: true,
			}),
		)?;
		if targets.is_empty() {
			return Err(Error::Conflict(
				"The correction has no active queue entry.".into(),
			));
		}
		any_done = true;
	}
	Ok(any_done)
}

async fn next_judge_candidate(
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	creator_run_id: Uuid,
) -> Result<Option<JudgeCandidate>> {
	for (queue_name, queue_rt) in &state.runtime.queues {
		for (item_id, exec) in &queue_rt.executions {
			if exec.phase != ItemPhase::ReadyToJudge {
				continue;
			}
			let Some(rec) = queue_rt.state.items.get(item_id) else {
				continue;
			};
			if rec.status.is_terminal() {
				continue;
			}
			let Some(item_task_id) = rec.child_task_id else {
				continue;
			};
			let item_task = goals::task(&mut **tx, item_task_id, false).await?;
			if item_task.status.is_terminal() {
				continue;
			}
			let judge_run_id = exec
				.participants
				.values()
				.filter_map(|p| p.run)
				.next_back()
				.unwrap_or(creator_run_id);
			let summary = collect_item_summary(tx, exec, &item_id).await?;
			let participants_summary = exec
				.participants
				.values()
				.map(|p| {
					json!({
						"id": p.name,
						"task_id": p.task,
						"status": p.status.as_str(),
						"attempts": p.attempts,
					})
				})
				.collect();
			return Ok(Some(JudgeCandidate {
				queue_name: queue_name.clone(),
				item_id: item_id.clone(),
				item_task_id,
				attempt: rec.attempts.max(1),
				judge_round: exec.judge_not_yet_attempts,
				goal: item_task.goal,
				judge_run_id,
				creator_run_id,
				summary,
				participants_summary,
			}));
		}
	}
	Ok(None)
}

async fn collect_item_summary(
	_tx: &mut crate::database::native::Transaction,
	exec: &ItemExecution,
	item_id: &str,
) -> Result<String> {
	let mut sections = vec![format!("Item ID: {item_id}")];
	for (name, participant) in &exec.participants {
		if let Some(note) = exec.participant_outputs.get(name) {
			sections.push(format!(
				"[{name} (task {}, {})]: {note}",
				participant.task,
				participant.status.as_str()
			));
		}
	}
	for event in &exec.history {
		if let Some(reason) = &event.reason
			&& matches!(
				event.operation.as_str(),
				"pass" | "work_return" | "host_return"
			) {
			sections.push(format!(
				"[{} {:?}]: {}",
				event.operation, event.from, reason
			));
		}
	}
	Ok(sections.join("\n\n"))
}

async fn run_item_goal_judge(
	f: &Federation,
	scope: &TenancyScope,
	candidate: &JudgeCandidate,
	goal: &str,
) -> Result<Judgment> {
	for index in 0_u8..2 {
		let prepared = prepare_judge_call(f, scope, candidate, goal, index).await?;
		let provider = crate::bootstrap::admitted_model_provider(
			&f.store,
			prepared.config.clone(),
			Some(prepared.run_id),
			prepared.tenant.clone(),
			None,
		)?;
		let response = tokio::time::timeout(
			prepared.timeout,
			provider.infer(prepared.request, &aidash_application::ports::NoProgress),
		)
		.await
		.map_err(|_| aidash_application::Error::SemanticUnavailable)
		.and_then(|r| r.and_then(aidash_application::model_calls::require_parsed_arguments));

		let observed = match &response {
			Ok(r) => Some(r),
			Err(e) => e.terminal_usage(),
		};
		let parsed = response
			.as_ref()
			.ok()
			.filter(|answer| answer.tool_calls.is_empty())
			.and_then(|answer| Judgment::parse(&answer.text).ok());

		f.store
			.control_pool
			.atomic(&prepared.scope, async |tx| {
				if model_calls::finish_auxiliary(tx, &prepared.receipt, &response).await? {
					budgets::record_spend(
						tx,
						prepared.run_id,
						observed
							.as_ref()
							.and_then(|r| r.reported.cost.map(|c| c.nanocredits)),
						Utc::now(),
					)
					.await?;
				}
				Ok(())
			})
			.await?;

		if let (Some(attribution), Some(usage)) = (prepared.attribution, observed) {
			attribution.settle(usage).await?;
		}
		if let Some(judgment) = parsed {
			return Ok(judgment);
		}
	}
	Err(Error::Invalid(
		"The Goal judge returned invalid JSON after retry.".into(),
	))
}

async fn prepare_judge_call(
	f: &Federation,
	scope: &TenancyScope,
	candidate: &JudgeCandidate,
	goal: &str,
	attempt_index: u8,
) -> Result<PreparedJudgeCall> {
	let judge_run = f.store.run(scope, candidate.judge_run_id).await?;
	let mut access =
		crate::authorization::execution::access_for_run(&f.store, &judge_run.metadata(), true)
			.await?
			.ok_or(Error::Forbidden)?;

	let result: Result<PreparedJudgeCall> = async {
		let tenant = access.identity.tenant.clone();
		let selected_model = goal_judge::read(&mut **access.tx, &tenant).await?;
		let fallback_agent = judge_run
			.context
			.binding_snapshot
			.as_ref()
			.map(|snap| AgentConfig::from_snapshot(snap))
			.transpose()?
			.and_then(|cfg| cfg.required_model().ok().cloned());
		let model = match (selected_model, fallback_agent) {
			(Some(m), _) => m,
			(None, Some(m)) => m,
			(None, None) => {
				let creator_run = f.store.run(scope, candidate.creator_run_id).await?;
				let snap = creator_run
					.context
					.binding_snapshot
					.as_ref()
					.ok_or(Error::Forbidden)?;
				AgentConfig::from_snapshot(snap)?.required_model()?.clone()
			}
		};

		if let Some(snapshot) = judge_run.context.binding_snapshot.as_ref() {
			let agent = AgentConfig::from_snapshot(snapshot)?;
			aidash_application::authorization::inference::authorize(
				&mut crate::bootstrap::inference_approval_scope(&mut access, &judge_run, false),
				&judge_run.metadata(),
				&agent,
			)
			.await?;
		}
		let entry =
			crate::authorization::catalog::entry(&mut access, &model, "model.infer").await?;
		let config = ModelConfig::from_stored(entry.config)?;
		aidash_domain::goal::validate_goal_window(goal, config.context_window)?;

		let data = json!({
			"goal": goal,
			"item_id": candidate.item_id,
			"queue": candidate.queue_name,
			"participants": candidate.participants_summary,
			"transcript": {
				"answer": candidate.summary,
			},
		});
		let mut request = ModelRequest {
			instructions: GOAL_JUDGE_PROMPT.into(),
			context: ModelContext::native_data(&data),
			input_format: InputFormat::for_model(&config),
			routing_run: Some(judge_run.id),
			tools: vec![],
			provider_tools: vec![],
			max_output_tokens: config.reply_room(config.context_window).max(256),
			response_format: None,
			content_parts: vec![],
			media_anchors: Default::default(),
			cache_scope: None,
			cache_breakpoints: false,
			disable_provider_transforms: true,
			estimate: Default::default(),
		};
		request.fit_output(
			config.context_window,
			config.provider_max_output_tokens as usize,
		)?;
		budgets::admit(
			budgets::gate(&mut **access.tx, judge_run.id, Utc::now())
				.await?
				.0,
		)?;

		let stint: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("stints"))
				.and_where(Expr::col("run_id").eq(Expr::value(judge_run.id)))
				.order_by(Alias::new("started_at"), reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		let owner = model_calls::Attribution {
			tenant: tenant.clone(),
			node: judge_run.node.to_string(),
			run: Some(judge_run.id),
			stint,
		};
		let (replay_id, mut attempt_id, mut prior_attempts) =
			judge_attempt_identity(candidate, attempt_index);
		// An earlier evaluation of this round may have persisted its attempts
		// and then failed. Reopen that call under a new physical attempt
		// instead of inserting the same deterministic ID again.
		let known: Vec<Uuid> = (0_u8..2)
			.map(|index| judge_attempt_identity(candidate, index).1)
			.collect();
		let persisted: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("attempt_id"))
				.from(Alias::new("inference_usage"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.clone())))
				.and_where(Expr::col("attempt_id").is_in(known.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **access.tx)
		.await?;
		// Both attempts of this round already ran. Do not pay for two more
		// on every evaluation.
		if attempt_index == 0 && known.iter().all(|id| persisted.contains(id)) {
			return Err(Error::Invalid(
				"The Goal judge returned invalid JSON after retry.".into(),
			));
		}
		if persisted.contains(&attempt_id) {
			attempt_id = Uuid::new_v4();
		}
		for id in persisted {
			if !prior_attempts.contains(&id) {
				prior_attempts.push(id);
			}
		}
		let timeout = std::time::Duration::from_secs(120);
		let attribution =
			crate::generation::budget::capture(&mut access, &f.store, judge_run.id, attempt_id)
				.await?;
		let receipt = model_calls::start_auxiliary(
			&mut **access.tx,
			&owner,
			model_calls::Auxiliary {
				deployment: &f.store.deployment,
				model: &model,
				config: &config,
				request: &request,
				purpose: Purpose::GoalJudge,
				replay_key: Some(&replay_id),
				timeout,
			},
			attempt_id,
			&prior_attempts,
		)
		.await?;

		Ok(PreparedJudgeCall {
			tenant,
			scope: access.identity.tenancy()?,
			run_id: judge_run.id,
			config,
			request,
			timeout,
			receipt,
			attribution,
		})
	}
	.await;

	access.finish(result).await
}

fn judge_attempt_identity(
	candidate: &JudgeCandidate,
	attempt_index: u8,
) -> (String, Uuid, Vec<Uuid>) {
	// A parse retry reopens the first Model Call. Keep its persisted replay
	// key while allocating a different ID for each physical attempt.
	let round = format!(
		"wq-judge:{}:{}:{}:{}",
		candidate.queue_name, candidate.item_id, candidate.attempt, candidate.judge_round
	);
	let replay_id = format!("{round}:0");
	let first = Uuid::new_v5(&candidate.item_task_id, replay_id.as_bytes());
	if attempt_index == 0 {
		return (replay_id, first, vec![]);
	}
	let attempt_id = Uuid::new_v5(
		&candidate.item_task_id,
		format!("{round}:{attempt_index}").as_bytes(),
	);
	(replay_id, attempt_id, vec![first])
}

enum NotYetOutcome {
	None,
	Reopen,
	Exceed,
}

fn reopen_on_not_yet(
	exec: &mut ItemExecution,
	fallback_doc: &Topology,
	queue_name: &str,
	item_id: &str,
	reason: &str,
) -> NotYetOutcome {
	exec.judge_not_yet_attempts += 1;
	exec.push_event(
		"judge",
		None,
		None,
		None,
		None,
		None,
		Some(format!("not_yet: {reason}")),
	);
	if exec.judge_not_yet_attempts >= MAX_JUDGE_NOT_YET {
		return NotYetOutcome::Exceed;
	}
	let target = exec
		.last_exit_participant
		.clone()
		.or_else(|| exec.entries.iter().next().cloned());
	let Some(who) = target else {
		return NotYetOutcome::Exceed;
	};
	let doc = exec.document.as_ref().unwrap_or(fallback_doc).clone();
	let feedback = format!(
		"Goal check returned not_yet for Work Queue {:?} item {:?}: {}\nPlease resolve and pass or return your final result.",
		queue_name, item_id, reason
	);
	// Replace the rejected draft. Delivering both versions would duplicate the result.
	let rounds = exec.held_outside.item_rounds();
	exec.held_outside = Default::default();
	exec.files.clear();
	let notices = exec
		.work
		.handoff_to_with(&doc, &who, None, None, rounds, &feedback);
	let mut queued_any = false;
	for notice in notices {
		if notice.recipient.is_some() {
			exec.pending_notices.push(PendingItemNotice {
				recipient: notice.recipient,
				messages: notice.messages,
			});
			queued_any = true;
		}
	}
	if !queued_any {
		return NotYetOutcome::Exceed;
	}
	exec.phase = ItemPhase::Running;
	NotYetOutcome::Reopen
}

async fn apply_judgment_and_dispatch(
	f: &Federation,
	scope: &TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	candidate: &JudgeCandidate,
	judgment: Judgment,
	nonblocking_lock: bool,
) -> Result<()> {
	batch::retry!(async {
		let creator_run = match f.store.run(scope, creator_run_id).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => return Ok(()),
			Err(err) => return Err(err),
		};
		let Some(mut access) = crate::authorization::execution::access_for_run(
			&f.store,
			&creator_run.metadata(),
			true,
		)
		.await?
		else {
			return Ok(());
		};

		let result: Result<()> = async {
			batch::begin(&mut **access.tx).await?;
			let Some(mut state) =
				lock_and_load_state(&mut access, root_thread_id, nonblocking_lock).await?
			else {
				return Ok(());
			};
			if state.runtime.stopped.is_some() {
				return Ok(());
			}

			let still_ready = state
				.runtime
				.queues
				.get(&candidate.queue_name)
				.and_then(|q| q.executions.get(&candidate.item_id))
				.is_some_and(|e| e.phase == ItemPhase::ReadyToJudge);
			if !still_ready {
				return Ok(());
			}

			let item_task = goals::task(&mut **access.tx, candidate.item_task_id, false).await?;
			if item_task.status.is_terminal() {
				return Ok(());
			}
			let owner = item_task
				.owner
				.clone()
				.unwrap_or_else(|| creator_run.executor_subject(f.config.deployment.as_str()));

			let mut should_complete_item = false;
			let mut abandon_children = Vec::new();

			match judgment.verdict {
				Verdict::Met => {
					abandon_terminal_children_in_tx(
						&f.store,
						access.tx.native_mut(),
						candidate.item_task_id,
						&owner,
						"Abandoning terminal child task before Work Queue item completion.",
					)
					.await?;
					if let Some(exec) = state
						.runtime
						.queues
						.get_mut(&candidate.queue_name)
						.and_then(|q| q.executions.get_mut(&candidate.item_id))
					{
						exec.push_event(
							"judge",
							None,
							None,
							None,
							None,
							None,
							Some(format!("met: {}", judgment.reason)),
						);
						exec.phase = ItemPhase::AwaitingFold;
					}
					persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
					if let Some(exec) = state
						.runtime
						.queues
						.get_mut(&candidate.queue_name)
						.and_then(|q| q.executions.get_mut(&candidate.item_id))
					{
						abandon_children = complete_item_participants_in_tx(
							&f.store,
							access.tx.native_mut(),
							exec,
						)
						.await?;
					}
					if let Some(goal) = &item_task.goal {
						let verdict_record = VerdictRecord {
							run_id: candidate.judge_run_id,
							response_epoch: 1,
							goal: goal.clone(),
							judgment: judgment.clone(),
							model: None,
							cost_nanocredits: None,
							judged_at: Utc::now(),
						};
						goals::record(&mut **access.tx, candidate.item_task_id, &verdict_record)
							.await?;
					}
					should_complete_item = true;
				}
				Verdict::Impossible => {
					if let Some(exec) = state
						.runtime
						.queues
						.get_mut(&candidate.queue_name)
						.and_then(|q| q.executions.get_mut(&candidate.item_id))
					{
						exec.push_event(
							"judge",
							None,
							None,
							None,
							None,
							None,
							Some(format!("impossible: {}", judgment.reason)),
						);
						terminate_item_participants_in_tx(
							&f.store,
							access.tx.native_mut(),
							exec,
							TaskStatus::Cancelled,
						)
						.await?;
						exec.phase = ItemPhase::AwaitingFold;
					}
					abandon_terminal_children_in_tx(
						&f.store,
						access.tx.native_mut(),
						candidate.item_task_id,
						&owner,
						"Abandoning terminal child task after impossible Goal judgment.",
					)
					.await?;
					if let Some(goal) = &item_task.goal {
						let verdict_record = VerdictRecord {
							run_id: candidate.judge_run_id,
							response_epoch: 1,
							goal: goal.clone(),
							judgment: judgment.clone(),
							model: None,
							cost_nanocredits: None,
							judged_at: Utc::now(),
						};
						goals::record(&mut **access.tx, candidate.item_task_id, &verdict_record)
							.await?;
					}
					should_complete_item = true;
				}
				Verdict::NotYet => {
					let fallback_doc = state.document.clone();
					let outcome = if let Some(queue_rt) =
						state.runtime.queues.get_mut(&candidate.queue_name)
						&& let Some(exec) = queue_rt.executions.get_mut(&candidate.item_id)
					{
						reopen_on_not_yet(
							exec,
							&fallback_doc,
							&candidate.queue_name,
							&candidate.item_id,
							&judgment.reason,
						)
					} else {
						NotYetOutcome::None
					};
					match outcome {
						NotYetOutcome::Exceed => {
							fail_item_in_tx(
								&f.store,
								access.tx.native_mut(),
								&mut state,
								root_thread_id,
								&candidate.queue_name,
								&candidate.item_id,
								&format!(
									"Goal check returned not_yet {} times: {}",
									MAX_JUDGE_NOT_YET, judgment.reason
								),
								false,
							)
							.await?;
						}
						NotYetOutcome::Reopen => {
							deliver_pending_item_work(
								&mut access,
								f,
								&mut state,
								&creator_run,
								&candidate.queue_name,
								&candidate.item_id,
							)
							.await?;
						}
						NotYetOutcome::None => {}
					}
				}
			}

			persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;

			if should_complete_item {
				let complete_key =
					super::item_completion_key(candidate.item_task_id, candidate.attempt);
				let mut completion = Completion::new(
					candidate.item_task_id,
					&complete_key,
					candidate.summary.clone(),
					item_task.goal.as_ref().map(|_| judgment.clone()),
				);
				if judgment.verdict == Verdict::Impossible {
					completion.outcome = None;
					completion.verdict = Some(judgment.clone());
				}
				f.store
					.complete_in(
						access.tx.native_mut(),
						candidate.item_task_id,
						&owner,
						&complete_key,
						&completion,
						Publication::by(candidate.judge_run_id, false),
						None,
						&abandon_children,
					)
					.await?;
				// Reload `state` after `settle_in_tx` updated it inside `complete_in`, then dispatch
				// any downstream queue items or freed concurrency slots.
				if let Some(mut reloaded) = super::super::saved(&mut access, root_thread_id).await?
				{
					let pending_queues: Vec<String> = reloaded
						.runtime
						.queues
						.iter()
						.filter(|(_, q)| q.state.runnable_count() > 0)
						.map(|(name, _)| name.clone())
						.collect();
					let mut dispatched_more = false;
					for queue_name in pending_queues {
						let key = format!("wq-next:{}:{queue_name}", creator_run.id);
						if !dispatch_queue_batch(
							&mut access,
							f,
							&mut reloaded,
							&creator_run,
							&queue_name,
							&key,
						)
						.await?
						.is_empty()
						{
							dispatched_more = true;
						}
					}
					if dispatched_more {
						persist_state_in_tx(&mut **access.tx, root_thread_id, &mut reloaded)
							.await?;
					}
				}
			}
			Ok(())
		}
		.await;

		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::topology;
	use std::collections::BTreeMap;

	fn queue_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits work"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Reads item"},
				{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Reviews item"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects results"}
			],
			"threads": [
				{
					"id": "intake",
					"why": "Feeder enters queue",
					"participants": ["feeder", "reader"],
					"writers": ["feeder"],
					"ask": [],
					"pass": [["feeder", "reader"]]
				},
				{
					"id": "review",
					"why": "Reader passes to reviewer",
					"participants": ["reader", "reviewer"],
					"writers": ["reader", "reviewer"],
					"ask": [],
					"pass": [["reader", "reviewer"]]
				},
				{
					"id": "exit",
					"why": "Reviewer outputs to collector",
					"participants": ["reviewer", "collector"],
					"writers": ["reviewer"],
					"ask": [],
					"pass": [["reviewer", "collector"]]
				}
			],
			"load_balancing": [
				{
					"queue": "pages",
					"why": "Isolate each page until review finishes.",
					"members": ["reader", "reviewer"],
					"completion_criteria": "Accurate reviewed output"
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "The feeder submits pages and the collector returns results."
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).expect("valid topology")
	}

	#[test]
	fn not_yet_reopen_queues_pending_notice_and_uses_pinned_topology() {
		let pinned_doc = queue_doc();
		let mut fallback_doc = pinned_doc.clone();
		fallback_doc.participants.retain(|p| p.id() != "reviewer");
		for t in &mut fallback_doc.threads {
			t.participants.retain(|id| id != "reviewer");
			t.pass.retain(|[a, b]| a != "reviewer" && b != "reviewer");
		}
		fallback_doc.load_balancing[0]
			.members
			.retain(|m| m != "reviewer");

		let mut exec = ItemExecution::new("page-1", 1, BTreeSet::from(["reader".to_owned()]));
		exec.document = Some(pinned_doc);
		exec.phase = ItemPhase::ReadyToJudge;
		exec.last_exit_participant = Some("reviewer".to_owned());

		let outcome = reopen_on_not_yet(
			&mut exec,
			&fallback_doc,
			"pages",
			"page-1",
			"Missing totals check",
		);
		assert!(matches!(outcome, NotYetOutcome::Reopen));
		assert_eq!(exec.judge_not_yet_attempts, 1);
		assert_eq!(exec.phase, ItemPhase::Running);
		assert_eq!(exec.pending_notices.len(), 1);
		assert_eq!(
			exec.pending_notices[0].recipient.as_deref(),
			Some("reviewer")
		);
		assert!(exec.pending_notices[0].messages[0].contains("Missing totals check"));

		// Second NotYet also reopens cleanly.
		exec.phase = ItemPhase::ReadyToJudge;
		exec.pending_notices.clear();
		exec.work = Default::default();
		let second = reopen_on_not_yet(
			&mut exec,
			&fallback_doc,
			"pages",
			"page-1",
			"Still incomplete",
		);
		assert!(matches!(second, NotYetOutcome::Reopen));
		assert_eq!(exec.judge_not_yet_attempts, 2);
		assert_eq!(exec.pending_notices.len(), 1);

		// Third NotYet reaches MAX_JUDGE_NOT_YET (3) and fails rather than reopening again.
		exec.phase = ItemPhase::ReadyToJudge;
		exec.pending_notices.clear();
		exec.work = Default::default();
		let third = reopen_on_not_yet(&mut exec, &fallback_doc, "pages", "page-1", "Still failing");
		assert!(matches!(third, NotYetOutcome::Exceed));
		assert_eq!(exec.judge_not_yet_attempts, MAX_JUDGE_NOT_YET);
		assert!(exec.pending_notices.is_empty());
	}

	#[test]
	fn judge_attempt_identity_separates_not_yet_rounds_and_links_parse_retry() {
		let item_task_id = Uuid::new_v4();
		let mut candidate = JudgeCandidate {
			queue_name: "pages".into(),
			item_id: "page-1".into(),
			item_task_id,
			attempt: 1,
			judge_round: 0,
			goal: Some("Verify".into()),
			judge_run_id: Uuid::new_v4(),
			creator_run_id: Uuid::new_v4(),
			summary: "Summary".into(),
			participants_summary: vec![],
		};
		let (r0_key0, r0_id0, r0_prior0) = judge_attempt_identity(&candidate, 0);
		let (r0_key1, r0_id1, r0_prior1) = judge_attempt_identity(&candidate, 1);
		assert!(r0_prior0.is_empty());
		assert_eq!(r0_prior1, vec![r0_id0]);
		assert_eq!(r0_key0, "wq-judge:pages:page-1:1:0:0");
		assert_eq!(r0_key0, r0_key1);
		assert_eq!(r0_id0, Uuid::new_v5(&item_task_id, r0_key0.as_bytes()));
		assert_eq!(
			r0_id1,
			Uuid::new_v5(&item_task_id, b"wq-judge:pages:page-1:1:0:1")
		);
		assert_ne!(r0_id0, r0_id1);

		candidate.judge_round = 1;
		let (r1_key0, r1_id0, r1_prior0) = judge_attempt_identity(&candidate, 0);
		let (r1_key1, r1_id1, r1_prior1) = judge_attempt_identity(&candidate, 1);
		assert!(r1_prior0.is_empty());
		assert_eq!(r1_prior1, vec![r1_id0]);
		assert_eq!(r1_key0, r1_key1);
		assert_ne!(r0_key0, r1_key0);
		assert_ne!(r0_id0, r1_id0);
		assert_ne!(r0_id1, r1_id1);
	}

	#[test]
	fn select_transition_targets_skips_terminal_and_awaiting_fold_items() {
		let doc = queue_doc();
		let mut state = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			runtime: teams::Runtime::default(),
		};
		super::super::sync_queues(&doc, &BTreeMap::new(), &mut state.runtime).unwrap();
		let q = state.runtime.queues.get_mut("pages").unwrap();

		for (id, phase) in [
			("running", ItemPhase::Running),
			("failed", ItemPhase::Failed),
			("cancelled", ItemPhase::Cancelled),
			("completed", ItemPhase::Completed),
			("folding", ItemPhase::AwaitingFold),
		] {
			let mut exec = ItemExecution::new(id, 1, BTreeSet::from(["reader".to_owned()]));
			exec.phase = phase;
			q.executions.insert(id.into(), exec);
		}

		let targets = select_transition_targets(&state);
		assert_eq!(targets, vec![("pages".to_owned(), "running".to_owned())]);
	}

	#[test]
	fn terminal_children_to_abandon_orders_deepest_terminal_descendants_first() {
		let failed_retry = Uuid::new_v4();
		let completed_retry = Uuid::new_v4();
		let running_part = Uuid::new_v4();
		let failed_parent = Uuid::new_v4();
		let failed_node_child = Uuid::new_v4();
		let cancelled_grandchild = Uuid::new_v4();

		let levels = vec![
			vec![
				(failed_retry, "FAILED".into(), 2),
				(completed_retry, "COMPLETED".into(), 3),
				(running_part, "RUNNING".into(), 1),
				(failed_parent, "FAILED".into(), 4),
			],
			vec![
				(failed_node_child, "FAILED".into(), 1),
				(cancelled_grandchild, "CANCELLED".into(), 5),
			],
		];

		let ordered = terminal_children_to_abandon(levels);
		assert_eq!(
			ordered,
			vec![
				(failed_node_child, 1),
				(cancelled_grandchild, 5),
				(failed_retry, 2),
				(failed_parent, 4),
			]
		);
	}
}
