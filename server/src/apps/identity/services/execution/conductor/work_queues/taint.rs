//! Journaled Deliverable Taint holds of unstarted Work Queue items (ADR 0253
//! Section 3).
//!
//! The Journal picks the next item from its own state, so a hold that lived only
//! in the dispatcher would make it refuse the item behind the held one.

use super::{
	Access, Federation, JournalChange, QueueItemStatus, Result, Saved, notify_run_caused, pilot,
	sync_queue,
};
use crate::apps::workspaces::repositories::lineage;
use aidash_domain::agent_result::QueueNotice;
use aidash_domain::settlement::PilotGateInput;
use chrono::Utc;
use std::collections::BTreeSet;

/// Bring the holds of `queue_name` in line with the confirmed taints and their
/// waivers, and tell the Conductor about each item newly held. Running items
/// keep running.
pub(super) async fn refresh_holds(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	queue_name: &str,
) -> Result<()> {
	let Some((tenant, subnode)) = state
		.stream
		.as_ref()
		.map(|stream| (stream.tenant.clone(), stream.subnode))
	else {
		return Ok(());
	};
	let Some(queue) = state.state.queues.get(queue_name) else {
		return Ok(());
	};
	// An ended team records no more changes and starts nothing either.
	if queue.state.stopped || state.state.stopped.is_some() || state.state.orphaned_by.is_some() {
		return Ok(());
	}
	let held = queue.state.taint_held.clone();
	let pending: Vec<String> = queue
		.state
		.items
		.iter()
		.filter(|(_, item)| item.status == QueueItemStatus::Pending)
		.map(|(id, _)| id.clone())
		.collect();
	if pending.is_empty() && held.is_empty() {
		return Ok(());
	}
	let Some(root_task) =
		lineage::owning_root_task_id_of_thread_in(&mut **access.tx, &tenant, subnode).await?
	else {
		return Ok(());
	};
	let blocked = lineage::tainted_work_queue_items_in(
		&mut **access.tx,
		&tenant,
		root_task,
		subnode,
		queue_name,
		&pending,
	)
	.await?;
	let items: BTreeSet<String> = blocked.keys().cloned().collect();
	if items == held {
		return Ok(());
	}
	let key = format!("taint-holds:{queue_name}:{}", state.state.sequence);
	state
		.change_in(
			&f.store,
			&mut **access.tx,
			JournalChange::TaintHoldsRecorded {
				queue: queue_name.to_owned(),
				items: items.clone(),
			},
			key,
		)
		.await?;
	sync_queue(state, queue_name)?;
	pilot::observe_in(
		&f.store,
		&mut **access.tx,
		state,
		queue_name,
		&PilotGateInput::QueueChanged,
		Utc::now(),
	)
	.await?;
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	for item in items.difference(&held) {
		let Some(taint) = blocked[item].first() else {
			continue;
		};
		let taint = taint.taint_id.as_uuid();
		notify_run_caused(
			&f.store,
			access.tx.native_mut(),
			conductor,
			&[QueueNotice::TaintHold {
				queue: queue_name.to_string(),
				item: item.to_string(),
				taint,
			}
			.into()],
			format!("wq-taint-hold:{subnode}:{queue_name}:{item}:{taint}"),
			state.cause(),
		)
		.await?;
	}
	Ok(())
}
