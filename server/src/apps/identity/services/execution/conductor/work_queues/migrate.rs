//! Moving one in-flight Work Queue item to its successor attempt under the
//! team's current Topology revision: the explicit ADR 0213 Migration that
//! `topology_apply` asks for with the `migrate_item` disposition (ADR 0240 §3).
//!
//! The order is fixed. The Card ledger records the transfer first
//! (`MigratedToSuccessor`), so its requests never read as origin-ended; the
//! item then pins the new revision and queues a notice for each seat that
//! carries on; `ItemMigrated` ends the old attempt through ADR 0218 effects,
//! which never wake the old Run; and the successor seats start last.
use super::*;
use crate::apps::identity::services::execution::conductor::requests::{self, CardLedger, HeldTeam};
use aidash_domain::conductor_request::{ItemScope, LedgerCommand, RequestOrigin};

/// What a Migration moves and why.
pub(crate) struct ItemMigration<'a> {
	pub(crate) subnode: Uuid,
	pub(crate) scope: &'a ItemScope,
	/// The Migration's name, recorded on each transferred request.
	pub(crate) migration: &'a str,
	/// The `topology_apply` call's key; the successor Item Task derives from it.
	pub(crate) key: &'a str,
}

/// Move the item to `attempt + 1` on the team's current revision and return
/// the successor Item Task. Every refusal happens before anything is written
/// or inside the caller's transaction, so a refused Migration leaves nothing.
pub(crate) async fn migrate_item(
	access: &mut Access,
	f: &Federation,
	conductor: &Run,
	ledger: &mut CardLedger,
	migration: ItemMigration<'_>,
) -> Result<Uuid> {
	let ItemMigration {
		subnode: subnode_id,
		scope,
		migration,
		key,
	} = migration;
	let now = Utc::now();
	let queue_name = scope.queue.as_str();
	let item_id = scope.item.as_str();
	let thread = requests::team_card(&mut **access.tx, subnode_id)
		.await?
		.ok_or_else(|| Error::Conflict("The item's team is gone.".into()))?;
	// The caller holds the Card head; the Subnode head comes after it.
	if !teams::lock_open_root(access, thread).await? {
		return Err(Error::Conflict("The item's team has ended.".into()));
	}
	let mut state = super::super::saved(access, thread)
		.await?
		.ok_or_else(|| Error::Conflict("The item's team has no Journal.".into()))?;
	if state.subnode.map(|subnode| subnode.0) != Some(subnode_id) {
		return Err(Error::Conflict("The item's team was replaced.".into()));
	}
	let (row, exec) = {
		let queue = state
			.runtime
			.queues
			.get(queue_name)
			.ok_or_else(|| Error::Conflict(format!("Work Queue {queue_name} is gone.")))?;
		let row = queue
			.state
			.items
			.get(item_id)
			.ok_or_else(|| Error::Conflict(format!("Item {item_id} is gone.")))?
			.clone();
		let exec = queue
			.executions
			.get(item_id)
			.ok_or_else(|| Error::Conflict(format!("Item {item_id} has not started.")))?
			.clone();
		(row, exec)
	};
	if row.status != QueueItemStatus::Running || row.attempts != scope.attempt {
		return Err(Error::Conflict(format!(
			"Item {item_id} is no longer running attempt {}.",
			scope.attempt
		)));
	}
	if exec.revision == state.revision {
		return Err(Error::Refused(format!(
			"Item {item_id} already runs on Topology revision {}; use continue_item.",
			state.revision
		)));
	}
	let pinned_doc = {
		let mut doc = state.document.clone();
		// Sources can contain sibling inputs. Only the host needs the whole batch.
		for queue in &mut doc.load_balancing {
			queue.source = None;
		}
		doc
	};
	let balancing = pinned_doc
		.load_balancing
		.iter()
		.find(|lb| lb.queue == queue_name)
		.cloned()
		.ok_or_else(|| {
			Error::Refused(format!(
				"Work Queue {queue_name} is not in revision {}; use continue_item.",
				state.revision
			))
		})?;
	let seats = carried_seats(ledger, subnode_id, scope, &exec);
	check_seats(&pinned_doc, queue_name, &exec, &seats)?;
	check_pinned_recipients(&pinned_doc, queue_name, &exec)?;

	let subnode = lock_for_queue(
		&mut **access.tx,
		&access.identity.tenant,
		aidash_domain::subnodes::SubnodeId(subnode_id),
	)
	.await?;
	if subnode.state != aidash_domain::subnodes::State::Active {
		return Err(Error::Conflict("The Work Queue team has ended.".into()));
	}
	let successor_attempt = scope.attempt + 1;
	let criteria = balancing.effective_criteria(&row.spec).to_owned();
	let doc_json = serde_json::to_string(&pinned_doc)?;
	let primary_entry = exec.entries.iter().next().cloned().unwrap_or_default();
	let instruction = item_task_instruction(
		queue_name,
		&primary_entry,
		item_id,
		&row.output_dir,
		&row.spec,
		&criteria,
		&doc_json,
	);
	let successor = {
		let mut management = Management {
			access,
			federation: f,
			creator_authority: Allowance::default(),
			candidate_authority: Some(Allowance::default()),
			message_limit: 0,
		};
		let item_key = format!(
			"{}:migrate",
			item_task_key(
				key,
				queue_name,
				item_id,
				successor_attempt,
				row.capacity_returns
			)
		);
		management
			.create_item_task(
				&subnode,
				&conductor.metadata(),
				&item_key,
				&format!("{queue_name}/{item_id}"),
				&instruction,
				None,
				(!criteria.trim().is_empty()).then(|| criteria.clone()),
				row.source_task_id,
			)
			.await?
	};

	// 1. The Card ledger transfers every request of the old attempt.
	requests::decide(
		&f.store,
		&mut **access.tx,
		ledger,
		LedgerCommand::MigrateItem {
			subnode: subnode_id,
			item: scope.clone(),
			successor_attempt,
			migration: migration.to_owned(),
		},
		Some(HeldTeam {
			subnode: subnode_id,
			team: &mut state,
		}),
	)
	.await?;

	// 2. Pin the new revision and queue the successor seats' notices. What the
	// item produced, its open Asks and its deliveries stay as they are.
	let revision = state.revision;
	let evidence = balancing
		.effective_evidence(&row.spec)
		.map_err(Error::Refused)?;
	let members = queue_members_in_doc(&pinned_doc, queue_name).unwrap_or_default();
	let instructions: BTreeMap<String, String> = state
		.state
		.playbook_instructions
		.iter()
		.filter(|(id, _)| members.contains(*id))
		.map(|(id, written)| (id.clone(), written.clone()))
		.collect();
	let notices: Vec<PendingItemNotice> = seats
		.iter()
		.map(|(seat, requests)| PendingItemNotice {
			recipient: Some(seat.clone()),
			messages: successor_notice(revision, migration, successor_attempt, requests),
		})
		.collect();
	{
		let queue = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or(Error::Forbidden)?;
		queue
			.update_progress(item_id, |prog| {
				prog.revision = revision;
				prog.document = Some(pinned_doc.clone());
				prog.evidence_requirements = evidence;
				prog.playbook_instructions = instructions;
				prog.pending_notices.extend(notices);
				push_progress_event(
					prog,
					"migrate",
					None,
					None,
					None,
					None,
					None,
					Some(format!(
						"Migration {migration}: attempt {} to {successor_attempt} on revision {revision}",
						scope.attempt
					)),
				);
			})
			.ok_or(Error::Forbidden)?;
	}
	state.append_item_progress(&mut **access.tx).await?;

	// 3. End the old attempt and bind the successor Item Task.
	let (event, _) = state
		.append_in_with_policy(
			&f.store,
			&mut **access.tx,
			JournalChange::ItemMigrated {
				queue: queue_name.to_owned(),
				item: item_id.to_owned(),
				attempt: scope.attempt,
				task: successor,
				migration: migration.to_owned(),
			},
			format!(
				"migrate:{queue_name}:{item_id}:a{}:{successor}",
				scope.attempt
			),
			None,
			now,
			aidash_domain::topology::journal::AdmissionPolicy {
				keyed_asks: f.store.keyed_asks_enabled(),
				conductor_requests: true,
			},
		)
		.await?;
	if let JournalChange::Refused(reason) = event.change {
		return Err(Error::Conflict(format!("Migration refused: {reason:?}")));
	}
	emit_queue_gauges(&sync_queue(&mut state, queue_name)?.state);

	// 4. The successor seats start on the pinned revision.
	deliver_pending_item_work(access, f, &mut state, conductor, queue_name, item_id).await?;
	if let Some(stream) = &state.stream {
		let card = stream.subnode;
		state.persist_in(&mut **access.tx, card).await?;
	}
	Ok(successor)
}

