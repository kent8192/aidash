//! Moving one in-flight Work Queue item to its successor attempt under the
//! team's current Topology revision: the explicit ADR 0213 Migration that
//! `topology_apply` asks for with the `migrate_item` disposition (ADR 0240 §3).
//!
//! The order is fixed. The Card ledger records the transfer first
//! (`MigratedToSuccessor`), so its requests never read as origin-ended; the
//! item then queues a notice for each seat that carries on; `ItemMigrated` pins
//! the new revision (ADR 0260) and ends the old attempt through ADR 0218
//! effects, which never wake the old Run; and the successor seats start last.
use super::*;
use crate::apps::execution::{
	capabilities::models::CoreOperations,
	models::{HumanRequest, Invocation, LostCall, LostOutcome},
};
use crate::apps::identity::services::execution::conductor::requests::{self, CardLedger, HeldTeam};
use aidash_domain::coordination::queue::QueueRefusal;
use aidash_domain::{
	RunControl, RunState, WaitingState,
	agent_result::{ConductorNotice, HostNotice, NoticeText, QueueNotice},
	conductor_request::{ConductorRequestLedger, ItemScope, LedgerCommand},
	lost_call::ConfirmedOutcome,
	topology::{
		EvidenceRequirement,
		journal::AttemptRecord,
		work_queue::execution::{CarriedText, ItemSource},
	},
};

/// What one seat that carries the item on takes with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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

fn preflight_holders(
	ledger: &ConductorRequestLedger,
	subnode_id: Uuid,
	scope: &ItemScope,
	exec: &ItemExecution,
	successor_evidence: &[EvidenceRequirement],
) -> BTreeMap<String, CarriedSeat> {
	let mut holders = carried_seats(ledger, subnode_id, scope, exec);
	for name in exec
		.evidence_requirements()
		.iter()
		.chain(successor_evidence.iter())
		.flat_map(|req| req.page_image_readers())
	{
		holders.entry(name.clone()).or_default();
	}
	for req in successor_evidence {
		match req {
			EvidenceRequirement::Command {
				participant: Some(name),
				..
			}
			| EvidenceRequirement::File {
				participant: Some(name),
				..
			}
			| EvidenceRequirement::ReadBack {
				participant: Some(name),
				..
			} => {
				holders.entry(name.clone()).or_default();
			}
			_ => {}
		}
	}
	if let Some(name) = &exec.held_image_reader {
		holders.entry(name.clone()).or_default();
	}
	holders
}

