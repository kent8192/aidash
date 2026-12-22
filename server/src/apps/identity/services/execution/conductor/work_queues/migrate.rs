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
use aidash_domain::{
	RunControl, RunState, WaitingState,
	conductor_request::{ConductorRequestLedger, ItemScope, LedgerCommand},
	topology::{journal::AttemptRecord, work_queue::execution::CarriedText},
};

/// What one seat that carries the item on takes with it.
#[derive(Debug, Default, PartialEq, Eq)]
struct CarriedSeat {
	/// Its open requests, which the Migration itself answers.
	asked: Vec<String>,
	/// What it asked and the replies its old Run never read, each from the
	/// Run that wrote it.
	texts: Vec<CarriedText>,
}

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
	let seats = carried_seats(&ledger.ledger, subnode_id, scope, &exec);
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
	let attempts = state
		.state
		.queues
		.get(queue_name)
		.and_then(|queue| queue.attempts.get(item_id));
	let (attempts, attempt) = attempts
		.and_then(|attempts| Some((attempts, attempts.get(&scope.attempt)?)))
		.ok_or_else(|| Error::Conflict(format!("Item {item_id} has no current attempt.")))?;
	hold_old_seats(&mut **access.tx, attempt).await?;
	let warnings = unknown_outcomes(&mut **access.tx, attempts).await?;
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
		Some(conductor.id),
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
		.map(|(seat, carried)| PendingItemNotice {
			recipient: Some(seat.clone()),
			messages: successor_notice(revision, migration, successor_attempt, carried),
		})
		.collect();
	let carrying: Vec<String> = seats.keys().cloned().collect();
	let mut texts: BTreeMap<String, Vec<CarriedText>> = seats
		.into_iter()
		.map(|(seat, carried)| (seat, carried.texts))
		.collect();
	// Any seat of the item can repeat a lost change, also one that starts
	// later, so each new Run of this attempt gets the warnings once.
	for seat in &members {
		texts
			.entry(seat.clone())
			.or_default()
			.extend(warnings.iter().cloned());
	}
	texts.retain(|_, texts| !texts.is_empty());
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
				for (seat, texts) in texts {
					prog.carried_texts.entry(seat).or_default().extend(texts);
				}
				// The successor Runs never saw the files the old ones received.
				for seat in &carrying {
					requeue_seat_files(prog, seat);
				}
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

/// Lock every live Run of the old attempt and refuse unless each has stopped
/// or is parked with nothing in flight (ADR 0213). The row locks keep a worker
/// from claiming one before the Migration commits. A person's pause, a Run
/// being cancelled and a pending human question all keep the item where it is.
async fn hold_old_seats(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	attempt: &AttemptRecord,
) -> Result<()> {
	for record in attempt.runs.values().filter(|record| record.is_live()) {
		let run = RunInput::locked_run(&mut *tx, record.run).await?;
		if !settled_for_move(&run.state, run.control, run.lease_owner.is_some()) {
			let seat = seat_of(attempt, record.task).unwrap_or("the item");
			return Err(Error::Refused(format!(
				"Wait for {seat}'s active operation, question or stop to settle before migrating the item, or use continue_item."
			)));
		}
	}
	Ok(())
}

/// The warnings the item takes along about changes nobody learned the outcome
/// of (ADR 0213). An ended Run's lost call is closed to replay and to
/// reconciliation, and a new attempt or Run ID never justifies making it again.
/// Every attempt counts, so a second Migration still names what the first did.
async fn unknown_outcomes(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	attempts: &BTreeMap<u32, AttemptRecord>,
) -> Result<Vec<CarriedText>> {
	let runs: Vec<Uuid> = attempts
		.values()
		.flat_map(|attempt| attempt.runs.keys().copied())
		.collect();
	let calls = crate::apps::execution::models::Invocation::without_outcome(tx, &runs).await?;
	Ok(outcome_warnings(attempts, &calls))
}

fn outcome_warnings(
	attempts: &BTreeMap<u32, AttemptRecord>,
	calls: &[(Uuid, String)],
) -> Vec<CarriedText> {
	let mut tools: BTreeMap<Uuid, BTreeSet<&str>> = BTreeMap::new();
	for (run, tool) in calls {
		tools.entry(*run).or_default().insert(tool);
	}
	tools
		.into_iter()
		.map(|(run, tools)| {
			let seat = attempts
				.values()
				.find_map(|attempt| {
					let task = attempt.runs.get(&run)?.task;
					seat_of(attempt, task)
				})
				.unwrap_or("this item");
			let tools = tools.into_iter().collect::<Vec<_>>().join(", ");
			CarriedText {
				id: format!("unrecorded:{run}"),
				producer: None,
				text: format!(
					"An earlier Run of {seat} stopped before Aidash recorded the outcome of: {tools}. \
					 The change may have happened, in full or in part. Do not make it again unless \
					 you have checked that it did not happen; if you cannot check, say so in your result."
				),
			}
		})
		.collect()
}