/// Each seat that carries the item on, with the requests it had open. A
/// seat still working, or one whose request the Migration transfers,
/// carries on; a seat that already finished does not start again.
fn carried_seats(
	ledger: &CardLedger,
	subnode: Uuid,
	scope: &ItemScope,
	exec: &ItemExecution,
) -> BTreeMap<String, Vec<String>> {
	let mut seats: BTreeMap<String, Vec<String>> = exec
		.participants
		.iter()
		.filter(|(_, seat)| !seat.status.is_terminal())
		.map(|(name, _)| (name.clone(), Vec::new()))
		.collect();
	for request in ledger.ledger.open_requests() {
		if let RequestOrigin::WorkQueueParticipant {
			subnode: origin,
			queue,
			item_id,
			attempt,
			participant,
			..
		} = request.origin()
			&& *origin == subnode
			&& *queue == scope.queue
			&& *item_id == scope.item
			&& *attempt == scope.attempt
		{
			seats.entry(participant.clone()).or_default().push(format!(
				"{} ({})",
				request.id(),
				request.text()
			));
		}
	}
	seats
}

/// A seat name alone never hands item data to another Agent (ADR 0221): every
/// seat that carries on, holds an output or asked something must be the same
/// Agent in the new revision.
fn check_seats(
	doc: &Topology,
	queue: &str,
	exec: &ItemExecution,
	seats: &BTreeMap<String, Vec<String>>,
) -> Result<()> {
	let members = queue_members_in_doc(doc, queue).unwrap_or_default();
	let holders = seats
		.keys()
		.chain(exec.participant_outputs.keys())
		.chain(exec.open_requests.iter().map(|ask| &ask.asker));
	for seat in holders {
		if !members.contains(seat) {
			return Err(Error::Refused(format!(
				"Seat {seat} of item {} is not in Work Queue {queue} of the new revision; use continue_item.",
				exec.item_id
			)));
		}
		let previous = exec
			.document
			.as_ref()
			.and_then(|d| d.participants.iter().find(|p| p.id() == seat));
		let next = doc.participants.iter().find(|p| p.id() == seat);
		if !previous
			.zip(next)
			.is_some_and(|(prior, next)| prior.same_identity(next))
		{
			return Err(Error::Refused(format!(
				"Seat {seat} of item {} names a different Agent in the new revision; use continue_item.",
				exec.item_id
			)));
		}
	}
	Ok(())
}

fn successor_notice(
	revision: i64,
	migration: &str,
	attempt: u32,
	requests: &[String],
) -> Vec<String> {
	let mut messages = vec![format!(
		"The Conductor moved this item to Topology revision {revision} (Migration {migration}); \
		 this is attempt {attempt}. The previous attempt was stopped. Its confirmed outputs, \
		 files and open Asks carry over: continue from them under the new revision."
	)];
	if !requests.is_empty() {
		messages.push(format!(
			"The Migration answers what you asked the Conductor: {}",
			requests.join("; ")
		));
	}
	messages
}