/// Plan and fetch live-Pod / saved-tree file evidence outside any transaction
/// or worker lease for the exact held Work Queue item(s) that a non-replayed
/// recovery call will migrate with unscoped `File` or `ReadBack` requirements
/// (ADR 0211, ADR 0258).
pub(in super::super) async fn prefetch_recovery_files(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &Run,
	op: &str,
	input: &Value,
	key: &str,
) -> Result<super::judge::storage::FetchedFiles> {
	if !f.store.image_hold_recovery_enabled() {
		return Ok(super::judge::storage::FetchedFiles::default());
	}
	if op != aidash_domain::tool::conductor::BREAKER_RESUME {
		let has_migrate = input["dispositions"]
			.as_object()
			.is_some_and(|map| map.values().any(|v| v.as_str() == Some("migrate_item")));
		if !has_migrate {
			return Ok(super::judge::storage::FetchedFiles::default());
		}
	}
	let Some(targets) = crate::authorization::execution::with_run_access(
		outside,
		&f.store,
		&run.metadata(),
		true,
		async |access| {
			// ADR 0258: a committed receipt must return without touching or
			// requesting storage for any other item that later became held.
			let tenant = access.identity.tenant.as_str();
			let signature = crate::registry::digest(&json!([run.id, op, input]));
			if crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
				&mut **access.tx,
				tenant,
				run.id,
				key,
				&signature,
			)
			.await?
			.is_some()
				|| crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
					&mut **access.tx,
					tenant,
					run.id,
					&format!("{key}:call"),
					&signature,
				)
				.await?
				.is_some()
			{
				return Ok(Vec::new());
			}

			let mut candidates: Vec<(String, ItemExecution, Vec<EvidenceRequirement>)> = Vec::new();
			if op == aidash_domain::tool::conductor::BREAKER_RESUME {
				let Some(queue_name) = input["queue"].as_str() else {
					return Ok(Vec::new());
				};
				let resume_key = format!("breaker-resume:{key}");
				// Reuse the exact `queue_team` selector (`seen` and live `works`
				// precedence) and `image_recovery::preflight_resume` guard so
				// prefetch picks the same live team as commit and skips storage
				// I/O whenever the resume is ineligible (e.g. open requests).
				let state =
					match super::super::queue_team(access, run, queue_name, &resume_key).await {
						Ok(state) => state,
						Err(Error::Conflict(_) | Error::NotFound(_)) => return Ok(Vec::new()),
						Err(err) => return Err(err),
					};
				let preflight = match super::image_recovery::preflight_resume(
					access,
					f,
					run,
					&state,
					queue_name,
					&resume_key,
				)
				.await
				{
					Ok(Some(preflight)) => preflight,
					Ok(None)
					| Err(
						Error::Conflict(_)
						| Error::ToolRefused(_)
						| Error::NotFound(_)
						| Error::Invalid(_),
					) => return Ok(Vec::new()),
					Err(err) => return Err(err),
				};
				let doc = state.document.without_sources();
				let balancing = doc.load_balancing.iter().find(|lb| lb.queue == queue_name);
				if state.state.orphaned_by.is_none()
					&& state.runtime.stopped.is_none()
					&& let Some(queue) = state.runtime.queues.get(queue_name)
					&& let Some(row) = queue.state.items.get(&preflight.scope.item)
					&& let Some(exec) = queue.executions.get(&preflight.scope.item)
					&& row.attempts == preflight.scope.attempt
					&& row.status == QueueItemStatus::Pending
					&& row.judgment_hold
					&& exec.held_image_reader.is_some()
					&& exec
						.pinned()
						.and_then(|pin| i64::try_from(pin.revision).ok())
						!= Some(state.revision)
					&& let Some(Ok(successor_reqs)) =
						balancing.map(|lb| lb.effective_evidence(&row.spec))
				{
					let holders = preflight_holders(
						&preflight.ledger.ledger,
						preflight.subnode,
						&preflight.scope,
						exec,
						&successor_reqs,
					);
					if check_seats(&doc, queue_name, exec, &holders).is_ok() {
						candidates.push((row.output_dir.clone(), exec.clone(), successor_reqs));
					}
				}
			} else {
				// Validate the exact active request/disposition scope read-only
				// via `Resolution::prepare_read_only` before touching storage.
				let resolution = match requests::resolution::Resolution::prepare_read_only(
					access,
					run,
					input,
					op == "topology_apply",
				)
				.await
				{
					Ok(Some(resolution)) => resolution,
					Ok(None)
					| Err(
						Error::Conflict(_)
						| Error::ToolRefused(_)
						| Error::NotFound(_)
						| Error::Invalid(_),
					) => return Ok(Vec::new()),
					Err(err) => return Err(err),
				};
				if resolution.migrate_scopes().is_empty() {
					return Ok(Vec::new());
				}
				let root_saved = super::super::saved(access, run.thread_id).await?;
				if !input["migration"].is_null() {
					let Some(current) = root_saved.as_ref() else {
						return Ok(Vec::new());
					};
					if super::super::migration::replay(current, input)
						.ok()
						.flatten()
						.is_some()
					{
						return Ok(Vec::new());
					}
				}
				let Ok(mut doc) =
					aidash_domain::topology::decode(input["document"].as_str().unwrap_or(""))
				else {
					return Ok(Vec::new());
				};
				// Pin the Catalog for delegation and run the same read-only
				// authoritative Topology/Agent/Model/route check as commit so a
				// semantically invalid revision never schedules storage fetches.
				access.set_node(run.node.clone());
				crate::authorization::catalog::pin_for_delegation(access).await?;
				let (violations, _) =
					super::super::check(access, &f.store, &mut doc, Some((f, run))).await?;
				if !violations.is_empty() {
					return Ok(Vec::new());
				}
				let same_document = root_saved
					.as_ref()
					.map(|old| -> Result<bool> {
						Ok(serde_json::to_value(&doc)? == serde_json::to_value(&old.document)?)
					})
					.transpose()?
					.unwrap_or(false);
				if let Some(old) = &root_saved {
					match super::super::validate_topology_apply_against_saved(
						access,
						run,
						old,
						&doc,
						input,
						same_document,
						Some(&resolution),
					)
					.await
					{
						Ok(None) => {}
						Ok(Some(_))
						| Err(
							Error::Conflict(_)
							| Error::ToolRefused(_)
							| Error::NotFound(_)
							| Error::Invalid(_),
						) => return Ok(Vec::new()),
						Err(err) => return Err(err),
					}
					if let Err(err) = super::super::migration::preflight_replacement(
						access, run, old, &doc, input, key,
					)
					.await
					{
						match err {
							Error::Conflict(_)
							| Error::ToolRefused(_)
							| Error::NotFound(_)
							| Error::Invalid(_) => return Ok(Vec::new()),
							other => return Err(other),
						}
					}
				}
				let ledger = requests::read(&mut **access.tx, run.thread_id).await?;
				let applied_doc = doc.without_sources();
				for (target_subnode, scope, _) in resolution.migrate_scopes() {
					let Some(thread) =
						requests::team_card(&mut **access.tx, *target_subnode).await?
					else {
						continue;
					};
					let Some(state) = super::super::saved(access, thread).await? else {
						continue;
					};
					if state.subnode.map(|s| s.0) != Some(*target_subnode)
						|| state.state.orphaned_by.is_some()
						|| state.runtime.stopped.is_some()
					{
						continue;
					}
					let Some(queue) = state.runtime.queues.get(&scope.queue) else {
						continue;
					};
					let Some(row) = queue.state.items.get(&scope.item) else {
						continue;
					};
					let Some(exec) = queue.executions.get(&scope.item) else {
						continue;
					};
					if row.attempts != scope.attempt
						|| row.status != QueueItemStatus::Pending
						|| !row.judgment_hold
						|| exec.held_image_reader.is_none()
					{
						continue;
					}
					if (thread != run.thread_id || same_document)
						&& exec
							.pinned()
							.and_then(|pin| i64::try_from(pin.revision).ok())
							== Some(state.revision)
					{
						continue;
					}
					let team_doc;
					let effective_doc = if thread == run.thread_id {
						&applied_doc
					} else {
						team_doc = state.document.without_sources();
						&team_doc
					};
					let balancing = effective_doc
						.load_balancing
						.iter()
						.find(|lb| lb.queue == scope.queue);
					if let Some(Ok(successor_reqs)) =
						balancing.map(|lb| lb.effective_evidence(&row.spec))
					{
						let holders = preflight_holders(
							&ledger.ledger,
							*target_subnode,
							scope,
							exec,
							&successor_reqs,
						);
						if check_seats(effective_doc, &scope.queue, exec, &holders).is_ok() {
							candidates.push((row.output_dir.clone(), exec.clone(), successor_reqs));
						}
					}
				}
			}

			let mut targets = Vec::new();
			for (output_dir, exec, successor_reqs) in candidates {
				let mut paths = BTreeSet::new();
				for req in &successor_reqs {
					if let EvidenceRequirement::File {
						path,
						participant: None,
					}
					| EvidenceRequirement::ReadBack {
						path,
						participant: None,
					} = req
					{
						paths.insert(super::judge::evidence::absolute_path_in(&output_dir, path));
					}
				}
				if paths.is_empty() {
					continue;
				}
				// If any participant fails current authority/revocation checks,
				// avoid pointless storage I/O; `migrate_item` will refuse fail-closed.
				let Ok(eligible) = eligible_item_runs(access, f, &exec).await else {
					continue;
				};
				let paths: Vec<String> = paths.into_iter().collect();
				for (participant_run, _) in eligible.values() {
					targets.extend(
						super::judge::storage::plan_files(f, access, participant_run, &paths)
							.await?,
					);
				}
			}
			Ok(targets)
		},
	)
	.await?
	else {
		return Ok(super::judge::storage::FetchedFiles::default());
	};
	if targets.is_empty() {
		return Ok(super::judge::storage::FetchedFiles::default());
	}
	super::judge::storage::fetch_files(outside, f, targets).await
}

