//! Item recovery for a pinned seat that cannot consume original pages (ADR 0238).
use super::super::requests;
use super::*;
use crate::apps::{
	execution::{
		capabilities::models::CoreOperations,
		generation::models::{GenerationRequest, states::GenerationRequestStatus},
		models::task_pods::{TaskLayer, TaskLayerCommand},
		repositories::interventions,
	},
	workspaces::repositories::topology_requests,
};
use aidash_domain::{
	ControlSource, RunControl, RunState, WaitingState, conductor_request::ItemScope,
	intervention::Kind as InterventionKind, topology::migration::Mode,
};

fn notified(exec: &ItemExecution, conductor: Uuid) -> bool {
	exec.pinned().is_some_and(|pin| {
		let key = format!("{}:{conductor}", pin.item_task_id);
		exec.history.iter().any(|event| {
			event.operation == "image_hold_notified" && event.request_id.as_ref() == Some(&key)
		})
	})
}

/// Row-locked plan for durably fencing every live sibling Run and moving every
/// safely image-blocked `Working` seat to `Waiting` before `JudgmentHold`
/// releases the item's Work Queue slot (ADR 0238 acceptance #8).
pub(super) struct SlotReleaseFence {
	working_seats: Vec<String>,
	pause_runs: Vec<Uuid>,
	already_paused_runs: Vec<Uuid>,
}

fn pausable_wait_for_slot_release(run: &Run) -> bool {
	run.lease_owner.is_none()
		&& run.control == RunControl::Active
		&& matches!(
			&run.state,
			RunState::Waiting(wait)
				if matches!(
					**wait,
					WaitingState::TaskWait { .. } | WaitingState::Timer { .. }
				)
		)
}