fn seat_of(attempt: &AttemptRecord, task: Uuid) -> Option<&str> {
	attempt
		.participants
		.iter()
		.find(|(_, seat)| seat.task == task)
		.map(|(name, _)| name.as_str())
}

/// Whether nothing a Run started can still act: it ended, or an active Run
/// waits on its team or a timer and no worker holds it.
fn settled_for_move(state: &RunState, control: RunControl, leased: bool) -> bool {
	state.phase().is_terminal()
		|| control == RunControl::Active
			&& !leased
			&& matches!(
				state,
				RunState::Waiting(wait)
					if matches!(**wait, WaitingState::TaskWait { .. } | WaitingState::Timer { .. })
			)
}

/// Each seat that carries the item on, with what its requests left it. A
/// seat still working, or one whose request or unread reply the Migration
/// transfers, carries on; a seat that already finished does not start again.
fn carried_seats(
	ledger: &ConductorRequestLedger,
	subnode: Uuid,
	scope: &ItemScope,
	exec: &ItemExecution,
) -> BTreeMap<String, CarriedSeat> {
	let mut seats: BTreeMap<String, CarriedSeat> = exec
		.participants
		.iter()
		.filter(|(_, seat)| !seat.status.is_terminal())
		.map(|(name, _)| (name.clone(), CarriedSeat::default()))
		.collect();
	for request in ledger.unsettled_in_item(subnode, scope) {
		let Some(seat) = request.origin().seat() else {
			continue;
		};
		let carried = seats.entry(seat.participant).or_default();
		let id = request.id();
		carried.texts.push(if request.is_open() {
			carried.asked.push(id.to_string());
			CarriedText {
				id: format!("asked:{id}"),
				producer: requests::origin_run(request),
				text: format!("What you asked the Conductor in {id}:\n{}", request.text()),
			}
		} else {
			CarriedText {
				id: format!("reply:{id}"),
				producer: request.decided_by(),
				text: requests::reply_notice(request),
			}
		});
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
	seats: &BTreeMap<String, CarriedSeat>,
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
	carried: &CarriedSeat,
) -> Vec<String> {
	let mut messages = vec![format!(
		"The Conductor moved this item to Topology revision {revision} (Migration {migration}); \
		 this is attempt {attempt}. The previous attempt was stopped. Its confirmed outputs, \
		 files and open Asks carry over: continue from them under the new revision."
	)];
	if !carried.asked.is_empty() {
		messages.push(format!(
			"The Migration answers what you asked the Conductor: {}",
			carried.asked.join("; ")
		));
	}
	messages
}

/// Hand the seat's bound Run the texts a Migration carried to it, each as a
/// message of the Run that wrote it.
pub(super) async fn deliver_carried(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	queue: &str,
	item: &str,
	recipient: &str,
	run: Uuid,
) -> Result<()> {
	let Some(texts) = state
		.runtime
		.queues
		.get_mut(queue)
		.filter(|queue| {
			queue
				.executions
				.get(item)
				.is_some_and(|exec| exec.carried_texts.contains_key(recipient))
		})
		.and_then(|queue| queue.update_progress(item, |prog| prog.carried_texts.remove(recipient)))
		.flatten()
	else {
		return Ok(());
	};
	for carried in &texts {
		deliver_carried_text(store, tx, run, carried, state.cause()).await?;
	}
	Ok(())
}

pub(super) async fn deliver_carried_text(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run: Uuid,
	carried: &CarriedText,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	let key = format!(
		"{}item-carried:{}:{run}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		carried.id
	);
	deliver_notice_in(
		store,
		&mut **tx,
		run,
		&carried.text,
		key,
		carried.producer,
		cause,
	)
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		conductor_request::{
			ConductorRequestId, ConductorRequestKind, ConductorSeat, JournalLink, OpenRequest,
			Reply, RequestOrigin,
		},
		run_state::{ReadyState, ResumeState},
		topology::journal::{AttemptParticipant, RunRecord},
		topology::work_queue::execution::{
			ItemParticipant, ItemParticipantKind, ItemParticipantStatus, ItemSource,
		},
	};

	const CARD: Uuid = Uuid::from_u128(0xca7d);
	const SUBNODE: Uuid = Uuid::from_u128(0x51);

	fn scope() -> ItemScope {
		ItemScope {
			queue: "pages".into(),
			item: "page-1".into(),
			attempt: 1,
		}
	}

	fn question(ledger: &mut ConductorRequestLedger, who: &str, seq: u64) -> ConductorRequestId {
		let (task, run) = (
			Uuid::from_u128(0x7a + u128::from(seq)),
			Uuid::from_u128(0x9a + u128::from(seq)),
		);
		ledger
			.apply(LedgerCommand::Open(OpenRequest {
				admission_key: who.into(),
				kind: ConductorRequestKind::ConductorQuestion,
				origin: RequestOrigin::WorkQueueParticipant {
					subnode: SUBNODE,
					queue: "pages".into(),
					item_id: "page-1".into(),
					attempt: 1,
					source: ItemSource {
						task,
						run,
						attempt: 1,
					},
					participant: who.into(),
					task,
					run,
				},
				proposal: None,
				text: format!("{who} asks for the format."),
				journal: Some(JournalLink {
					subnode: SUBNODE,
					sequence: seq,
				}),
			}))
			.unwrap();
		ConductorRequestId::mint(CARD, who)
	}

	#[test]
	fn a_moved_seat_carries_its_open_request_and_its_unread_reply() {
		let mut ledger = ConductorRequestLedger::new(
			CARD,
			ConductorSeat::Accepting {
				run: Uuid::from_u128(0xc0),
			},
		);
		let answered = question(&mut ledger, "reader", 1);
		let open = question(&mut ledger, "writer", 2);
		let conductor = Uuid::from_u128(0xc0);
		let (ledger, _) = ledger
			.decide_as(
				LedgerCommand::Reply {
					request: answered,
					reply: Reply::Answer("Use Markdown.".into()),
				},
				Some(conductor),
			)
			.unwrap();
		let mut exec = ItemExecution::new("page-1", 1, BTreeSet::from(["reader".to_owned()]));
		for (name, status) in [
			("reader", ItemParticipantStatus::Waiting),
			("done", ItemParticipantStatus::Completed),
		] {
			exec.participants.insert(
				name.into(),
				ItemParticipant {
					name: name.into(),
					kind: ItemParticipantKind::Agent,
					task: Uuid::new_v4(),
					run: None,
					status,
					attempts: 1,
					wait_reason: None,
					role_prompt: None,
				},
			);
		}

		let seats = carried_seats(&ledger, SUBNODE, &scope(), &exec);
		assert_eq!(seats.keys().collect::<Vec<_>>(), ["reader", "writer"]);
		assert!(seats["reader"].asked.is_empty());
		assert_eq!(seats["writer"].asked, [open.to_string()]);
		// Each text keeps the Run that wrote it, and the host's own notice
		// quotes neither.
		let [reply] = seats["reader"].texts.as_slice() else {
			panic!("{:?}", seats["reader"]);
		};
		assert_eq!(reply.producer, Some(conductor));
		assert!(reply.text.contains("Use Markdown."));
		let [asked] = seats["writer"].texts.as_slice() else {
			panic!("{:?}", seats["writer"]);
		};
		assert_eq!(asked.producer, Some(Uuid::from_u128(0x9a + 2)));
		assert!(asked.text.contains("writer asks for the format."));
		for (seat, quoted) in [
			("reader", "Use Markdown."),
			("writer", "asks for the format"),
		] {
			let notice = successor_notice(2, "m1", 2, &seats[seat]);
			assert!(!notice.iter().any(|text| text.contains(quoted)));
		}
	}

	#[test]
	fn a_moved_item_takes_along_what_earlier_runs_may_have_changed() {
		let (ended, quiet) = (Uuid::from_u128(1), Uuid::from_u128(2));
		let mut first = AttemptRecord::new(1, Uuid::from_u128(0xa1));
		for (name, run) in [("publisher", ended), ("reader", quiet)] {
			let task = Uuid::from_u128(0x70 + run.as_u128());
			first.participants.insert(
				name.into(),
				AttemptParticipant {
					task,
					run: Some(run),
					status: ItemParticipantStatus::Failed,
					wait_reason: None,
					ended: true,
					waiting_for_reply: false,
				},
			);
			first.runs.insert(
				run,
				RunRecord {
					run,
					task,
					ended_phase: Some(aidash_domain::RunPhase::Failed),
				},
			);
		}
		// A second Migration of the same item still names it.
		let attempts = BTreeMap::from([
			(1, first),
			(2, AttemptRecord::new(2, Uuid::from_u128(0xa2))),
		]);
		let sent = (ended, "mcp.publish".to_owned());
		let [warning]: [CarriedText; 1] = outcome_warnings(&attempts, &[sent.clone(), sent])
			.try_into()
			.unwrap();
		assert_eq!(warning.producer, None);
		assert_eq!(warning.id, format!("unrecorded:{ended}"));
		assert!(
			warning.text.contains("publisher")
				&& warning.text.contains("mcp.publish.")
				&& warning.text.contains("Do not make it again"),
			"{}",
			warning.text
		);
		assert!(outcome_warnings(&attempts, &[]).is_empty());
	}

	#[test]
	fn an_item_moves_only_once_its_old_runs_can_no_longer_act() {
		let parked = RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: Utc::now(),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState::default()),
		}));
		let working = RunState::Ready(ReadyState::default());
		assert!(settled_for_move(&parked, RunControl::Active, false));
		// A worker still holds it, or a person paused it.
		assert!(!settled_for_move(&parked, RunControl::Active, true));
		assert!(!settled_for_move(&parked, RunControl::Paused, false));
		assert!(!settled_for_move(&working, RunControl::Active, false));
	}
}