/// Move the item to `attempt + 1` on the team's current revision and return
/// the successor Item Task. Every refusal happens before anything is written
/// or inside the caller's transaction, so a refused Migration leaves nothing.
pub(in super::super) async fn migrate_item(
	access: &mut Access,
	f: &Federation,
	conductor: &Run,
	ledger: &mut CardLedger,
	migration: ItemMigration<'_>,
	recovery_files: &super::judge::storage::FetchedFiles,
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
	let recovering = row.status == QueueItemStatus::Pending
		&& row.judgment_hold
		&& exec.held_image_reader.is_some();
	if recovering && !f.store.image_hold_recovery_enabled() {
		return Err(Error::Conflict(
			"Image-hold recovery migration is not active for this Deployment yet.".into(),
		));
	}
	if (!recovering && row.status != QueueItemStatus::Running) || row.attempts != scope.attempt {
		return Err(Error::Conflict(format!(
			"Item {item_id} is no longer running attempt {}.",
			scope.attempt
		)));
	}
	if exec
		.pinned()
		.and_then(|pin| i64::try_from(pin.revision).ok())
		== Some(state.revision)
	{
		return Err(Error::ToolRefused(
			QueueRefusal::ItemAlreadyOnRevision {
				revision: state.revision,
				words: item_id.to_string(),
			}
			.refused(),
		));
	}
	// The Journal pins this same document when it records the Migration.
	let pinned_doc = state.document.without_sources();
	let balancing = pinned_doc
		.load_balancing
		.iter()
		.find(|lb| lb.queue == queue_name)
		.cloned()
		.ok_or_else(|| {
			Error::ToolRefused(
				QueueRefusal::QueueNotInRevision {
					revision: state.revision,
					words: queue_name.to_string(),
				}
				.refused(),
			)
		})?;
	// The Journal refuses to pin evidence the item cannot give.
	let successor_evidence = balancing
		.effective_evidence(&row.spec)
		.map_err(|words| Error::ToolRefused(QueueRefusal::NotAccepted { words }.refused()))?;
	let mut seats = carried_seats(&ledger.ledger, subnode_id, scope, &exec);
	let mut replaced_image_readers = BTreeSet::new();
	let mut outstanding_image_readers = BTreeSet::new();
	let mut withdrawn_readings: Vec<(
		String,
		ItemSource,
		aidash_domain::media::PageImageSelection,
	)> = Vec::new();
	if recovering {
		// Validate identity even for a finished reader. A successor may not
		// inherit a different Agent's receipts under the same seat name.
		let mut holders = seats.clone();
		let mut page_readers = BTreeSet::new();
		for name in exec
			.evidence_requirements()
			.iter()
			.chain(successor_evidence.iter())
			.flat_map(|req| req.page_image_readers())
		{
			page_readers.insert(name.clone());
		}
		for name in &page_readers {
			holders.entry(name.clone()).or_default();
			let authorized = readings::authorized_image_evidence(access, f, &exec, name).await?;
			let mut has_retained_valid_reading = false;
			for reading in exec.readings.iter().filter(|r| r.participant == *name) {
				if !authorized.has_authorized_reading(&reading.origin, &reading.image) {
					withdrawn_readings.push((
						name.clone(),
						reading.origin.clone(),
						reading.image.clone(),
					));
				} else if Some(name.as_str()) != exec.held_image_reader.as_deref()
					|| exec
						.preserved_readers
						.get(name)
						.is_some_and(|origins| origins.contains_source(&reading.origin))
				{
					has_retained_valid_reading = true;
				}
			}
			if readings::has_unsatisfied_image_evidence_for(
				&exec,
				&successor_evidence,
				&authorized,
				name,
			) {
				outstanding_image_readers.insert(name.clone());
				seats.entry(name.clone()).or_default();
				// Fully wipe a seat's prior progress only when it has no valid
				// surviving independent reading to preserve and still owed old
				// image evidence. When some pages remain valid (e.g., an added
				// page in the successor pin or one revoked page alongside valid
				// other pages), keep the valid readings and withdraw only the
				// unauthorized receipts so the successor reads just what is owed.
				if !has_retained_valid_reading
					&& readings::has_unsatisfied_image_evidence_for(
						&exec,
						exec.evidence_requirements(),
						&authorized,
						name,
					) {
					replaced_image_readers.insert(name.clone());
				}
			}
		}
		// Non-image evidence (`Command`, `File`, `ReadBack`) is collected only
		// from the successor attempt's active participants, never from preserved
		// image origins (`judge::evidence::assemble`). Reassign any seat that
		// owns a participant-scoped non-image requirement under
		// `successor_evidence`, and any finished seat whose released Run
		// supplied judge-verified evidence for an unscoped (`participant: None`)
		// non-image requirement (using the exact judge authority checks, newest
		// cross-participant command selection, and path/read-back storage checks),
		// without wiping its preserved image receipts or forcing an image-route
		// check when its image evidence is satisfied.
		let mut unscoped_commands = BTreeSet::new();
		let mut unscoped_files = BTreeSet::new();
		for req in &successor_evidence {
			match req {
				EvidenceRequirement::Command {
					participant: Some(name),
					..
				}
				| EvidenceRequirement::File {
					participant: Some(name),
					..
				}
				| EvidenceRequirement::ReadBack {
					participant: Some(name),
					..
				} => {
					holders.entry(name.clone()).or_default();
					seats.entry(name.clone()).or_default();
				}
				EvidenceRequirement::Command {
					command,
					participant: None,
				} => {
					unscoped_commands.insert(command.trim());
				}
				EvidenceRequirement::File {
					path,
					participant: None,
				}
				| EvidenceRequirement::ReadBack {
					path,
					participant: None,
				} => {
					unscoped_files.insert(path.as_str());
				}
				_ => {}
			}
		}
		if !unscoped_commands.is_empty() || !unscoped_files.is_empty() {
			let producers = unscoped_evidence_producers(
				access,
				f,
				&exec,
				&row.output_dir,
				&seats,
				&unscoped_commands,
				&unscoped_files,
				recovery_files,
			)
			.await?;
			for name in producers {
				holders.entry(name.clone()).or_default();
				seats.entry(name).or_default();
			}
		}
		check_seats(&pinned_doc, queue_name, &exec, &holders)?;
		if let Some(name) = &exec.held_image_reader {
			seats.entry(name.clone()).or_default();
		}
		taint::refresh_holds(access, f, &mut state, queue_name).await?;
		let gate = pilot::GateAt {
			root_thread_id: thread,
			queue_name: queue_name.to_owned(),
			now,
		};
		let consumer = pilot::reader::ConsumerRunReader::new(f);
		pilot::recheck_proof_in(access, f, &mut state, &gate, &consumer).await?;
		let queue = &state.runtime.queues[queue_name];
		if state.state.orphaned_by.is_some()
			|| state.runtime.stopped.is_some()
			|| !queue.state.item_admitted(item_id, now)
			|| admission::already_started(access).await?
			|| !admission::can_start(access, queue, conductor.id, now).await?
		{
			return Err(Error::Conflict(
				"The held item cannot be readmitted yet.".into(),
			));
		}
		admission::reserve_start(access).await?;
	}
	check_seats(&pinned_doc, queue_name, &exec, &seats)?;
	check_pinned_recipients(&pinned_doc, queue_name, &exec)?;
	if recovering {
		for reader in &outstanding_image_readers {
			let binding = state
				.state
				.topology
				.as_ref()
				.and_then(|topology| topology.bindings.get(reader));
			require_image_reader(access, f, reader, binding).await?;
		}
	} else {
		validate_image_items(
			access,
			f,
			&state,
			&balancing,
			std::slice::from_ref(&row.spec),
		)
		.await?;
	}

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
	hold_old_seats(&mut **access.tx, attempt, exec.held_image_reader.is_some()).await?;
	let warnings = lost_outcomes(&mut **access.tx, item_id, attempts).await?;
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
				row.capacity_returns,
				None,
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

	// 2. Queue the successor seats' notices. What the item produced, its open
	// Asks and its deliveries stay as they are.
	let revision = state.revision;
	let notices: Vec<PendingItemNotice> = seats
		.iter()
		.map(|(seat, carried)| PendingItemNotice {
			recipient: Some(seat.clone()),
			messages: successor_notice(revision, migration, successor_attempt, carried),
			pieces: Vec::new(),
		})
		.collect();
	let carrying: Vec<String> = seats.keys().cloned().collect();
	let texts: BTreeMap<String, Vec<CarriedText>> = seats
		.into_iter()
		.map(|(seat, carried)| (seat, carried.texts))
		.filter(|(_, texts)| !texts.is_empty())
		.collect();
	{
		let queue = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
			))?;
		queue
			.update_progress(item_id, |prog| {
				for name in &replaced_image_readers {
					replace_progress_participant(
						prog,
						exec.participants
							.get(name)
							.and_then(ItemParticipant::source),
						name,
					);
				}
				if !withdrawn_readings.is_empty() {
					prog.readings.retain(|r| {
						!withdrawn_readings.iter().any(|(who, origin, image)| {
							r.participant == *who && r.origin == *origin && r.image == *image
						})
					});
					for (who, _, _) in &withdrawn_readings {
						push_progress_event(
							prog,
							"reading_withdrawn",
							Some(who.clone()),
							None,
							None,
							None,
							None,
							Some(
								"A preserved independent reading lost authorization and must be re-read."
									.into(),
							),
						);
					}
				}
				prog.pending_notices.extend(notices);
				for (seat, texts) in texts {
					prog.carried_texts.entry(seat).or_default().extend(texts);
				}
				// Read from every attempt, so this replaces what an earlier
				// Migration found.
				prog.outcome_warnings = warnings;
				// The successor Runs never saw the files the old ones received.
				// Any previously finished seat being reassigned to a new Task/Run
				// must also drop stale prior-attempt output provenance so
				// `judge::evidence::assemble` never rejects a mismatching
				// `output_sources` entry if the successor finishes without
				// overwriting `participant_outputs`.
				for seat in &carrying {
					requeue_seat_files(prog, seat);
					if recovering
						&& exec
							.participants
							.get(seat)
							.is_some_and(|participant| participant.status.is_terminal())
					{
						prog.participant_outputs.remove(seat);
						prog.output_sources.remove(seat);
						prog.final_submissions.remove(seat);
					}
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
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
			))?;
	}
	state.append_item_progress(&mut **access.tx).await?;

	// 3. End the old attempt, bind the successor Item Task and pin the revision.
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
				conductor_requests: true,
				image_hold_recovery: f.store.image_hold_recovery_enabled(),
				journal_outer_edges: f.store.journal_outer_edges_enabled(),
			},
		)
		.await?;
	if let JournalChange::Refused(reason) = event.change {
		return Err(Error::Conflict(format!("Migration refused: {reason}")));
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

#[derive(Clone, Copy)]
struct ShellOpRecord<'a> {
	command: &'a str,
	exit_code: Option<i64>,
	created_at: DateTime<Utc>,
	id: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CommandWinner<'a> {
	participant: &'a str,
	exit_code: Option<i64>,
	created_at: DateTime<Utc>,
}