async fn has_pending_external_operations(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
	task_id: Uuid,
) -> Result<bool> {
	if matches!(
		&run.state,
		RunState::Waiting(wait)
			if matches!(
				**wait,
				WaitingState::Operation { .. }
					| WaitingState::Reconciliation { .. }
					| WaitingState::Approval { .. }
			)
	) {
		return Ok(true);
	}
	let open_model_call: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("model_calls"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("ended_at").is_null())
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if open_model_call.is_some() {
		return Ok(true);
	}
	let ops = CoreOperations::objects()
		.filter(CoreOperations::field_run_id().eq(run.id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	if ops.iter().any(|op| {
		matches!(
			op.state.as_str(),
			"prepared" | "submitted" | "running" | "cancelling"
		)
	}) {
		return Ok(true);
	}
	let gens = GenerationRequest::objects()
		.filter(GenerationRequest::field_task_id().eq(task_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	if gens.iter().any(|req| {
		matches!(
			req.status,
			GenerationRequestStatus::PendingApproval
				| GenerationRequestStatus::Queued
				| GenerationRequestStatus::Active
		)
	}) {
		return Ok(true);
	}
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	for layer in layers {
		let cmds = TaskLayerCommand::objects()
			.filter(TaskLayerCommand::field_layer_id().eq(Some(layer.id)))
			.all_with_executor(&mut *tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		if !cmds.is_empty() {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Lock every live Run of `item`'s current attempt (`NoKeyUpdate`) and prove
/// that every sibling participant and live Run is fenced (no unblocked working
/// sibling, no worker lease, no pending provider/tool/Runner/Human operation,
/// and no claimable Run left active) before entering `JudgmentHold` and
/// returning the Work Queue slot (ADR 0238 acceptance #8).
pub(super) async fn prepare_slot_release_fence(
	access: &mut Access,
	state: &Saved,
	queue: &str,
	item: &str,
	blocked_reader: &str,
) -> Result<Option<SlotReleaseFence>> {
	let Some(attempt) = state.state.current_attempt(queue, item) else {
		return Ok(None);
	};
	let mut media_route_paused_runs = BTreeSet::new();
	let mut pause_runs = Vec::new();
	// `attempt.runs` is a `BTreeMap<Uuid, _>`, so row locks are acquired in
	// deterministic ascending Run ID order.
	for record in attempt.runs.values().filter(|record| record.is_live()) {
		let run = RunInput::late_run(&mut **access.tx, record.run).await?;
		if run.lease_owner.is_some()
			|| has_pending_external_operations(&mut **access.tx, &run, record.task).await?
		{
			return Ok(None);
		}
		if run.state.phase().is_terminal() {
			continue;
		}
		let media_route_paused = run.control == RunControl::Paused
			&& run.control_source == ControlSource::System
			&& interventions::has_open_kind(&mut **access.tx, run.id, InterventionKind::MediaRoute)
				.await? && !interventions::protected(
			&mut **access.tx,
			&run,
			false,
		)
		.await?;
		if media_route_paused {
			media_route_paused_runs.insert(run.id);
			continue;
		}
		if pausable_wait_for_slot_release(&run) {
			pause_runs.push(run.id);
			continue;
		}
		return Ok(None);
	}
	let exec = state
		.runtime
		.queues
		.get(queue)
		.and_then(|rt| rt.executions.get(item));
	let mut working_seats = Vec::new();
	for (name, seat) in &attempt.participants {
		if seat.ended || seat.status != ItemParticipantStatus::Working {
			continue;
		}
		let seat_run_media_blocked = exec
			.and_then(|e| e.participants.get(name))
			.and_then(ItemParticipant::source)
			.is_some_and(|source| media_route_paused_runs.contains(&source.run));
		if name == blocked_reader || seat_run_media_blocked {
			working_seats.push(name.clone());
		} else {
			return Ok(None);
		}
	}
	Ok(Some(SlotReleaseFence {
		working_seats,
		pause_runs,
		already_paused_runs: media_route_paused_runs.into_iter().collect(),
	}))
}

/// Inspect actual bindings, including Task overrides. A Run without a snapshot
/// has not resolved a model yet. Never race a paid judgment, a pending receipt,
/// a completed reader, or an active sibling/external operation.
pub(super) async fn hold_one(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
) -> Result<Option<(String, String)>> {
	if !f.store.image_hold_recovery_enabled() || state.state.evidence_cutover.is_some() {
		return Ok(None);
	}
	for (queue, rt) in &state.runtime.queues {
		if rt.state.stopped {
			continue;
		}
		// queue_resume names one queue. Expose one recovery at a time so
		// a call can never migrate an item different from its notice.
		let outstanding = state.runtime.conductor.is_some_and(|id| {
			rt.executions.values().any(|exec| {
				exec.phase == ItemPhase::JudgmentHold
					&& exec.held_image_reader.is_some()
					&& notified(exec, id)
			})
		});
		for (item, exec) in &rt.executions {
			if let (Some(reader), Some(pin), Some(conductor)) = (
				&exec.held_image_reader,
				exec.pinned(),
				state.runtime.conductor,
			) && exec.phase == ItemPhase::JudgmentHold
				&& !outstanding
				&& !notified(exec, conductor)
			{
				let (queue, item, name, task) = (
					queue.clone(),
					item.clone(),
					reader.clone(),
					pin.item_task_id,
				);
				if notify(access, f, state, &queue, &item, &name, task).await? {
					return Ok(Some((queue, item)));
				}
				return Ok(None);
			}
			if !matches!(exec.phase, ItemPhase::Running | ItemPhase::ReadyToJudge)
				|| exec.judge_until.is_some()
				|| rt
					.state
					.items
					.get(item)
					.is_none_or(|row| row.status != QueueItemStatus::Running)
				|| state
					.state
					.current_attempt(queue, item)
					.is_none_or(|record| record.judge_dispatch_state.is_some())
			{
				continue;
			}
			if state.state.evidence_cutover.is_some() || exec.evidence_gates_retired {
				continue;
			}
			let Some(pin) = exec.pinned() else { continue };
			let readers: BTreeSet<_> = pin
				.evidence_requirements
				.iter()
				.flat_map(|req| req.page_image_readers())
				.cloned()
				.collect();
			for name in &readers {
				let mismatch =
					if let Some(source) = exec
						.participants
						.get(name)
						.and_then(ItemParticipant::source)
					{
						let run = RunInput::read_run(&mut **access.tx, source.run).await?;
						if run.task_id != source.task {
							false
						} else {
							let media_route_intervention = interventions::has_open_kind(
								&mut **access.tx,
								run.id,
								InterventionKind::MediaRoute,
							)
							.await?;
							let authorized =
								readings::authorized_image_evidence(access, f, exec, name).await?;
							let unsatisfied = readings::has_unsatisfied_image_evidence_for(
								exec,
								exec.evidence_requirements(),
								&authorized,
								name,
							);
							// Preserve readers that already committed/accepted all
							// required image evidence even if the route expires later.
							media_route_intervention
								|| (unsatisfied
									&& run.context.binding_snapshot.as_ref().is_some_and(
										|snapshot| !snapshot.model_reads_page_images(),
									))
						}
					} else if exec.phase == ItemPhase::Running
						&& exec
							.pending_notices
							.iter()
							.any(|n| n.recipient.as_ref() == Some(name))
					{
						let authorized =
							readings::authorized_image_evidence(access, f, exec, name).await?;
						readings::has_unsatisfied_image_evidence_for(
							exec,
							exec.evidence_requirements(),
							&authorized,
							name,
						) && super::image_reader_gap(access, f, name, pin.bindings.get(name))
							.await?
							.is_some()
					} else {
						false
					};
				if !mismatch {
					continue;
				}
				let Some(fence) =
					prepare_slot_release_fence(access, state, queue, item, name).await?
				else {
					continue;
				};
				let (queue, item, name, task) =
					(queue.clone(), item.clone(), name.clone(), pin.item_task_id);
				hold(access, f, state, &queue, &item, &name, task, fence).await?;
				return Ok(Some((queue, item)));
			}
		}
	}
	Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn hold(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	queue: &str,
	item: &str,
	name: &str,
	task: Uuid,
	fence: SlotReleaseFence,
) -> Result<()> {
	if !f.store.image_hold_recovery_enabled() {
		return Err(Error::Conflict(
			"Image-hold recovery is not active for this Deployment yet.".into(),
		));
	}
	let policy = aidash_domain::topology::journal::AdmissionPolicy {
		conductor_requests: f.store.conductor_requests_enabled(),
		image_hold_recovery: true,
		journal_outer_edges: f.store.journal_outer_edges_enabled(),
	};
	let reason = message(name);
	if !fence.pause_runs.is_empty() {
		let mut wakes = interventions::PostCommitWakes::empty();
		for run_id in fence.pause_runs {
			wakes.extend(
				f.store
					.fence_image_hold_sibling_in(&mut **access.tx, run_id, &reason)
					.await?,
			);
		}
		wakes.defer_to_sweep();
	}
	for run_id in fence.already_paused_runs {
		f.store
			.mark_image_hold_fenced_in(&mut **access.tx, run_id)
			.await?;
	}
	for seat_name in fence.working_seats {
		if state
			.state
			.current_attempt(queue, item)
			.and_then(|attempt| attempt.participants.get(&seat_name))
			.is_some_and(|seat| !seat.ended && seat.status == ItemParticipantStatus::Working)
		{
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				queue,
				item,
				&seat_name,
				ItemParticipantStatus::Waiting,
				Some(reason.clone()),
				"page_image_mismatch",
			)
			.await?;
		}
	}
	state
		.runtime
		.queues
		.get_mut(queue)
		.and_then(|rt| {
			rt.update_progress(item, |prog| {
				push_progress_event(
					prog,
					"page_image_mismatch",
					Some(name.into()),
					None,
					None,
					None,
					Some(task.to_string()),
					Some(reason.clone()),
				);
			})
		})
		.ok_or_else(|| Error::Conflict("The image reader's item changed.".into()))?;
	state
		.append_item_progress_with_policy(&mut **access.tx, policy)
		.await?;
	state
		.change_in_with_policy(
			&f.store,
			&mut **access.tx,
			JournalChange::JudgmentHold {
				queue: queue.into(),
				item: item.into(),
				task,
				held: true,
				cause: None,
			},
			format!("image-capability-hold:{task}"),
			policy,
		)
		.await?;
	sync_queue(state, queue)?;
	Ok(())
}

fn message(name: &str) -> String {
	format!(
		"Participant {name} cannot read original page images. Apply a new revision with an image-capable model and a current image/png route. Use migrate_item for outstanding requests. Otherwise call queue_resume with this queue name to authorize migrating this item after the revision is applied. A Breaker Hold must be resolved first."
	)
}

async fn notify(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	queue: &str,
	item: &str,
	name: &str,
	task: Uuid,
) -> Result<bool> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(false);
	};
	let key = format!("{task}:{conductor}");
	if !notify_run_if_open(
		&f.store,
		access.tx.native_mut(),
		conductor,
		&[TeamNotice::JudgmentHold {
			queue: queue.into(),
			item: item.into(),
			error: message(name),
		}
		.into()],
		format!("image-capability-notice:{key}"),
		state.cause(),
	)
	.await?
	{
		return Ok(false);
	}
	state
		.runtime
		.queues
		.get_mut(queue)
		.and_then(|rt| {
			rt.update_progress(item, |prog| {
				push_progress_event(
					prog,
					"image_hold_notified",
					Some(name.into()),
					None,
					None,
					None,
					Some(key),
					None,
				);
			})
		})
		.ok_or_else(|| Error::Conflict("The held item changed.".into()))?;
	Ok(true)
}

/// Select the single held item that `queue_resume` will recover for `(queue, key)`,
/// if any. Shared with `migrate::prefetch_recovery_files` so pre-transaction
/// file prefetch targets the exact item `resume` will migrate.
pub(super) fn target_item<'a>(state: &'a Saved, queue: &str, key: &str) -> Option<&'a str> {
	let q = state.state.queues.get(queue)?;
	if q.state.circuit_breaker.hold.is_some() || state.state.seen.contains_key(key) {
		return None;
	}
	q.executions.iter().find_map(|(id, exec)| {
		(exec.held_image_reader.is_some()
			&& exec.phase == ItemPhase::JudgmentHold
			&& state
				.runtime
				.conductor
				.is_some_and(|conductor| notified(exec, conductor))
			&& q.state
				.items
				.get(id)
				.is_some_and(|row| row.judgment_hold && !row.status.is_terminal()))
		.then_some(id.as_str())
	})
}

/// Validated target and ledger for an image-hold `queue_resume`, shared
/// between read-only storage prefetch and commit-time [`resume`].
pub(super) struct ResumePreflight {
	pub(super) subnode: Uuid,
	pub(super) scope: ItemScope,
	pub(super) ledger: requests::CardLedger,
}

/// Shared read-only eligibility validation for image-hold `queue_resume`.
/// Called before external storage prefetch so ineligible calls (including
/// items with unsettled explicit Conductor Requests) never initiate storage
/// fetches or surface storage errors first, and rechecked on commit inside
/// [`resume`].
pub(super) async fn preflight_resume(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	state: &Saved,
	queue: &str,
	key: &str,
) -> Result<Option<ResumePreflight>> {
	let Some(item) = target_item(state, queue, key) else {
		return Ok(None);
	};
	let q = &state.state.queues[queue];
	if !f.store.image_hold_recovery_enabled() {
		return Err(Error::Conflict(
			"Image-hold recovery migration is not active for this Deployment yet.".into(),
		));
	}
	if !requests::binds_requests(run)
		|| topology_requests::migration_mode(access, run.thread_id).await? != Mode::Automatic
	{
		return Err(Error::Conflict(
			"An in-flight item move is not approved.".into(),
		));
	}
	let subnode = state
		.subnode
		.ok_or_else(|| Error::Conflict("The team is gone.".into()))?
		.0;
	let scope = ItemScope {
		queue: queue.to_owned(),
		item: item.to_owned(),
		attempt: q.state.items[item].attempts,
	};
	let ledger = requests::read(&mut **access.tx, run.thread_id).await?;
	if ledger
		.ledger
		.unsettled_in_item(subnode, &scope)
		.next()
		.is_some()
	{
		return Err(Error::Conflict(
			"Resolve the item's requests explicitly with migrate_item.".into(),
		));
	}
	Ok(Some(ResumePreflight {
		subnode,
		scope,
		ledger,
	}))
}

/// An isolated reader cannot ask the Conductor to migrate. Only an explicit
/// queue_resume can initiate this path, under the same authorization as
/// topology_apply. A request must still be named in resolves and dispositions.
pub(crate) async fn resume(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	state: &Saved,
	queue: &str,
	recovery_files: &super::judge::storage::FetchedFiles,
	key: &str,
) -> Result<Option<Value>> {
	let Some(mut preflight) = preflight_resume(access, f, run, state, queue, key).await? else {
		return Ok(None);
	};
	let successor = migrate::migrate_item(
		access,
		f,
		run,
		&mut preflight.ledger,
		migrate::ItemMigration {
			subnode: preflight.subnode,
			scope: &preflight.scope,
			migration: "Recover original page image capability",
			key,
		},
		recovery_files,
	)
	.await?;
	Ok(Some(json!({
		"status": "resumed",
		"item": preflight.scope.item,
		"successor_task": successor,
	})))
}
