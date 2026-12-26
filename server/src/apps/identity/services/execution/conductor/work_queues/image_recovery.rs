//! Item recovery for a pinned seat that cannot consume original pages (ADR 0238).
use super::super::requests;
use super::*;
use crate::apps::workspaces::repositories::topology_requests;
use aidash_domain::{conductor_request::ItemScope, topology::migration::Mode};

fn notified(exec: &ItemExecution, conductor: Uuid) -> bool {
	exec.pinned().is_some_and(|pin| {
		let key = format!("{}:{conductor}", pin.item_task_id);
		exec.history.iter().any(|event| {
			event.operation == "image_hold_notified" && event.request_id.as_ref() == Some(&key)
		})
	})
}

/// Inspect actual bindings, including Task overrides. A Run without a snapshot
/// has not resolved a model yet. Never race a paid judgment or a pending receipt.
pub(super) async fn hold_one(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
) -> Result<Option<(String, String)>> {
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
			let Some(pin) = exec.pinned() else { continue };
			let readers: BTreeSet<_> = pin
				.evidence_requirements
				.iter()
				.flat_map(|req| req.page_image_readers())
				.cloned()
				.collect();
			for name in &readers {
				let Some(source) = exec
					.participants
					.get(name)
					.and_then(ItemParticipant::source)
				else {
					continue;
				};
				let run = RunInput::read_run(&mut **access.tx, source.run).await?;
				if run.task_id != source.task
					|| run
						.context
						.binding_snapshot
						.as_ref()
						.is_none_or(|snapshot| snapshot.model_reads_page_images())
				{
					continue;
				}
				let (queue, item, name, task) =
					(queue.clone(), item.clone(), name.clone(), pin.item_task_id);
				hold(access, f, state, &queue, &item, &name, task).await?;
				return Ok(Some((queue, item)));
			}
		}
	}
	Ok(None)
}

pub(super) async fn hold(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	queue: &str,
	item: &str,
	name: &str,
	task: Uuid,
) -> Result<()> {
	let reason = message(name);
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
	state.append_item_progress(&mut **access.tx).await?;
	state
		.change_in(
			&f.store,
			&mut **access.tx,
			JournalChange::JudgmentHold {
				queue: queue.into(),
				item: item.into(),
				task,
				held: true,
			},
			format!("image-capability-hold:{task}"),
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

/// An isolated reader cannot ask the Conductor to migrate. Only an explicit
/// queue_resume can initiate this path, under the same authorization as
/// topology_apply. A request must still be named in resolves and dispositions.
pub(crate) async fn resume(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	state: &Saved,
	queue: &str,
	key: &str,
) -> Result<Option<Value>> {
	let q = &state.state.queues[queue];
	if q.state.circuit_breaker.hold.is_some() || state.state.seen.contains_key(key) {
		return Ok(None);
	}
	let Some((item, _)) = q.executions.iter().find(|(id, exec)| {
		exec.held_image_reader.is_some()
			&& exec.phase == ItemPhase::JudgmentHold
			&& state
				.runtime
				.conductor
				.is_some_and(|conductor| notified(exec, conductor))
			&& q.state
				.items
				.get(*id)
				.is_some_and(|row| row.judgment_hold && !row.status.is_terminal())
	}) else {
		return Ok(None);
	};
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
		item: item.clone(),
		attempt: q.state.items[item].attempts,
	};
	let mut ledger = requests::read(&mut **access.tx, run.thread_id).await?;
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
	let successor = migrate::migrate_item(
		access,
		f,
		run,
		&mut ledger,
		migrate::ItemMigration {
			subnode,
			scope: &scope,
			migration: "Recover original page image capability",
			key,
		},
	)
	.await?;
	Ok(Some(
		json!({"status":"resumed","item":item,"successor_task":successor}),
	))
}