fn latest_shell_ops_by_command<'a>(
	ops: impl IntoIterator<Item = ShellOpRecord<'a>>,
	unscoped_commands: &BTreeSet<&str>,
) -> BTreeMap<&'a str, (DateTime<Utc>, Uuid, Option<i64>)> {
	let mut latest_by_cmd: BTreeMap<&'a str, (DateTime<Utc>, Uuid, Option<i64>)> = BTreeMap::new();
	for op in ops {
		let cmd = op.command.trim();
		if !unscoped_commands.contains(cmd) {
			continue;
		}
		let key = (op.created_at, op.id);
		if latest_by_cmd
			.get(cmd)
			.is_none_or(|(at, id, _)| key > (*at, *id))
		{
			latest_by_cmd.insert(cmd, (op.created_at, op.id, op.exit_code));
		}
	}
	latest_by_cmd
}

/// Mirror `judge::packet::select_newest_candidate`: select the single newest
/// execution across all eligible participants (rejecting equal-timestamp ties
/// across distinct Runs as ambiguous).
fn select_newest_command_winner<'a>(candidates: &[CommandWinner<'a>]) -> Option<CommandWinner<'a>> {
	if candidates.len() == 1 {
		return Some(candidates[0]);
	}
	let mut max_ts: Option<DateTime<Utc>> = None;
	let mut max_count = 0usize;
	let mut best = None;
	for &candidate in candidates {
		match max_ts {
			None => {
				max_ts = Some(candidate.created_at);
				max_count = 1;
				best = Some(candidate);
			}
			Some(cur) if candidate.created_at > cur => {
				max_ts = Some(candidate.created_at);
				max_count = 1;
				best = Some(candidate);
			}
			Some(cur) if candidate.created_at == cur => {
				max_count += 1;
			}
			Some(_) => {}
		}
	}
	(max_count == 1).then_some(best).flatten()
}

#[derive(Clone, Copy)]
struct VerifiedFileHolder<'a> {
	participant: &'a str,
	digest: &'a str,
	is_terminal: bool,
}

/// Mirror `judge::evidence::submitted_file` (`read && named.is_some()` is
/// `false` for unscoped `File` and `ReadBack` requirements): reject digest
/// conflicts fail-closed, and reassign finished verified holders ONLY when no
/// already-carried seat holds the verified file.
fn select_verified_file_producers<'a>(
	holders: &[VerifiedFileHolder<'a>],
	carried: &BTreeSet<&str>,
) -> Result<Vec<&'a str>> {
	let Some(first) = holders.first() else {
		return Ok(Vec::new());
	};
	if holders.iter().any(|h| h.digest != first.digest) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	if holders.iter().any(|h| carried.contains(h.participant)) {
		return Ok(Vec::new());
	}
	Ok(holders
		.iter()
		.filter(|h| h.is_terminal)
		.map(|h| h.participant)
		.collect())
}

/// Load every participant Run in `exec.participants` fail-closed under the
/// exact same provenance, locality, visibility, and revocation checks as
/// `judge::evidence::assemble` (ADR 0211). Never treat a revoked, invisible,
/// or invalid participant as absent evidence.
async fn eligible_item_runs(
	access: &mut Access,
	f: &Federation,
	exec: &ItemExecution,
) -> Result<BTreeMap<String, (Run, bool)>> {
	let pin = exec.pinned().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let mut eligible = BTreeMap::new();
	for (name, participant) in &exec.participants {
		let source = participant.source().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let task = goals::task(&mut **access.tx, source.task, false).await?;
		if task.parent_id != Some(pin.item_task_id)
			|| name != &participant.name
			|| (exec.participant_outputs.contains_key(name)
				&& exec.output_sources.get(name) != Some(&source))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let run = RunInput::read_run(&mut **access.tx, source.run).await?;
		if run.task_id != source.task
			|| run.id != source.run
			|| !run.is_local(f.store.deployment.as_str())
			|| !access.run_visible(run.metadata()).await?
			|| super::judge::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		eligible.insert(name.clone(), (run, participant.status.is_terminal()));
	}
	Ok(eligible)
}

#[allow(clippy::too_many_arguments)]
async fn unscoped_evidence_producers(
	access: &mut Access,
	f: &Federation,
	exec: &ItemExecution,
	output_dir: &str,
	seats: &BTreeMap<String, CarriedSeat>,
	unscoped_commands: &BTreeSet<&str>,
	unscoped_files: &BTreeSet<&str>,
	recovery_files: &super::judge::storage::FetchedFiles,
) -> Result<BTreeSet<String>> {
	let eligible = eligible_item_runs(access, f, exec).await?;
	if eligible.is_empty() {
		return Ok(BTreeSet::new());
	}
	let mut producers = BTreeSet::new();
	let tenant = access.identity.tenant.clone();
	let db_err = reinhardt::core::exception::Error::from;

	if !unscoped_commands.is_empty() {
		/// When each command last ended, and with which exit code.
		type LatestExits = BTreeMap<String, (DateTime<Utc>, Option<i64>)>;
		let mut by_participant: BTreeMap<String, LatestExits> = BTreeMap::new();
		for (name, (run, _)) in &eligible {
			if !crate::apps::execution::capabilities::services::sessions::run_area_readable(
				access, run.id,
			)
			.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			let ops = CoreOperations::objects()
				.filter(CoreOperations::field_tenant().eq(tenant.clone()))
				.filter(CoreOperations::field_run_id().eq(run.id))
				.filter(
					CoreOperations::field_kind()
						.eq(aidash_application::capabilities::pod::SHELL.to_owned()),
				)
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(db_err)?;
			let latest = latest_shell_ops_by_command(
				ops.iter().filter_map(|op| {
					Some(ShellOpRecord {
						command: op.input.0["command"].as_str()?,
						exit_code: op.result.0["exit_code"].as_i64(),
						created_at: op.created_at,
						id: op.id,
					})
				}),
				unscoped_commands,
			);
			if !latest.is_empty() {
				by_participant.insert(
					name.clone(),
					latest
						.into_iter()
						.map(|(cmd, (at, _, code))| (cmd.to_owned(), (at, code)))
						.collect(),
				);
			}
		}
		for &expected in unscoped_commands {
			let candidates: Vec<CommandWinner<'_>> = by_participant
				.iter()
				.filter_map(|(name, cmds)| {
					let &(created_at, exit_code) = cmds.get(expected)?;
					Some(CommandWinner {
						participant: name.as_str(),
						exit_code,
						created_at,
					})
				})
				.collect();
			if let Some(winner) = select_newest_command_winner(&candidates)
				&& winner.exit_code == Some(0)
				&& eligible
					.get(winner.participant)
					.is_some_and(|&(_, is_terminal)| is_terminal)
				&& !seats.contains_key(winner.participant)
			{
				producers.insert(winner.participant.to_owned());
			}
		}
	}

	if !unscoped_files.is_empty() {
		let carried_names: BTreeSet<&str> = seats.keys().map(String::as_str).collect();
		for &path in unscoped_files {
			let abs = super::judge::evidence::absolute_path_in(output_dir, path);
			let mut verified: Vec<(String, String, bool)> = Vec::new();
			for (name, (run, is_terminal)) in &eligible {
				// Mirror `judge::evidence::submitted_file`: for unscoped File
				// and ReadBack (`participant: None`), `read && named.is_some()`
				// is `false` (host verifies the saved version/digest directly).
				match super::judge::storage::check(f, access, run, &abs, false, recovery_files)
					.await?
				{
					super::judge::storage::Check::Verified(record) => {
						let digest = record["digest"]
							.as_str()
							.ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::ReadRecheckFailed,
							))?
							.to_owned();
						verified.push((name.clone(), digest, *is_terminal));
					}
					super::judge::storage::Check::Unavailable => {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::ReadRecheckFailed,
						));
					}
					super::judge::storage::Check::Stale => {
						return Err(Error::Conflict(
							super::judge::evidence::STALE_MANIFEST.into(),
						));
					}
					super::judge::storage::Check::Missing
					| super::judge::storage::Check::Unread => {}
				}
			}
			let holders: Vec<VerifiedFileHolder<'_>> = verified
				.iter()
				.map(|(name, digest, is_terminal)| VerifiedFileHolder {
					participant: name.as_str(),
					digest: digest.as_str(),
					is_terminal: *is_terminal,
				})
				.collect();
			for producer in select_verified_file_producers(&holders, &carried_names)? {
				producers.insert(producer.to_owned());
			}
		}
	}

	Ok(producers)
}

/// Lock every live Run of the old attempt and refuse unless each has stopped
/// or is parked with nothing in flight (ADR 0213). The row locks keep a worker
/// from claiming one before the Migration commits. A person's pause, a Run
/// being cancelled and a pending human question all keep the item where it is.
async fn hold_old_seats(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	attempt: &AttemptRecord,
	recovering_image_hold: bool,
) -> Result<()> {
	for record in attempt.runs.values().filter(|record| record.is_live()) {
		// The item's Runs may precede what the Migration holds already.
		let run = RunInput::late_run(&mut *tx, record.run).await?;
		// A media-route intervention belongs to the Run (including additional
		// image-blocked readers and waiting siblings fenced by
		// `image_recovery::hold` before releasing the queue slot). End that Run
		// through the regular cancellation effect, never by editing its pause.
		if recovering_image_hold
			&& run.control == RunControl::Paused
			&& run.control_source == aidash_domain::ControlSource::System
			&& run.lease_owner.is_none()
			&& crate::apps::execution::repositories::interventions::has_open_kind(
				&mut *tx,
				run.id,
				aidash_domain::intervention::Kind::MediaRoute,
			)
			.await? && !crate::apps::execution::repositories::interventions::protected(
			&mut *tx, &run, false,
		)
		.await?
		{
			continue;
		}
		if !settled_for_move(&run.state, run.control, run.lease_owner.is_some()) {
			let seat = seat_of(attempt, record.task).unwrap_or("the item");
			return Err(Error::ToolRefused(
				QueueRefusal::SeatNotSettled {
					words: seat.to_string(),
				}
				.refused(),
			));
		}
	}
	Ok(())
}

/// What the item takes along about external changes whose outcome was lost
/// (ADR 0213). A new attempt or Run ID never justifies making one again. Every
/// attempt counts, so a second Migration still names what the first did.
///
/// An Unrecorded Call is closed to reconciliation, so a warning goes along. An
/// Uncertain Call waits for a person: until one confirmed what became of that
/// very call, the work that depends on it, the item, stays where it is.
async fn lost_outcomes(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	item: &str,
	attempts: &BTreeMap<u32, AttemptRecord>,
) -> Result<Vec<CarriedText>> {
	let runs: Vec<Uuid> = attempts
		.values()
		.flat_map(|attempt| attempt.runs.keys().copied())
		.collect();
	let calls = Invocation::without_outcome(&mut *tx, &runs).await?;
	let mut confirmed = BTreeMap::new();
	for call in &calls {
		if call.outcome == LostOutcome::Uncertain
			&& let Some(outcome) = HumanRequest::confirmed_outcome(&mut *tx, &call.key).await?
		{
			confirmed.insert(call.key.clone(), outcome);
		}
	}
	outcome_warnings(item, attempts, &calls, &confirmed)
}

fn outcome_warnings(
	item: &str,
	attempts: &BTreeMap<u32, AttemptRecord>,
	calls: &[LostCall],
	confirmed: &BTreeMap<String, (Uuid, ConfirmedOutcome)>,
) -> Result<Vec<CarriedText>> {
	let mut warnings = Vec::new();
	let mut unsettled = Vec::new();
	for call in calls {
		let seat = attempts
			.values()
			.find_map(|attempt| {
				let task = attempt.runs.get(&call.run)?.task;
				seat_of(attempt, task)
			})
			.unwrap_or("this item");
		let LostCall { key, tool, .. } = call;
		warnings.push(match (call.outcome, confirmed.get(key)) {
			(LostOutcome::Unrecorded, _) => CarriedText {
				id: format!("unrecorded:{key}"),
				producer: None,
				text: QueueNotice::LostCallUnrecorded {
					seat: seat.to_owned(),
					tool: tool.to_string(),
					key: key.to_string(),
				}
				.into(),
			},
			(LostOutcome::Uncertain, Some((asked_by, outcome))) => CarriedText {
				id: format!("reconciled:{key}"),
				producer: Some(*asked_by),
				text: QueueNotice::lost_call(seat, tool, key, outcome).into(),
			},
			(LostOutcome::Uncertain, None) => {
				unsettled.push(format!("uncertain_call=\"{key}\" ({tool} of {seat})"));
				continue;
			}
		});
	}
	if unsettled.is_empty() {
		return Ok(warnings);
	}
	Err(Error::ToolRefused(
		QueueRefusal::UncertainCalls {
			words: format!("item {item}: {}", unsettled.join(", ")),
		}
		.refused(),
	))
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
				text: NoticeText::Work {
					aidash: vec![HostNotice::Queue(QueueNotice::AskedConductor {
						request: id.to_string(),
					})],
					words: vec![aidash_domain::agent_result::Said {
						exchange: None,
						producers: Vec::new(),
						by: aidash_domain::agent_result::Writer::Agent,
						text: request.text().to_string(),
					}],
				},
			}
		} else {
			CarriedText {
				id: format!("reply:{id}"),
				producer: request.decided_by(),
				text: ConductorNotice::reply(request).into(),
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
			return Err(Error::ToolRefused(
				QueueRefusal::SeatNotInQueue {
					words: format!("seat {seat}, item {}, Work Queue {queue}", exec.item_id),
				}
				.refused(),
			));
		}
		let previous = exec
			.pinned_document()
			.and_then(|d| d.participants.iter().find(|p| p.id() == seat));
		let next = doc.participants.iter().find(|p| p.id() == seat);
		if !previous
			.zip(next)
			.is_some_and(|(prior, next)| prior.same_identity(next))
		{
			return Err(Error::ToolRefused(
				QueueRefusal::SeatAgentChanged {
					words: format!("seat {seat}, item {}", exec.item_id),
				}
				.refused(),
			));
		}
	}
	Ok(())
}

fn successor_notice(
	revision: i64,
	migration: &str,
	attempt: u32,
	carried: &CarriedSeat,
) -> Vec<NoticeText> {
	let mut messages = vec![
		QueueNotice::MigrationSuccessor {
			revision,
			migration: migration.to_owned(),
			attempt,
		}
		.into(),
	];
	if !carried.asked.is_empty() {
		messages.push(
			QueueNotice::MigrationAnswered {
				requests: carried.asked.clone(),
			}
			.into(),
		);
	}
	messages
}

/// What a Run on `seat` has to know from before the Migration.
pub(super) fn owed_texts(exec: &ItemExecution, seat: &str) -> Vec<CarriedText> {
	exec.outcome_warnings
		.iter()
		.chain(exec.carried_texts.get(seat).into_iter().flatten())
		.cloned()
		.collect()
}

/// Hand the seat's bound Run what a Migration carried to it, each text as a
/// message of the Run that wrote it. The item keeps the texts: a Run that ends
/// before it read them leaves them to the next one, which cannot read its
/// inbox.
pub(super) async fn deliver_carried(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	queue: &str,
	item: &str,
	recipient: &str,
	run: Uuid,
) -> Result<()> {
	let Some(exec) = state
		.runtime
		.queues
		.get(queue)
		.and_then(|queue| queue.executions.get(item))
	else {
		return Ok(());
	};
	for carried in owed_texts(exec, recipient) {
		deliver_carried_text(store, tx, run, &carried, state.cause()).await?;
	}
	Ok(())
}

/// Deliver `carried` to `run` unless its inbox already holds it.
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
	if RunInput::sequence(&mut **tx, run, &key).await?.is_some() {
		return Ok(());
	}
	deliver_notice_in(
		store,
		&mut **tx,
		run,
		std::slice::from_ref(&carried.text),
		key,
		carried.producer,
		cause,
	)
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::render_texts;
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
		let mut exec = ItemExecution::new("page-1", BTreeSet::from(["reader".to_owned()]));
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
					external_agent: None,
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
		assert!(reply.text.render().contains("Use Markdown."));
		let [asked] = seats["writer"].texts.as_slice() else {
			panic!("{:?}", seats["writer"]);
		};
		assert_eq!(asked.producer, Some(Uuid::from_u128(0x9a + 2)));
		assert!(asked.text.render().contains("writer asks for the format."));
		for (seat, quoted) in [
			("reader", "Use Markdown."),
			("writer", "asks for the format"),
		] {
			let notice = successor_notice(2, "m1", 2, &seats[seat]);
			assert!(!render_texts(&notice).contains(quoted));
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
					held_by_hold_ids: BTreeSet::new(),
					reconciling: None,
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
		let call = |outcome| LostCall {
			run: ended,
			key: "k1".into(),
			tool: "mcp.publish".into(),
			outcome,
		};
		let warned = |outcome, confirmed: &BTreeMap<String, (Uuid, ConfirmedOutcome)>| {
			outcome_warnings("page-1", &attempts, &[call(outcome)], confirmed)
		};
		let none = BTreeMap::new();
		let unrecorded = warned(LostOutcome::Unrecorded, &none).unwrap();
		assert_eq!(unrecorded[0].producer, None);
		for part in ["publisher", "mcp.publish", "k1", "could repeat it"] {
			assert!(unrecorded[0].text.render().contains(part), "{unrecorded:?}");
		}
		assert!(
			outcome_warnings("page-1", &attempts, &[], &none)
				.unwrap()
				.is_empty()
		);

		// Only a person settles an Uncertain Call, and the item waits for that.
		let refused = warned(LostOutcome::Uncertain, &none).unwrap_err();
		assert!(matches!(refused, Error::ToolRefused(_)), "{refused:?}");
		assert!(
			refused.words().contains("uncertain_call=\"k1\""),
			"{refused:?}"
		);
		let confirmed = BTreeMap::from([(
			"k1".to_owned(),
			(
				quiet,
				ConfirmedOutcome::Happened {
					note: Some("It is online.".into()),
				},
			),
		)]);
		let settled = warned(LostOutcome::Uncertain, &confirmed).unwrap();
		assert_eq!(settled[0].producer, Some(quiet));
		for part in ["the change happened", "It is online."] {
			assert!(settled[0].text.render().contains(part), "{settled:?}");
		}
		// One confirmed call moves nothing while another is still open.
		let other = LostCall {
			key: "k2".into(),
			..call(LostOutcome::Uncertain)
		};
		let refused = outcome_warnings(
			"page-1",
			&attempts,
			&[call(LostOutcome::Uncertain), other],
			&confirmed,
		)
		.unwrap_err()
		.words();
		assert!(refused.contains("uncertain_call=\"k2\""), "{refused}");
		assert!(!refused.contains("k1"), "{refused}");
	}

	#[test]
	fn every_run_of_a_moved_seat_is_owed_what_came_along() {
		let text = |id: &str| CarriedText {
			id: id.into(),
			producer: None,
			text: NoticeText::unrecorded(id),
		};
		let mut exec = ItemExecution::new("page-1", BTreeSet::from(["reader".to_owned()]));
		exec.outcome_warnings = vec![text("unrecorded:k1")];
		exec.carried_texts
			.insert("reader".into(), vec![text("reply:cr-1")]);
		let ids = |exec: &ItemExecution, seat: &str| -> Vec<String> {
			owed_texts(exec, seat)
				.into_iter()
				.map(|text| text.id)
				.collect()
		};
		let both = ["unrecorded:k1", "reply:cr-1"];
		assert_eq!(ids(&exec, "reader"), both);
		// The successor ended unread and the seat is bound again.
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		replace_progress_participant(&mut prog, None, "reader");
		prog.apply_to(&mut exec);
		assert_eq!(ids(&exec, "reader"), both);
		// Another seat, and a later attempt, could repeat the change too.
		assert_eq!(ids(&exec, "reviewer"), ["unrecorded:k1"]);
		reset_attempt_progress(&mut prog, false);
		prog.apply_to(&mut exec);
		assert_eq!(ids(&exec, "reader"), ["unrecorded:k1"]);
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

	#[test]
	fn unscoped_command_selection_matches_judge_newest_across_participants() {
		let t0 = Utc::now();
		let t1 = t0 + chrono::Duration::seconds(5);
		let required = BTreeSet::from(["cargo test"]);
		let id_a = Uuid::from_u128(1);
		let id_b = Uuid::from_u128(2);

		let latest = latest_shell_ops_by_command(
			[
				ShellOpRecord {
					command: "cargo test",
					exit_code: Some(1),
					created_at: t0,
					id: id_a,
				},
				ShellOpRecord {
					command: "  cargo test \n",
					exit_code: Some(0),
					created_at: t1,
					id: id_b,
				},
			],
			&required,
		);
		assert_eq!(latest["cargo test"], (t1, id_b, Some(0)));

		// A stale pass in reader_a followed by a newer failure in reader_b is
		// NOT verified passing evidence: judge selects reader_b's failure.
		let stale_pass_overridden = select_newest_command_winner(&[
			CommandWinner {
				participant: "reader_a",
				exit_code: Some(0),
				created_at: t0,
			},
			CommandWinner {
				participant: "reader_b",
				exit_code: Some(1),
				created_at: t1,
			},
		])
		.unwrap();
		assert_eq!(stale_pass_overridden.participant, "reader_b");
		assert_eq!(stale_pass_overridden.exit_code, Some(1));

		// A newer pass in reader_a overrides an earlier failure in reader_b.
		let newer_pass = select_newest_command_winner(&[
			CommandWinner {
				participant: "reader_b",
				exit_code: Some(1),
				created_at: t0,
			},
			CommandWinner {
				participant: "reader_a",
				exit_code: Some(0),
				created_at: t1,
			},
		])
		.unwrap();
		assert_eq!(newer_pass.participant, "reader_a");
		assert_eq!(newer_pass.exit_code, Some(0));

		// Equal timestamps across distinct participants are ambiguous.
		assert_eq!(
			select_newest_command_winner(&[
				CommandWinner {
					participant: "reader_a",
					exit_code: Some(0),
					created_at: t1,
				},
				CommandWinner {
					participant: "reader_b",
					exit_code: Some(0),
					created_at: t1,
				},
			]),
			None
		);
	}

	#[test]
	fn unscoped_file_and_readback_selection_matches_judge_provenance() {
		let carried = BTreeSet::from(["reviewer"]);
		assert!(
			select_verified_file_producers(&[], &carried)
				.unwrap()
				.is_empty()
		);

		// Single finished producer with verified file digest.
		assert_eq!(
			select_verified_file_producers(
				&[VerifiedFileHolder {
					participant: "reader_a",
					digest: "sha256:aaa",
					is_terminal: true,
				}],
				&carried,
			)
			.unwrap(),
			vec!["reader_a"]
		);

		// Digest conflict across participants fails closed with AuthorityChanged.
		let conflict = select_verified_file_producers(
			&[
				VerifiedFileHolder {
					participant: "reader_a",
					digest: "sha256:aaa",
					is_terminal: true,
				},
				VerifiedFileHolder {
					participant: "reader_b",
					digest: "sha256:bbb",
					is_terminal: true,
				},
			],
			&carried,
		)
		.unwrap_err();
		assert!(matches!(
			conflict,
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
		));

		// If an already-carried seat holds the verified file (even for unscoped
		// ReadBack, where the judge checks host-read `read && named.is_some()`),
		// do not respawn a duplicate finished holder.
		assert!(
			select_verified_file_producers(
				&[
					VerifiedFileHolder {
						participant: "reader_a",
						digest: "sha256:aaa",
						is_terminal: true,
					},
					VerifiedFileHolder {
						participant: "reviewer",
						digest: "sha256:aaa",
						is_terminal: false,
					},
				],
				&carried,
			)
			.unwrap()
			.is_empty()
		);
	}
}
