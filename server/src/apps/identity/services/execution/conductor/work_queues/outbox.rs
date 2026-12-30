//! Persistent, ledger-verified outbox and recovery for Work Queue deliveries (#1588).
//!
//! Item settlement (`settle_in_tx_inner`) records Goal judgment and Fold once and
//! marks `ItemPhase::Completed` without re-judging or re-folding. External
//! downstream delivery to a receiving Participant (for example a Collector) is
//! verified against the target Run's `run_inputs` ledger and held in journaled
//! `ItemExecution` metadata (`deliveries`, `pending_notices`, `files`, `history`)
//! whenever the recipient cannot immediately receive.
use super::super::{Access, Error, Result, Saved, teams};
use super::{
	ItemExecution, ItemPhase, PendingItemNotice, deliveries, files, notify_run_caused,
	queued_member_ids,
};
use crate::{
	apps::{
		execution::models::{RunInput, subnode_journal::batch},
		workspaces::{
			models::{ChannelAttachment, Message, NewMessage, Publisher},
			repositories::goals,
		},
	},
	database::native,
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_result::{
	CompletionNotice, HostNotice, NoticeText, QueueNotice, TeamNotice, render_texts,
};
use aidash_domain::{
	Run,
	intervention::{Kind as InterventionKind, Protection, Summary as InterventionSummary},
	run_input::{TEAM_FILE_EXCHANGE_SUFFIX, TEAM_NOTICE_PREFIX},
	run_state::contracts::{
		InputAdmission, InputDeferral, InputRefusal, ProgressContext, ProgressContract,
		derive_progress,
	},
	topology::{
		Participant,
		team::{Notice, PieceContent},
		work_queue::{
			ManifestEntry,
			delivery::{Delivery, Destination},
			execution::{Exchange, HeldPiece},
		},
	},
};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet, HashSet},
	sync::{Mutex, OnceLock},
};
use uuid::Uuid;

const BLOCKER_ENDED: &str = "recipient_run_ended";
const BLOCKER_MISSING: &str = "recipient_missing";
const BLOCKER_DENIED: &str = "recipient_permission_denied";
const BLOCKER_NOT_IN_TOPOLOGY: &str = "recipient_not_in_topology";
const BLOCKER_CLOSING: &str = "recipient_run_closing";
const BLOCKER_AWAITING_RUN: &str = "recipient_awaiting_run";
const BLOCKER_LEASED: &str = "recipient_run_leased";
const BLOCKER_GRANT_PENDING: &str = "recipient_grant_pending";
const BLOCKER_LEDGER_REJECTED: &str = "recipient_ledger_rejected";
/// A message has content that the host cannot check, copy or prove to be complete.
const BLOCKER_NOT_RESENDABLE: &str = "message_not_resendable";

/// Last subnode journal sequence audited per Card thread for legacy recovery.
/// Keeps startup recovery bounded without polling every completed Card every tick.
fn legacy_recovery_cache() -> &'static Mutex<BTreeMap<Uuid, i64>> {
	static CACHE: OnceLock<Mutex<BTreeMap<Uuid, i64>>> = OnceLock::new();
	CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub(super) fn mark_legacy_checked(card: Uuid, sequence: i64) {
	if let Ok(mut guard) = legacy_recovery_cache().lock() {
		guard.insert(card, sequence);
	}
}

/// Returns `true` when an item still holds undelivered notices, attachments,
/// or awaiting/unverified external deliveries.
pub(super) fn item_has_pending_delivery(exec: &ItemExecution) -> bool {
	!exec.pending_notices.is_empty()
		|| !exec.files.is_empty()
		|| exec
			.deliveries
			.values()
			.any(|d| !d.delivered() || d.waiting_for_evidence)
}

/// Retains any recipient seat referenced by held outbox notices, buffered
/// attachments, or `Destination::Waiting` deliveries so Topology revisions do
/// not drop a seat with outstanding items.
pub(super) fn collect_pending_recipients(exec: &ItemExecution, referenced: &mut BTreeSet<String>) {
	for notice in &exec.pending_notices {
		if let Some(recipient) = &notice.recipient {
			referenced.insert(recipient.clone());
		}
	}
	referenced.extend(exec.files.keys().cloned());
	for d in exec.deliveries.values() {
		if !d.delivered() || d.waiting_for_evidence {
			referenced.insert(d.recipient.clone());
		}
	}
}

/// Clears held outbox metadata on progress when a Card or queue stops cleanly.
pub(super) fn clear_progress_on_stop(prog: &mut super::ItemExecutionProgress) {
	prog.pending_notices.clear();
	prog.held_pieces.clear();
	prog.files.clear();
	prog.delivered_files.clear();
	prog.carried_texts.clear();
	// Keep the history of actual deliveries and decisions. A stopped
	// queue must never attempt to send an outstanding result again.
	prog.deliveries.retain(|_, d| {
		d.waiting_for_evidence = false;
		d.delivered()
	});
}

#[cfg(test)]
pub(super) fn clear_on_stop(exec: &mut ItemExecution) {
	let mut prog = super::ItemExecutionProgress::from_execution(exec);
	clear_progress_on_stop(&mut prog);
	prog.apply_to(exec);
}

/// Surfaces a non-sensitive delivery wait/blocker summary in Graph View without
/// exposing private `delivery_ref` IDs, operation keys, or notice payloads.
pub(super) fn annotate_summary(exec: &ItemExecution, entry: &mut ManifestEntry) {
	if entry.wait_reason.is_some() {
		return;
	}
	let has_waiting = !exec.pending_notices.is_empty()
		|| !exec.files.is_empty()
		|| exec.deliveries.values().any(|d| !d.delivered());
	if !has_waiting {
		return;
	}
	let blocked = exec
		.history
		.iter()
		.rev()
		.find(|e| e.operation == "delivery_blocked")
		.and_then(|e| e.reason.as_deref());
	entry.wait_reason = Some(
		match blocked {
			Some(BLOCKER_ENDED) => "Recipient Run ended",
			Some(BLOCKER_MISSING) => "Recipient seat is absent",
			Some(BLOCKER_DENIED) => "Recipient lacks read permission",
			Some(BLOCKER_NOT_IN_TOPOLOGY) => "Recipient is absent from item Topology",
			Some(BLOCKER_CLOSING) => "Waiting for recipient Run to finish",
			Some(BLOCKER_AWAITING_RUN) | Some(BLOCKER_GRANT_PENDING) => "Waiting for recipient Run",
			Some(BLOCKER_LEASED) => "Waiting for recipient input ledger",
			Some(BLOCKER_LEDGER_REJECTED) => "Delivery held pending recipient recovery",
			Some(BLOCKER_NOT_RESENDABLE) => "Result cannot be sent safely",
			_ => "Waiting to deliver result to recipient",
		}
		.into(),
	);
}

#[derive(Default)]
struct LedgerIndex {
	by_task_message: BTreeSet<(Uuid, Uuid)>,
	by_item_key: BTreeMap<String, BTreeSet<Uuid>>,
}

impl LedgerIndex {
	async fn load(
		tx: &mut dyn TransactionExecutor,
		queue: &str,
		items: &[&str],
		extra_messages: &[Uuid],
	) -> Result<Self> {
		if items.is_empty() && extra_messages.is_empty() {
			return Ok(Self::default());
		}
		let mut key_cond = Condition::any();
		let requested: BTreeSet<&str> = items.iter().copied().collect();
		for &item in &requested {
			let prefix = format!("{TEAM_NOTICE_PREFIX}queue:{queue}:{item}:")
				.replace('\\', "\\\\")
				.replace('_', "\\_")
				.replace('%', "\\%");
			key_cond = key_cond
				.add(Expr::col(("run_inputs", "idempotency_key")).like(format!("{prefix}%")));
		}
		if !extra_messages.is_empty() {
			key_cond = key_cond.add(
				Expr::col(("run_inputs", "message_id"))
					.is_in(extra_messages.iter().copied().map(Expr::value)),
			);
		}
		let sql = Query::select()
			.column(("task_executions", "task_id"))
			.column(("run_inputs", "message_id"))
			.column(("run_inputs", "idempotency_key"))
			.from(Alias::new("run_inputs"))
			.inner_join(
				Alias::new("task_executions"),
				Expr::col(("task_executions", "id")).equals(("run_inputs", "run_id")),
			)
			.cond_where(key_cond)
			.to_string(PostgresQueryBuilder);
		let rows = native::query(&sql).fetch_all(&mut *tx).await?;
		let mut index = Self::default();
		let queue_prefix = format!("{TEAM_NOTICE_PREFIX}queue:{queue}:");
		for row in rows {
			let task_id: Uuid = row.try_get("task_id")?;

			let message_id: Option<Uuid> = row.try_get("message_id")?;
			let key: Option<String> = row.try_get("idempotency_key")?;
			if let Some(message) = message_id {
				index.by_task_message.insert((task_id, message));
			}
			// Only the old queue:<queue>:<item>:<notice index> keys
			// count as legacy proof. A prefix match can select another item.
			if message_id.is_some()
				&& let Some(rest) = key.as_deref().and_then(|k| k.strip_prefix(&queue_prefix))
				&& let Some((item, index_text)) = rest.rsplit_once(':')
				&& requested.contains(item)
				&& index_text
					.parse::<usize>()
					.is_ok_and(|n| n.to_string() == index_text)
			{
				index
					.by_item_key
					.entry(item.to_owned())
					.or_default()
					.insert(task_id);
			}
		}
		Ok(index)
	}

	fn has_member(&self, task: Uuid, message: Uuid) -> bool {
		self.by_task_message.contains(&(task, message))
	}

	fn has_legacy_item_task(&self, item: &str, task: Option<Uuid>) -> bool {
		let Some(rows) = self.by_item_key.get(item) else {
			return false;
		};
		match task {
			Some(expected) => rows.contains(&expected),
			None => false,
		}
	}
}

/// Checks directly in `run_inputs` whether a `Destination::Member` delivery
/// reached the target Task's ledger.
pub(super) async fn ledger_has_member_delivery(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	message: Uuid,
) -> Result<bool> {
	let exists: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::val(1))
			.from(Alias::new("run_inputs"))
			.inner_join(
				Alias::new("task_executions"),
				Expr::col(("task_executions", "id")).equals(("run_inputs", "run_id")),
			)
			.and_where(Expr::col(("task_executions", "task_id")).eq(Expr::value(task)))
			.and_where(Expr::col(("run_inputs", "message_id")).eq(Expr::value(message)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(exists.is_some())
}

pub(super) struct VerifiedItemDeliveries {
	pub deliveries: Vec<Delivery>,
	pub outstanding: Vec<Value>,
	pub all_verified: bool,
}

fn legacy_deliver_recipients(exec: &ItemExecution) -> BTreeSet<String> {
	exec.history
		.iter()
		.filter(|e| e.operation == "deliver")
		.filter_map(|e| e.to.clone())
		.collect()
}

/// Verifies every declared/recorded delivery of `item` independently against
/// `run_inputs` so topology events alone can never credit a delivery.
pub(super) async fn verified_item_deliveries(
	tx: &mut dyn TransactionExecutor,
	state: &Saved,
	queue: &str,
	item: &str,
	exec: &ItemExecution,
) -> Result<VerifiedItemDeliveries> {
	let mut messages = Vec::new();
	for d in exec.deliveries.values() {
		if let Destination::Member { message, .. } = d.destination {
			messages.push(message);
		}
	}
	let keys = [item];
	let legacy = if exec.deliveries.is_empty() {
		&keys[..]
	} else {
		&[]
	};
	let ledger = LedgerIndex::load(tx, queue, legacy, &messages).await?;
	verify_item_against_ledger(state, queue, item, exec, &ledger)
}

fn verify_item_against_ledger(
	state: &Saved,
	queue: &str,
	item: &str,
	exec: &ItemExecution,
	ledger: &LedgerIndex,
) -> Result<VerifiedItemDeliveries> {
	let mut deliveries = Vec::with_capacity(exec.deliveries.len());
	let mut outstanding = Vec::new();
	let mut all_verified = true;

	let blocker_for = |recipient: &str| {
		exec.history
			.iter()
			.rev()
			.find(|e| e.operation == "delivery_blocked" && e.to.as_deref() == Some(recipient))
			.and_then(|e| e.reason.clone())
	};

	for d in exec.deliveries.values() {
		match &d.destination {
			Destination::Waiting => {
				all_verified = false;
				let mut held = d.clone();
				held.destination = Destination::Waiting;
				deliveries.push(held);
				outstanding.push(json!({
					"recipient": d.recipient,
					"reason": blocker_for(&d.recipient).unwrap_or_else(|| "pending_delivery".into()),
				}));
			}
			Destination::Member { task, message } => {
				if ledger.has_member(*task, *message) {
					deliveries.push(d.clone());
				} else {
					all_verified = false;
					let mut unverified = d.clone();
					unverified.destination = Destination::Waiting;
					deliveries.push(unverified);
					outstanding.push(json!({
						"recipient": d.recipient,
						"reason": blocker_for(&d.recipient).unwrap_or_else(|| "missing_ledger_delivery".into()),
					}));
				}
			}
			Destination::Node { delivered, .. } => {
				if *delivered {
					deliveries.push(d.clone());
				} else {
					all_verified = false;
					let mut unverified = d.clone();
					unverified.destination = Destination::Waiting;
					deliveries.push(unverified);
					outstanding.push(json!({
						"recipient": d.recipient,
						"reason": blocker_for(&d.recipient).unwrap_or_else(|| "pending_node_delivery".into()),
					}));
				}
			}
			Destination::Queue { queue: target, .. } => {
				if state.runtime.queues.contains_key(target) {
					deliveries.push(d.clone());
				} else {
					all_verified = false;
					let mut unverified = d.clone();
					unverified.destination = Destination::Waiting;
					deliveries.push(unverified);
					outstanding.push(json!({
						"recipient": d.recipient,
						"reason": "missing_target_queue",
					}));
				}
			}
		}
	}

	// Cover completed items holding notices/attachments or legacy `"deliver"` events
	// that were never materialized into `exec.deliveries`.
	let known: BTreeSet<_> = exec
		.deliveries
		.values()
		.map(|d| d.recipient.as_str())
		.collect();
	let mut legacy_or_held = BTreeSet::new();
	for notice in &exec.pending_notices {
		if let Some(r) = &notice.recipient
			&& !known.contains(r.as_str())
		{
			legacy_or_held.insert(r.clone());
		}
	}
	for r in exec.files.keys() {
		if !known.contains(r.as_str()) {
			legacy_or_held.insert(r.clone());
		}
	}
	if exec.phase == ItemPhase::Completed && exec.deliveries.is_empty() {
		for r in legacy_deliver_recipients(exec) {
			if !known.contains(r.as_str()) {
				legacy_or_held.insert(r);
			}
		}
	}
	for recipient in legacy_or_held {
		let member_task = seat_member(&state.runtime, &recipient).map(|m| m.task);
		let pending_held = exec
			.pending_notices
			.iter()
			.any(|n| n.recipient.as_deref() == Some(recipient.as_str()))
			|| exec.files.contains_key(&recipient);
		if !pending_held && ledger.has_legacy_item_task(item, member_task) {
			continue;
		}
		all_verified = false;
		deliveries.push(Delivery::legacy(
			recipient.clone(),
			deliveries::legacy_requests(exec, &recipient),
		));
		outstanding.push(json!({
			"recipient": recipient,
			"reason": blocker_for(&recipient).unwrap_or_else(|| {
				if pending_held {
					"pending_delivery".into()
				} else {
					"missing_ledger_delivery".into()
				}
			}),
		}));
	}

	// Untargeted Conductor pending notice still keeps item unverified.
	if exec.pending_notices.iter().any(|n| n.recipient.is_none()) {
		all_verified = false;
		outstanding.push(json!({
			"recipient": Value::Null,
			"reason": "pending_conductor_notice",
		}));
	}

	let _ = queue;
	Ok(VerifiedItemDeliveries {
		deliveries,
		outstanding,
		all_verified,
	})
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecipientIntervention {
	marker: String,
	kind: InterventionKind,
	origin: aidash_domain::ControlSource,
	protection: Protection,
	resolvers: Vec<aidash_domain::intervention::Resolver>,
	summary: Option<InterventionSummary>,
	input_admission: &'static str,
}

enum RecipientCheck {
	Ready {
		task_id: Uuid,
		thread_id: Uuid,
		run: Box<Run>,
		intervention: Option<RecipientIntervention>,
	},
	Hold {
		code: &'static str,
		notify_conductor: bool,
		intervention: Option<RecipientIntervention>,
	},
}

/// Classifies recipient input admission exclusively through PR 2's six-axis
/// typed contracts (ADR 0227 §2, §6). Locally paused Runs return `Ok(())`
/// (`InputAdmission::Accept`, preserving ADR 0118) and are never classified
/// as `BLOCKER_ENDED`.
pub(super) fn classify_recipient_admission(
	run: &Run,
	task_terminal: bool,
) -> std::result::Result<(), &'static str> {
	match run.input_admission(
		task_terminal,
		run.ledger_worker_ready,
		run.lease_owner.is_some(),
	) {
		InputAdmission::Accept => Ok(()),
		InputAdmission::Defer(InputDeferral::UnfencedWorkerLease) => Err(BLOCKER_LEASED),
		InputAdmission::Refuse(
			InputRefusal::TaskTerminal
			| InputRefusal::RunTerminal
			| InputRefusal::CancelRequested
			| InputRefusal::FailureDelivery,
		) => Err(BLOCKER_ENDED),
		InputAdmission::Refuse(InputRefusal::Finalizing | InputRefusal::SettleWait) => {
			Err(BLOCKER_CLOSING)
		}
	}
}

fn classify_recipient_intervention(
	run: &Run,
	open_intervention: Option<&InterventionSummary>,
	tenant_deletion: Option<Uuid>,
	input_admission: &'static str,
) -> Option<RecipientIntervention> {
	let progress = derive_progress(
		&run.state,
		&run.recovery,
		run.control,
		run.control_source,
		tenant_deletion,
		open_intervention.map(|s| s.kind),
		ProgressContext::default(),
	);
	match progress {
		ProgressContract::NeedsIntervention {
			kind,
			origin,
			protection,
			resolvers,
		} => {
			let marker = match open_intervention {
				Some(summary) => format!("intervention:{}", summary.intervention_id),
				None => {
					let label = serde_json::to_value(kind)
						.ok()
						.and_then(|v| v.as_str().map(str::to_owned))
						.unwrap_or_else(|| "paused".into());
					format!("paused:{}:{label}", run.id)
				}
			};
			Some(RecipientIntervention {
				marker,
				kind,
				origin,
				protection,
				resolvers,
				summary: open_intervention.cloned(),
				input_admission,
			})
		}
		_ => None,
	}
}

async fn read_tenant_deletion_marker(
	tx: &mut dyn TransactionExecutor,
	run_id: Uuid,
) -> Result<Option<Uuid>> {
	let raw: Option<Option<String>> = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("pending->>'tenant_deletion'"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(raw
		.flatten()
		.and_then(|value| Uuid::parse_str(value.trim()).ok()))
}

fn seat_member<'a>(runtime: &'a teams::Runtime, who: &str) -> Option<&'a teams::Member> {
	runtime
		.members
		.get(who)
		.or_else(|| runtime.draining_members.get(who))
}

fn is_declared_seat(state: &Saved, queue_name: &str, item_id: &str, who: &str) -> bool {
	let doc = state
		.runtime
		.queues
		.get(queue_name)
		.and_then(|q| q.executions.get(item_id))
		.and_then(ItemExecution::pinned_document)
		.unwrap_or(&state.document);
	doc.participants.iter().any(|p| p.id() == who)
}

async fn has_execution_grant(tx: &mut dyn TransactionExecutor, run_id: Uuid) -> Result<bool> {
	let found: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::val(1))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(found.is_some())
}

/// Everything that one delivery gives its recipient. All of it is checked with the
/// recipient's current rights before any of it is sent.
struct Contents<'a> {
	/// The items whose results are in it, each with its queue.
	items: BTreeSet<(String, String)>,
	files: Vec<Exchange>,
	/// A stored message that goes again, with the Run that produced it.
	message: Option<(&'a aidash_domain::Message, &'a [Uuid])>,
	/// Whether all of it is on record. What is not cannot be checked.
	complete: bool,
}

impl Contents<'_> {
	fn of_item(queue: &str, item: &str, files: Vec<Exchange>) -> Self {
		Self {
			items: BTreeSet::from([(queue.to_owned(), item.to_owned())]),
			files,
			message: None,
			complete: true,
		}
	}

	/// Adds the items of `results`, which the host recorded as part of this delivery.
	fn add_results(&mut self, runtime: &teams::Runtime, results: impl IntoIterator<Item = Uuid>) {
		for result in results {
			match deliveries::locate(runtime, result) {
				Some((queue, item, _)) => {
					self.items.insert((queue.to_owned(), item.to_owned()));
				}
				None => self.complete = false,
			}
		}
	}
}

/// What a notice of an item brings to its recipient, from the host's own records. The
/// text of a notice can quote any reference, so nothing is taken from it.
struct Carried {
	/// A join can release results of other items into the same notice.
	results: BTreeSet<Uuid>,
	files: Vec<Exchange>,
	/// Whether the host knows what each piece is that the notice names.
	complete: bool,
}

impl Carried {
	fn of_notice(state: &Saved, queue: &str, item: &str, who: &str, pieces: &[u64]) -> Self {
		let work = &state.runtime.work;
		let exec = state
			.runtime
			.queues
			.get(queue)
			.and_then(|q| q.executions.get(item));
		// The seat can have ended the work since the notice was held back, and then only
		// the record of the notice knows it.
		let held = work.contents_of(who, pieces);
		let recorded = |piece: u64| {
			let known = &exec?.held_pieces;
			let found = known.iter().find(|h| h.piece == piece && h.seat == who);
			found.map(|h| h.content)
		};
		let mut results = BTreeSet::new();
		let mut complete = true;
		for &piece in pieces {
			let known = [held.get(&piece).copied(), recorded(piece)];
			complete &= known.iter().any(Option::is_some);
			for content in known.into_iter().flatten() {
				match content {
					PieceContent::Result(result) => {
						results.insert(result);
					}
					PieceContent::NoResult => {}
				}
			}
		}
		let Some(exec) = exec else {
			return Self {
				results,
				files: Vec::new(),
				complete,
			};
		};
		if pieces.is_empty() {
			// The host's own words about the item stand for what nothing else will carry.
			let unsent = work.unsent_results(who);
			results.extend(
				exec.deliveries
					.iter()
					.filter(|(id, d)| d.recipient == who && unbound(d) && !unsent.contains(*id))
					.map(|(&id, _)| id),
			);
		}
		let task = seat_member(&state.runtime, who).map(|member| member.task);
		let files = if files_follow(exec, who, task, |id, d| unbound(d) && results.contains(id)) {
			exec.files.get(who).cloned().unwrap_or_default()
		} else {
			Vec::new()
		};
		Self {
			results,
			files,
			complete,
		}
	}

	fn contents(&self, state: &Saved, queue: &str, item: &str) -> Contents<'static> {
		let mut contents = Contents::of_item(queue, item, self.files.clone());
		contents.add_results(&state.runtime, self.results.iter().copied());
		contents.complete &= self.complete;
		contents
	}
}

/// No message has carried this result yet.
fn unbound(delivery: &Delivery) -> bool {
	delivery.destination == Destination::Waiting && delivery.lost_message.is_none()
}

/// Whether the files that a completed item holds for `who` can go to `task` now. Its
/// recipient decides on a result together with its files, so they go to the Task that has
/// all of the item's results, or that gets the rest with this delivery (`arrives`).
fn files_follow(
	exec: &ItemExecution,
	who: &str,
	task: Option<Uuid>,
	arrives: impl Fn(&Uuid, &Delivery) -> bool,
) -> bool {
	exec.phase != ItemPhase::Completed
		|| exec
			.deliveries
			.iter()
			.filter(|(_, d)| d.recipient == who)
			.all(|(id, d)| {
				arrives(id, d)
					|| match &d.destination {
						Destination::Waiting => false,
						Destination::Member { task: at, .. } => Some(*at) == task,
						Destination::Queue { .. } | Destination::Node { .. } => true,
					}
			})
}

async fn verify_recipient_permissions(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	contents: &Contents<'_>,
	run: &Run,
) -> Result<Option<&'static str>> {
	let mut proof_threads = BTreeSet::from([run.thread_id]);
	for (queue, item) in &contents.items {
		let Some(q) = state.runtime.queues.get(queue) else {
			return Ok(Some(BLOCKER_DENIED));
		};
		proof_threads.extend(
			deliveries::collect_proof_threads(&mut **tx, q, &[item.as_str()], Some(&state.runtime))
				.await?,
		);
	}
	proof_threads.extend(contents.files.iter().map(|exchange| exchange.thread));
	proof_threads.extend(contents.message.map(|(message, _)| message.thread_id));
	match super::recipient::Recipient::Proof(tx)
		.bind_with_threads(store, run, &proof_threads)
		.await
	{
		Ok(Some(mut reader)) => {
			let check = check_recipient(&mut reader, state, contents, run)
				.await
				.map_err(|error| reader.named(error));
			reader.finish_borrow().await?;
			return check;
		}
		Ok(None) | Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {}
		Err(err) => return Err(err),
	}
	Ok(Some(if has_execution_grant(&mut **tx, run.id).await? {
		BLOCKER_GRANT_PENDING
	} else {
		BLOCKER_DENIED
	}))
}

async fn check_recipient(
	reader: &mut Access,
	state: &Saved,
	contents: &Contents<'_>,
	run: &Run,
) -> Result<Option<&'static str>> {
	for (queue, item) in &contents.items {
		let Some(q) = state.runtime.queues.get(queue) else {
			return Ok(Some(BLOCKER_DENIED));
		};
		let ctx =
			deliveries::proof_context(reader, q, &[item.as_str()], Some(&state.runtime)).await?;
		let prev = std::mem::replace(&mut reader.context, ctx);
		let item_ok = deliveries::visible(reader, q, item).await;
		reader.context = prev;
		if !item_ok? {
			return Ok(Some(BLOCKER_DENIED));
		}
	}
	for exchange in &contents.files {
		let attached = ChannelAttachment::objects()
			.filter(ChannelAttachment::field_thread_id().eq(exchange.thread))
			.filter(ChannelAttachment::field_message_key().eq(Some(exchange.source)))
			.all_with_executor(&mut **reader.tx)
			.await
			.map_err(FrameworkError::from)?;
		if attached.is_empty() {
			return Ok(Some(BLOCKER_DENIED));
		}
		let msg = Message::objects()
			.filter(Message::field_id().eq(exchange.source))
			.all_with_executor(&mut **reader.tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		let Some(msg) = msg else {
			// The proof and the writer now see the same pending Messages.
			return Ok(Some(BLOCKER_DENIED));
		};
		let contract: aidash_domain::Message = msg.into();
		if !can_read_message(reader, run, &contract, &[exchange.publisher]).await? {
			return Ok(Some(BLOCKER_DENIED));
		}
	}
	// Attachments are shown with their message, so this check covers them too.
	if let Some((message, producer)) = contents.message
		&& !can_read_message(reader, run, message, producer).await?
	{
		return Ok(Some(BLOCKER_DENIED));
	}
	Ok(None)
}

/// Whether `run` may read `message` now, and everything that its producer read. The Read
/// Recheck of the Run asks the same of each of its inputs (ADR 0221).
async fn can_read_message(
	reader: &mut Access,
	run: &Run,
	message: &aidash_domain::Message,
	producers: &[Uuid],
) -> Result<bool> {
	let mut proof_threads = teams::delivery_proof_threads(reader, message.thread_id).await?;
	if let Some(existing) = reader.context["subnode_read_threads"].as_array() {
		proof_threads.extend(
			existing
				.iter()
				.filter_map(|id| Uuid::parse_str(id.as_str()?).ok()),
		);
	}
	let saved_ctx = std::mem::replace(
		&mut reader.context,
		json!({
			"thread_id": run.thread_id,
			"task_id": run.task_id,
			"subnode_read_threads": proof_threads,
		}),
	);
	let check: Result<bool> = async {
		let thread = reader.thread(message.thread_id).await?;
		if !reader.decide(&thread, "thread.read").await? || !reader.message_visible(message).await?
		{
			return Ok(false);
		}
		for &producer in producers {
			if producer != run.id && !reader.run_reads_visible(producer).await? {
				return Ok(false);
			}
		}
		Ok(true)
	}
	.await;
	reader.context = saved_ctx;
	match check.map_err(|error| reader.named(error)) {
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => Ok(false),
		other => other,
	}
}

async fn inspect_recipient(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	who: &str,
	contents: &Contents<'_>,
) -> Result<RecipientCheck> {
	if !contents.complete {
		return Ok(RecipientCheck::Hold {
			code: BLOCKER_NOT_RESENDABLE,
			notify_conductor: true,
			intervention: None,
		});
	}
	if !contents
		.items
		.iter()
		.all(|(queue, item)| is_declared_seat(state, queue, item, who))
	{
		return Ok(RecipientCheck::Hold {
			code: BLOCKER_NOT_IN_TOPOLOGY,
			notify_conductor: true,
			intervention: None,
		});
	}
	let Some(member) = seat_member(&state.runtime, who).cloned() else {
		return Ok(RecipientCheck::Hold {
			code: BLOCKER_MISSING,
			notify_conductor: true,
			intervention: None,
		});
	};
	let task = match goals::task(&mut **tx, member.task, false).await {
		Ok(task) => task,
		Err(Error::NotFound(_)) => {
			return Ok(RecipientCheck::Hold {
				code: BLOCKER_ENDED,
				notify_conductor: true,
				intervention: None,
			});
		}
		Err(err) => return Err(err),
	};
	if task.status.is_terminal() {
		return Ok(RecipientCheck::Hold {
			code: BLOCKER_ENDED,
			notify_conductor: true,
			intervention: None,
		});
	}
	let Some(run_id) = member.run else {
		return Ok(RecipientCheck::Hold {
			code: BLOCKER_AWAITING_RUN,
			notify_conductor: false,
			intervention: None,
		});
	};
	let run = match RunInput::read_run(&mut **tx, run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => {
			return Ok(RecipientCheck::Hold {
				code: BLOCKER_ENDED,
				notify_conductor: true,
				intervention: None,
			});
		}
		Err(err) => return Err(err),
	};
	if let Err(code) = classify_recipient_admission(&run, task.status.is_terminal()) {
		return Ok(RecipientCheck::Hold {
			code,
			notify_conductor: code != BLOCKER_LEASED,
			intervention: None,
		});
	}
	// Verify recipient authority (AuthorizationBundles 140 .. AuthorizationThreads 1570)
	// before inspecting RunInterventions (1815) and publishing the notice (AdvisoryRunInput
	// 2035 .. RunInboxHeads 3500) (ADR 0256).
	let permission_blocker = verify_recipient_permissions(store, tx, state, contents, &run).await?;
	let open_intervention =
		crate::apps::execution::repositories::interventions::summaries(&mut **tx, &[run.id])
			.await?
			.remove(&run.id);
	let tenant_deletion = read_tenant_deletion_marker(&mut **tx, run.id).await?;
	let admission_label = match permission_blocker {
		Some(BLOCKER_DENIED) => "refuse",
		Some(_) => "defer",
		None => "accept",
	};
	let intervention = classify_recipient_intervention(
		&run,
		open_intervention.as_ref(),
		tenant_deletion,
		admission_label,
	);
	if let Some(denied_or_pending) = permission_blocker {
		return Ok(RecipientCheck::Hold {
			code: denied_or_pending,
			notify_conductor: denied_or_pending == BLOCKER_DENIED,
			intervention,
		});
	}
	Ok(RecipientCheck::Ready {
		task_id: member.task,
		thread_id: task.thread_id,
		run: Box::new(run),
		intervention,
	})
}

fn push_unique_event(
	prog: &mut super::ItemExecutionProgress,
	operation: &str,
	to: Option<&str>,
	error: Option<&str>,
) -> bool {
	let already = prog.history.iter().rev().any(|e| {
		e.operation == operation
			&& e.to.as_deref() == to
			&& (error.is_none() || e.reason.as_deref() == error)
	});
	if already {
		return false;
	}
	super::push_progress_event(
		prog,
		operation,
		None,
		to.map(str::to_owned),
		None,
		None,
		None,
		error.map(str::to_owned),
	);
	true
}

fn hold_pending_notice(
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	recipient: Option<&str>,
	messages: &[NoticeText],
	pieces: &[u64],
	blocker: &'static str,
) -> bool {
	let held: Vec<HeldPiece> = recipient
		.into_iter()
		.flat_map(|who| {
			let contents = state.runtime.work.contents_of(who, pieces);
			contents.into_iter().map(|(piece, content)| HeldPiece {
				seat: who.to_owned(),
				piece,
				content,
			})
		})
		.collect();
	let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) else {
		return false;
	};
	queue_rt
		.update_progress(item_id, |prog| {
			let mut changed = false;
			if !prog.pending_notices.iter().any(|p| {
				p.recipient.as_deref() == recipient && p.messages == messages && p.pieces == pieces
			}) {
				prog.pending_notices.push(PendingItemNotice {
					recipient: recipient.map(str::to_owned),
					messages: messages.to_vec(),
					pieces: pieces.to_vec(),
				});
				changed = true;
			}
			for piece in held {
				// The first record stays: a message takes the result from the work.
				if !prog
					.held_pieces
					.iter()
					.any(|h| h.piece == piece.piece && h.seat == piece.seat)
				{
					prog.held_pieces.push(piece);
					changed = true;
				}
			}
			for d in prog.deliveries.values_mut() {
				if recipient.is_some_and(|who| d.recipient == who)
					&& !d.delivered()
					&& !d.waiting_for_evidence
				{
					d.waiting_for_evidence = true;
					changed = true;
				}
			}
			if recipient.is_some() {
				changed |= push_unique_event(prog, "delivery_blocked", recipient, Some(blocker));
			}
			changed
		})
		.unwrap_or(false)
}

fn remove_pending_notice(
	prog: &mut super::ItemExecutionProgress,
	recipient: Option<&str>,
	messages: &[NoticeText],
	pieces: &[u64],
) {
	prog.held_pieces
		.retain(|h| recipient != Some(h.seat.as_str()) || !pieces.contains(&h.piece));
	let before = prog.pending_notices.len();
	prog.pending_notices.retain(|p| {
		!(p.recipient.as_deref() == recipient && p.messages == messages && p.pieces == pieces)
	});
	// A notice that names its work never stands for another one, and no other notice
	// stands for it.
	if prog.pending_notices.len() == before
		&& pieces.is_empty()
		&& let Some(who) = recipient
	{
		prog.pending_notices
			.retain(|p| p.recipient.as_deref() != Some(who) || !p.pieces.is_empty());
	}
}

/// Computes a global-key-conflict-safe notice idempotency key.
/// `messages.idempotency_key` has a global uniqueness constraint across threads,
/// so switching to a replacement member's thread or retrying content that
/// differs from an earlier partial/legacy write uses a deterministic suffix.
async fn resolve_notice_key(
	tx: &mut dyn TransactionExecutor,
	base_key: &str,
	thread_id: Uuid,
	content: &str,
	task_id: Uuid,
	run_id: Uuid,
) -> Result<String> {
	let existing = Message::objects()
		.filter(Message::field_idempotency_key().eq(Some(base_key.to_owned())))
		.all_with_executor(&mut *tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();
	let Some(prev) = existing else {
		return Ok(base_key.to_owned());
	};
	if prev.thread_id() == thread_id
		&& prev.sender == "system"
		&& prev.content == content
		&& prev.run_id.is_none()
	{
		return Ok(base_key.to_owned());
	}
	let digest = Uuid::new_v5(&thread_id, content.as_bytes());
	Ok(format!("{base_key}:task:{task_id}:run:{run_id}:{digest}"))
}

async fn notify_conductor_blocker(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	queue_name: &str,
	item_id: Option<&str>,
	recipient: Option<&str>,
	code: &str,
) -> Result<()> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	let scope = match item_id {
		Some(item) => format!("{queue_name}:{item}"),
		None => format!("{queue_name}:wave"),
	};
	let who = recipient.unwrap_or("conductor");
	let key = format!(
		"{TEAM_NOTICE_PREFIX}delivery-blocked:{scope}:{who}:{code}:c{conductor}:r{}",
		state.revision
	);
	let already: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::val(1))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(conductor)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key.clone())))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if already.is_some() {
		return Ok(());
	}
	let notice: [NoticeText; 1] = [QueueNotice::DeliveryBlocked {
		queue: queue_name.to_owned(),
		item: item_id.map(str::to_owned),
		recipient: recipient.map(str::to_owned),
		blocker: code.to_owned(),
	}
	.into()];
	tx.savepoint("wq_outbox_blocker").await?;
	let outcome = notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await;
	match outcome {
		Ok(()) => {
			tx.release_savepoint("wq_outbox_blocker").await?;
			Ok(())
		}
		Err(err) if batch::requires_rollback(&err) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_blocker").await;
			Err(err)
		}
		Err(_) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_blocker").await;
			Ok(())
		}
	}
}

/// Notifies the Conductor once when a Collector recipient enters an Intervention
/// (separating processing progress from `InputAdmission::Accept`, ADR 0227 §6).
async fn notify_conductor_intervention_once(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	queue_name: &str,
	item_id: Option<&str>,
	recipient: &str,
	info: &RecipientIntervention,
) -> Result<()> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	let key = format!(
		"{TEAM_NOTICE_PREFIX}collector-intervention:{queue_name}:{recipient}:{}:c{conductor}",
		info.marker
	);
	let already: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::val(1))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(conductor)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key.clone())))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if already.is_some() {
		return Ok(());
	}
	let fields = json!({
		"queue": queue_name,
		"item_id": item_id,
		"recipient": recipient,
		"intervention_kind": info.kind,
		"origin": info.origin,
		"protection": info.protection,
		"resolvers": info.resolvers,
		"intervention": info.summary,
		"input_admission": info.input_admission,
	});
	let notice: [NoticeText; 1] = [QueueNotice::CollectorIntervention { fields }.into()];
	tx.savepoint("wq_outbox_intervention").await?;
	let outcome = notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await;
	match outcome {
		Ok(()) => {
			tx.release_savepoint("wq_outbox_intervention").await?;
			Ok(())
		}
		Err(err) if batch::requires_rollback(&err) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_intervention").await;
			Err(err)
		}
		Err(_) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_intervention").await;
			Ok(())
		}
	}
}

#[derive(Clone, Copy)]
struct DeliveryScope<'a> {
	root_thread_id: Uuid,
	queue_name: &'a str,
	item_id: Option<&'a str>,
}

struct MemberTarget {
	task_id: Uuid,
	thread_id: Uuid,
	run_id: Uuid,
	producer: Option<Uuid>,
	carried: Carried,
}

async fn deliver_member_notice_with_attachments(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	target_scope: DeliveryScope<'_>,
	notice: Notice,
	base_key: &str,
	member: MemberTarget,
) -> Result<Uuid> {
	let content = render_texts(&notice.messages);
	let key = resolve_notice_key(
		&mut **tx,
		base_key,
		member.thread_id,
		&content,
		member.task_id,
		member.run_id,
	)
	.await?;
	let who = notice
		.recipient
		.clone()
		.ok_or_else(|| Error::Invalid("missing member recipient".into()))?;
	let Carried {
		results,
		files,
		complete,
	} = member.carried;

	// An External Agent seat gets a message for each author, and each one binds its own
	// results. In every other case there is one message, and the record of the notice
	// also has the results of work that the seat ended while the notice was held back.
	let bound_by_part = files::is_external_seat(&state.document, &who)
		&& state.runtime.work.holds_any(&who, &notice.pieces);
	// A part of the notice can be bound before a later part fails. Its results must not
	// stay taken from the work, or the held notice would name them as other work.
	let prior = (
		state.state.clone(),
		state.runtime.work.clone(),
		state.runtime.queues.clone(),
	);
	tx.savepoint("wq_outbox_deliver").await?;
	let attempt = async {
		for exchange in &files {
			files::deliver(store, tx, member.run_id, exchange, state.cause()).await?;
		}
		teams::deliver_queue_notice(store, tx, state, notice, key.clone(), member.producer).await?;
		Ok::<_, Error>(())
	}
	.await;
	match attempt {
		Ok(()) => {
			tx.release_savepoint("wq_outbox_deliver").await?;
			if let Some(item) = target_scope.item_id {
				if let Some(queue_rt) = state.runtime.queues.get_mut(target_scope.queue_name) {
					queue_rt.update_progress(item, |prog| mark_files_sent(prog, &who, &files));
				}
				if !bound_by_part {
					deliveries::bind_results(
						&mut state.runtime,
						&who,
						results,
						complete,
						Destination::Member {
							task: member.task_id,
							message: Message::keyed_id(member.thread_id, &key),
						},
					);
				}
			}
			Ok(Message::keyed_id(member.thread_id, &key))
		}
		Err(err) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_deliver").await;
			(state.state, state.runtime.work, state.runtime.queues) = prior;
			Err(err)
		}
	}
}

/// Moves the files in `sent` from the held ones of `who` to the delivered ones.
fn mark_files_sent(prog: &mut super::ItemExecutionProgress, who: &str, sent: &[Exchange]) {
	if sent.is_empty() {
		return;
	}
	if let Some(held) = prog.files.get_mut(who) {
		held.retain(|exchange| !sent.contains(exchange));
		if held.is_empty() {
			prog.files.remove(who);
		}
	}
	prog.delivered_files
		.entry(who.to_owned())
		.or_default()
		.extend_from_slice(sent);
}

/// Message idempotency keys are unique across Threads, while queue and item
/// names are local to a Card (#1569). Member notices resolve collisions in
/// `resolve_notice_key`; Conductor and Node notices carry the Card instead,
/// in the `item_notice_key` layout.
fn card_notice_key(card: Uuid, key: &str) -> String {
	match key.strip_prefix(TEAM_NOTICE_PREFIX) {
		Some(rest) => match rest.strip_prefix("queue:") {
			Some(scoped) => format!("{TEAM_NOTICE_PREFIX}queue:{card}:{scoped}"),
			None => format!("{TEAM_NOTICE_PREFIX}{card}:{rest}"),
		},
		None => format!("{card}:{key}"),
	}
}

async fn try_deliver_conductor_notice(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	notice: Notice,
	base_key: &str,
	producer: Option<Uuid>,
) -> Result<Option<&'static str>> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(Some(BLOCKER_MISSING));
	};
	let run = match RunInput::read_run(&mut **tx, conductor).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(Some(BLOCKER_ENDED)),
		Err(err) => return Err(err),
	};
	if let Err(code) = classify_recipient_admission(&run, false) {
		return Ok(Some(code));
	}
	let prior = state.state.clone();
	tx.savepoint("wq_outbox_conductor").await?;
	let res = teams::deliver_queue_notice(
		store,
		tx,
		state,
		notice,
		card_notice_key(root_thread_id, base_key),
		producer,
	)
	.await;
	match res {
		Ok(()) => {
			tx.release_savepoint("wq_outbox_conductor").await?;
			Ok(None)
		}
		Err(err) if batch::requires_rollback(&err) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_conductor").await;
			state.state = prior;
			Err(err)
		}
		Err(_) => {
			let _ = tx.rollback_to_savepoint("wq_outbox_conductor").await;
			state.state = prior;
			Ok(Some(BLOCKER_LEDGER_REJECTED))
		}
	}
}

fn is_node_participant(state: &Saved, who: &str) -> bool {
	state
		.document
		.participants
		.iter()
		.any(|p| matches!(p, Participant::Node { id, .. } if id == who))
}

async fn item_already_delivered_in_ledger(
	tx: &mut dyn TransactionExecutor,
	state: &Saved,
	queue_name: &str,
	item_id: &str,
	who: &str,
) -> Result<bool> {
	let Some(exec) = state
		.runtime
		.queues
		.get(queue_name)
		.and_then(|q| q.executions.get(item_id))
	else {
		return Ok(false);
	};
	let matching: Vec<_> = exec
		.deliveries
		.values()
		.filter(|d| d.recipient == who)
		.collect();
	if matching.is_empty() || exec.files.contains_key(who) {
		return Ok(false);
	}
	for d in matching {
		match &d.destination {
			Destination::Member { task, message } => {
				if !ledger_has_member_delivery(&mut *tx, *task, *message).await? {
					return Ok(false);
				}
			}
			_ => return Ok(false),
		}
	}
	Ok(true)
}

async fn process_one_item_notice(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	delivery_scope: DeliveryScope<'_>,
	notice: Notice,
	base_key: &str,
) -> Result<bool> {
	let root_thread_id = delivery_scope.root_thread_id;
	let queue_name = delivery_scope.queue_name;
	let item_id = delivery_scope
		.item_id
		.ok_or_else(|| Error::Invalid("missing item_id".into()))?;
	let producer = super::item_producer_run(state, queue_name, item_id);
	let Some(who) = notice.recipient.clone() else {
		let messages = notice.messages.clone();
		let pieces = notice.pieces.clone();
		return match try_deliver_conductor_notice(
			store,
			tx,
			state,
			root_thread_id,
			notice,
			base_key,
			producer,
		)
		.await?
		{
			None => {
				if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
					queue_rt.update_progress(item_id, |prog| {
						remove_pending_notice(prog, None, &messages, &pieces);
						push_unique_event(prog, "deliver", None, None);
					});
				}
				Ok(true)
			}
			Some(blocker) => {
				let changed = hold_pending_notice(
					state, queue_name, item_id, None, &messages, &pieces, blocker,
				);
				Ok(changed)
			}
		};
	};

	if is_node_participant(state, &who) {
		let prior = state.state.clone();
		tx.savepoint("wq_outbox_node").await?;
		let res = teams::deliver_queue_notice(
			store,
			tx,
			state,
			notice,
			card_notice_key(root_thread_id, base_key),
			producer,
		)
		.await;
		return match res {
			Ok(()) => {
				tx.release_savepoint("wq_outbox_node").await?;
				Ok(true)
			}
			Err(err) => {
				let _ = tx.rollback_to_savepoint("wq_outbox_node").await;
				state.state = prior;
				Err(err)
			}
		};
	}

	let carried = Carried::of_notice(state, queue_name, item_id, &who, &notice.pieces);
	// Never deliver a duplicate when the ledger already confirms all deliveries for `who`.
	// The notice can also carry a result of another item, other work, or a piece that is
	// not on record, and that confirms none of them.
	if carried.results.len() == notice.pieces.len()
		&& carried.results.iter().all(|&result| {
			deliveries::locate(&state.runtime, result).is_some_and(|(_, _, d)| d.delivered())
		}) && item_already_delivered_in_ledger(&mut **tx, state, queue_name, item_id, &who).await?
	{
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			queue_rt.update_progress(item_id, |prog| {
				remove_pending_notice(prog, Some(&who), &notice.messages, &notice.pieces);
				push_unique_event(prog, "deliver", Some(&who), None);
			});
		}
		return Ok(true);
	}

	let contents = carried.contents(state, queue_name, item_id);
	match inspect_recipient(store, tx, state, &who, &contents).await? {
		RecipientCheck::Ready {
			task_id,
			thread_id,
			run,
			intervention,
		} => {
			let messages = notice.messages.clone();
			let pieces = notice.pieces.clone();
			match deliver_member_notice_with_attachments(
				store,
				tx,
				state,
				delivery_scope,
				notice,
				base_key,
				MemberTarget {
					task_id,
					thread_id,
					run_id: run.id,
					producer,
					carried,
				},
			)
			.await
			{
				Ok(_) => {
					if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
						queue_rt.update_progress(item_id, |prog| {
							remove_pending_notice(prog, Some(&who), &messages, &pieces);
							push_unique_event(prog, "deliver", Some(&who), None);
							if let Some(info) = &intervention {
								push_unique_event(
									prog,
									"recipient_intervention",
									Some(&who),
									Some(&info.marker),
								);
							}
						});
					}
					if let Some(info) = &intervention {
						notify_conductor_intervention_once(
							store,
							tx,
							state,
							queue_name,
							Some(item_id),
							&who,
							info,
						)
						.await?;
					}
					Ok(true)
				}
				Err(err) if batch::requires_rollback(&err) => Err(err),
				Err(_) => {
					let changed = hold_pending_notice(
						state,
						queue_name,
						item_id,
						Some(&who),
						&messages,
						&pieces,
						BLOCKER_LEDGER_REJECTED,
					);
					notify_conductor_blocker(
						store,
						tx,
						state,
						queue_name,
						Some(item_id),
						Some(&who),
						BLOCKER_LEDGER_REJECTED,
					)
					.await?;
					Ok(changed)
				}
			}
		}
		RecipientCheck::Hold {
			code,
			notify_conductor,
			intervention,
		} => {
			let changed = hold_pending_notice(
				state,
				queue_name,
				item_id,
				Some(&who),
				&notice.messages,
				&notice.pieces,
				code,
			);
			if let Some(info) = &intervention {
				notify_conductor_intervention_once(
					store,
					tx,
					state,
					queue_name,
					Some(item_id),
					&who,
					info,
				)
				.await?;
			}
			if notify_conductor {
				notify_conductor_blocker(
					store,
					tx,
					state,
					queue_name,
					Some(item_id),
					Some(&who),
					code,
				)
				.await?;
			}
			Ok(changed)
		}
	}
}

/// Delivers held external item notices through `run_inputs` verification, or
/// retains them cleanly in `exec.pending_notices` / `exec.files` / `Destination::Waiting`
/// when the recipient is unavailable, closing, terminal, or denied permissions.
pub(super) fn deliver_or_defer_item_notices<'a>(
	store: &'a Store,
	tx: &'a mut native::Transaction,
	state: &'a mut Saved,
	root_thread_id: Uuid,
	queue_name: &'a str,
	item_id: &'a str,
	notices: Vec<Notice>,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(deliver_or_defer_item_notices_inner(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		notices,
	))
}

async fn deliver_or_defer_item_notices_inner(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	notices: Vec<Notice>,
) -> Result<()> {
	let q_members = queued_member_ids(&state.runtime);
	for (index, notice) in notices.into_iter().enumerate() {
		if notice
			.recipient
			.as_deref()
			.is_some_and(|r| q_members.contains(r))
		{
			continue;
		}
		let key = format!("{TEAM_NOTICE_PREFIX}queue:{queue_name}:{item_id}:{index}");
		let _ = process_one_item_notice(
			store,
			tx,
			state,
			DeliveryScope {
				root_thread_id,
				queue_name,
				item_id: Some(item_id),
			},
			notice,
			&key,
		)
		.await?;
	}
	Ok(())
}

/// Delivers queue/wave-level `pass.notices` for non-queue recipients safely via
/// savepoints, deferring into `exec.pending_notices` when `item_id` has an
/// `ItemExecution` or surfacing a blocker notice to Conductor otherwise.
pub(super) fn deliver_or_defer_pass_notices<'a>(
	store: &'a Store,
	tx: &'a mut native::Transaction,
	state: &'a mut Saved,
	root_thread_id: Uuid,
	queue_name: &'a str,
	item_id: &'a str,
	notices: Vec<Notice>,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(deliver_or_defer_pass_notices_inner(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		notices,
	))
}

async fn deliver_or_defer_pass_notices_inner(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	notices: Vec<Notice>,
) -> Result<()> {
	let q_members = queued_member_ids(&state.runtime);
	let has_exec = state
		.runtime
		.queues
		.get(queue_name)
		.and_then(|q| q.executions.get(item_id))
		.is_some();
	for (index, notice) in notices.into_iter().enumerate() {
		if notice
			.recipient
			.as_deref()
			.is_some_and(|r| q_members.contains(r))
		{
			continue;
		}
		if notice.recipient.is_none() && state.runtime.conductor.is_none() {
			continue;
		}
		let base_key = format!("{TEAM_NOTICE_PREFIX}queue:{queue_name}:{item_id}:{index}");
		if has_exec {
			let _ = process_one_item_notice(
				store,
				tx,
				state,
				DeliveryScope {
					root_thread_id,
					queue_name,
					item_id: Some(item_id),
				},
				notice,
				&base_key,
			)
			.await?;
			continue;
		}
		let producer = super::item_producer_run(state, queue_name, item_id);
		let Some(who) = notice.recipient.clone() else {
			let _ = try_deliver_conductor_notice(
				store,
				tx,
				state,
				root_thread_id,
				notice,
				&base_key,
				producer,
			)
			.await?;
			continue;
		};
		if is_node_participant(state, &who) {
			let prior = state.state.clone();
			tx.savepoint("wq_outbox_node").await?;
			let key = card_notice_key(root_thread_id, &base_key);
			match teams::deliver_queue_notice(store, tx, state, notice, key, producer).await {
				Ok(()) => tx.release_savepoint("wq_outbox_node").await?,
				Err(err) => {
					let _ = tx.rollback_to_savepoint("wq_outbox_node").await;
					state.state = prior;
					return Err(err);
				}
			}
			continue;
		}
		let carried = Carried::of_notice(state, queue_name, item_id, &who, &notice.pieces);
		let contents = carried.contents(state, queue_name, item_id);
		match inspect_recipient(store, tx, state, &who, &contents).await? {
			RecipientCheck::Ready {
				task_id,
				thread_id,
				run,
				intervention,
			} => {
				match deliver_member_notice_with_attachments(
					store,
					tx,
					state,
					DeliveryScope {
						root_thread_id,
						queue_name,
						item_id: None,
					},
					notice,
					&base_key,
					MemberTarget {
						task_id,
						thread_id,
						run_id: run.id,
						producer,
						carried,
					},
				)
				.await
				{
					Ok(_) => {
						if let Some(info) = &intervention {
							notify_conductor_intervention_once(
								store,
								tx,
								state,
								queue_name,
								Some(item_id),
								&who,
								info,
							)
							.await?;
						}
					}
					Err(err) if batch::requires_rollback(&err) => return Err(err),
					Err(_) => {
						notify_conductor_blocker(
							store,
							tx,
							state,
							queue_name,
							Some(item_id),
							Some(&who),
							BLOCKER_LEDGER_REJECTED,
						)
						.await?;
					}
				}
			}
			RecipientCheck::Hold {
				code,
				notify_conductor,
				intervention,
			} => {
				if let Some(info) = &intervention {
					notify_conductor_intervention_once(
						store,
						tx,
						state,
						queue_name,
						Some(item_id),
						&who,
						info,
					)
					.await?;
				}
				if notify_conductor {
					notify_conductor_blocker(
						store,
						tx,
						state,
						queue_name,
						Some(item_id),
						Some(&who),
						code,
					)
					.await?;
				}
			}
		}
	}
	Ok(())
}

/// An item key is local to a Task Thread. A matching key in another Card
/// is never evidence for this delivery.
async fn legacy_recovery_body(
	tx: &mut dyn TransactionExecutor,
	attempts: u32,
	source_task: Option<Uuid>,
	delivery_id: Uuid,
) -> Result<Option<NoticeText>> {
	let Some(task) = source_task else {
		return Ok(None);
	};
	let key = super::item_completion_key(task, attempts);
	let message = native::query_as::<(String, serde_json::Value)>(
		&Query::select()
			.column(("messages", "content"))
			.expr_as(
				Expr::cust("COALESCE(messages.completion -> 'report', '[]'::jsonb)"),
				Alias::new("report"),
			)
			.from(Alias::new("messages"))
			.inner_join(
				Alias::new("tasks"),
				Expr::col(("messages", "thread_id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.and_where(Expr::col(("messages", "idempotency_key")).eq(key))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["content", "report"])
	.fetch_optional(&mut *tx)
	.await?;
	let Some((words, report)) = message else {
		return Ok(None);
	};
	let report: Vec<CompletionNotice> = serde_json::from_value(report)?;
	Ok(Some(NoticeText::Work {
		aidash: std::iter::once(HostNotice::Team(TeamNotice::ResultReference {
			delivery: delivery_id,
		}))
		.chain(report.into_iter().map(HostNotice::Completion))
		.collect(),
		words: vec![aidash_domain::agent_result::Said {
			exchange: None,
			producers: Vec::new(),
			by: aidash_domain::agent_result::Writer::Agent,
			text: words,
		}],
	}))
}

/// The results of an item that `recipient` did not get, each with the message that
/// carried it. A result without a message has not been sent yet.
fn missing_deliveries(
	exec: &ItemExecution,
	prog: &mut super::ItemExecutionProgress,
	recipient: &str,
	expected_task: Option<Uuid>,
	ledger: &LedgerIndex,
	item_id: &str,
) -> Vec<(Uuid, Option<Uuid>)> {
	if prog.deliveries.values().any(|d| d.recipient == recipient) {
		// Files of a delivered result wait for a seat that has another Task now. Only the
		// Task that has a result can decide on it, so both go to the new one together.
		let moved = prog.files.contains_key(recipient)
			&& prog
				.deliveries
				.values()
				.filter(|d| d.recipient == recipient)
				.all(Delivery::delivered);
		return prog
			.deliveries
			.iter()
			.filter(|(_, d)| d.recipient == recipient)
			.filter_map(|(&id, d)| match &d.destination {
				Destination::Waiting => Some((id, d.lost_message)),
				Destination::Member { task, message }
					if !ledger.has_member(*task, *message)
						|| (moved && expected_task.is_some_and(|now| now != *task)) =>
				{
					Some((id, Some(*message)))
				}
				_ => None,
			})
			.collect();
	}
	if legacy_deliver_recipients(exec).contains(recipient)
		&& (prog.files.contains_key(recipient)
			|| !ledger.has_legacy_item_task(item_id, expected_task))
	{
		let id = Uuid::new_v4();
		let mut delivery = Delivery::legacy(
			recipient.to_owned(),
			deliveries::legacy_requests(exec, recipient),
		);
		delivery.waiting_for_evidence = true;
		prog.deliveries.insert(id, delivery);
		return vec![(id, None)];
	}
	Vec::new()
}

/// The completion summary of an item stands for its result only when nothing records
/// who wrote the result, and when there is no other result it could be mixed up with.
fn summary_is_the_result(exec: &ItemExecution) -> bool {
	exec.output_sources.is_empty() && exec.deliveries.len() <= 1
}

/// The results that `message` carried, by queue and item. A message can carry results of
/// several items when they waited at the same join.
fn carried_results(runtime: &teams::Runtime, message: Uuid) -> Vec<(String, String, Vec<Uuid>)> {
	let mut carried = Vec::new();
	for (queue, q) in &runtime.queues {
		for (item, exec) in &q.executions {
			let results: Vec<Uuid> = exec
				.deliveries
				.iter()
				.filter(|(_, d)| {
					d.lost_message == Some(message)
						|| matches!(d.destination, Destination::Member { message: sent, .. } if sent == message)
				})
				.map(|(&id, _)| id)
				.collect();
			if !results.is_empty() {
				carried.push((queue.clone(), item.clone(), results));
			}
		}
	}
	carried
}

/// The text of a stored message without the host's own list of its files at the end. `None`
/// when that list is not the one of `files`, so that a file of the message is missing.
fn text_before_files<'a>(
	key: &str,
	content: &'a str,
	files: &[ChannelAttachment],
) -> Option<&'a str> {
	if key.ends_with(TEAM_FILE_EXCHANGE_SUFFIX) {
		content.strip_suffix(teams::exchange_summary(files, |file| file.id).as_str())
	} else {
		Some(content)
	}
}

/// The key and the text of a copy of a message for `run`. The copies of its `files` have
/// new IDs, so the host's own list after `body` is written again for them. `None` when
/// `body` names one of the files itself.
fn copy_for_run(
	key: &str,
	body: &str,
	files: &[ChannelAttachment],
	run: Uuid,
) -> Option<(String, String)> {
	if files.iter().any(|file| body.contains(&file.id.to_string())) {
		return None;
	}
	Some(match key.strip_suffix(TEAM_FILE_EXCHANGE_SUFFIX) {
		Some(base) => {
			let key = format!("{base}:run:{run}{TEAM_FILE_EXCHANGE_SUFFIX}");
			let list = teams::exchange_summary(files, |file| {
				ChannelAttachment::exchanged_id(file.id, &key)
			});
			let text = format!("{body}{list}");
			(key, text)
		}
		None => (format!("{key}:run:{run}"), body.to_owned()),
	})
}

/// Records why `who` does not get the results of an item, and tells the Conductor.
#[allow(clippy::too_many_arguments)]
async fn report_held(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	who: &str,
	code: &'static str,
	notify_conductor: bool,
) -> Result<bool> {
	let changed = state
		.runtime
		.queues
		.get_mut(queue_name)
		.and_then(|queue_rt| {
			queue_rt.update_progress(item_id, |prog| {
				push_unique_event(prog, "delivery_blocked", Some(who), Some(code))
			})
		})
		.unwrap_or(false);
	if notify_conductor {
		notify_conductor_blocker(store, tx, state, queue_name, Some(item_id), Some(who), code)
			.await?;
	}
	Ok(changed)
}

/// Sends `message` again to `who`, which no input of the seat shows. The stored message has
/// the text, the author, the Ask and the files, so nothing is taken from the summary of an
/// item or from another result. The text cannot be divided: every result, item and file that
/// belongs to it is checked first, and either all of its results are delivered or none.
/// `None` when the message does not exist any more.
async fn resend_message(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	ledger: &mut LedgerIndex,
	who: &str,
	message: Uuid,
) -> Result<Option<bool>> {
	let Some((original, publication, mut authors)) = Message::published(&mut **tx, message).await?
	else {
		return Ok(None);
	};
	let Some(key) = original.idempotency_key.clone() else {
		return Ok(None);
	};
	let carried = carried_results(&state.runtime, message);
	// The files of an item are messages of their own. An External Agent seat has a message
	// for each author, and the files of another author belong to another message.
	let by_author = files::is_external_seat(&state.document, who);
	authors.extend(publication.producer);
	let own = |exchange: &&Exchange| !by_author || authors.contains(&exchange.publisher);
	let task = seat_member(&state.runtime, who).map(|member| member.task);
	let mut contents = Contents {
		items: BTreeSet::new(),
		files: Vec::new(),
		message: Some((&original, &authors)),
		complete: true,
	};
	// The files that each item still holds and that this delivery brings, too.
	let mut held_files = Vec::with_capacity(carried.len());
	for (queue, item, results) in &carried {
		let exec = &state.runtime.queues[queue].executions[item];
		let sent = exec.delivered_files.get(who).into_iter().flatten();
		contents.files.extend(sent.filter(own).cloned());
		let held: Vec<Exchange> = if files_follow(exec, who, task, |id, _| results.contains(id)) {
			let held = exec.files.get(who).into_iter().flatten();
			held.filter(own).cloned().collect()
		} else {
			Vec::new()
		};
		contents.files.extend_from_slice(&held);
		held_files.push(held);
		contents.items.insert((queue.clone(), item.clone()));
		for id in results {
			match &exec.deliveries[id].sent_with {
				Some(others) => contents.add_results(&state.runtime, others.iter().copied()),
				None => contents.complete = false,
			}
		}
	}
	// A stopped queue sends nothing any more and keeps its receipts as they are.
	contents.complete &= contents
		.items
		.iter()
		.all(|(queue, _)| !state.runtime.queues[queue].state.stopped);
	let attached = files::attached(tx, original.thread_id, original.id).await?;

	let (code, notify_conductor, held_intervention) = 'held: {
		let Some(body) = text_before_files(&key, &original.content, &attached) else {
			break 'held (BLOCKER_NOT_RESENDABLE, true, None);
		};
		let (task_id, thread_id, run, ready_intervention) =
			match inspect_recipient(store, tx, state, who, &contents).await? {
				RecipientCheck::Ready {
					task_id,
					thread_id,
					run,
					intervention,
				} => (task_id, thread_id, run, intervention),
				RecipientCheck::Hold {
					code,
					notify_conductor,
					intervention,
				} => break 'held (code, notify_conductor, intervention),
			};
		use aidash_domain::provenance::Audience;
		// A post on a Card link is for its whole Thread, so another Run there may have it.
		let same_reader = [Audience::Run(run.id), teams::card_link_audience(thread_id)]
			.contains(&publication.audience);
		let copy = if same_reader {
			None
		} else {
			match copy_for_run(&key, body, &attached, run.id) {
				Some(copy) => Some(copy),
				None => break 'held (BLOCKER_NOT_RESENDABLE, true, None),
			}
		};
		let receives_node_inputs =
			seat_member(&state.runtime, who).is_some_and(|m| m.receives_node_inputs);
		let prior = state.state.clone();
		tx.savepoint("wq_outbox_resend").await?;
		let attempt = async {
			for exchange in &contents.files {
				files::deliver(store, tx, run.id, exchange, state.cause()).await?;
			}
			let (sent, key) = match copy {
				None => (original.clone(), key),
				Some((key, text)) => {
					let publisher = match (original.run_id, publication.producer) {
						(Some(author), _) => Publisher::Run(author),
						(None, Some(author)) => Publisher::SystemRelay(author),
						(None, None) if !authors.is_empty() => Publisher::Combined(authors.clone()),
						(None, None) => Publisher::System,
					};
					let (copy, inserted) = Message::publish_message_keyed(
						&mut **tx,
						NewMessage {
							thread: thread_id,
							sender: &original.sender,
							content: &text,
							key: Some(&key),
							publisher,
							cause: state.cause(),
						},
						Audience::Run(run.id),
					)
					.await?;
					if inserted {
						ChannelAttachment::copy_exchange(&mut **tx, &attached, &copy, &key).await?;
					}
					(copy, key)
				}
			};
			super::admit_notice_message(store, &mut **tx, run.id, &sent, &key).await?;
			// An input with this key can only prove the message it is bound to.
			RunInput::bind_message(&mut **tx, run.id, &key, sent.id).await?;
			teams::wake(
				tx,
				state,
				who.to_owned(),
				None,
				receives_node_inputs,
				format!("wake-again:{key}"),
			)
			.await?;
			Ok::<_, Error>(sent.id)
		}
		.await;
		match attempt {
			Ok(sent) => {
				tx.release_savepoint("wq_outbox_resend").await?;
				for ((queue, item, results), held) in carried.iter().zip(&held_files) {
					if let Some(queue_rt) = state.runtime.queues.get_mut(queue) {
						queue_rt.update_progress(item, |prog| {
							for id in results {
								if let Some(d) = prog.deliveries.get_mut(id) {
									d.destination = Destination::Member {
										task: task_id,
										message: sent,
									};
									d.lost_message = None;
									d.waiting_for_evidence = false;
								}
							}
							mark_files_sent(prog, who, held);
							push_unique_event(prog, "deliver", Some(who), None);
							if let Some(info) = &ready_intervention {
								push_unique_event(
									prog,
									"recipient_intervention",
									Some(who),
									Some(&info.marker),
								);
							}
						});
					}
					if let Some(info) = &ready_intervention {
						notify_conductor_intervention_once(
							store,
							tx,
							state,
							queue,
							Some(item),
							who,
							info,
						)
						.await?;
					}
				}
				// The other items of this message come later in the same pass.
				ledger.by_task_message.insert((task_id, sent));
				return Ok(Some(true));
			}
			Err(err) => {
				let _ = tx.rollback_to_savepoint("wq_outbox_resend").await;
				state.state = prior;
				if batch::requires_rollback(&err) {
					return Err(err);
				}
				(BLOCKER_LEDGER_REJECTED, true, None)
			}
		}
	};
	// Each item resets its own results when its turn comes. The reason is recorded on all
	// of them, except on a queue that stopped and sends nothing any more.
	let mut changed = false;
	for (queue, item, _) in &carried {
		if state.runtime.queues[queue].state.stopped {
			continue;
		}
		if let Some(info) = &held_intervention {
			notify_conductor_intervention_once(store, tx, state, queue, Some(item), who, info)
				.await?;
		}
		changed |= report_held(store, tx, state, queue, item, who, code, notify_conductor).await?;
	}
	Ok(Some(changed))
}

/// Sends the files that an item still holds for `who` when the seat already has all of the
/// item's results, as after a join released a result through a notice of another item. The
/// results are proved by their own messages and are not sent again.
async fn send_held_files(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	who: &str,
) -> Result<bool> {
	let exec = &state.runtime.queues[queue_name].executions[item_id];
	{
		// Ends before the first await: its closure borrows `who`, and a future
		// that holds it cannot be shown `Send`.
		let mut results = exec
			.deliveries
			.values()
			.filter(|d| d.recipient == who)
			.peekable();
		if results.peek().is_none() || !results.all(Delivery::delivered) {
			return Ok(false);
		}
	}
	if let Some(member) = seat_member(&state.runtime, who)
		&& !files_follow(exec, who, Some(member.task), |_, _| false)
	{
		return Ok(false);
	}
	let files = exec.files.get(who).cloned().unwrap_or_default();
	let Some(first) = files.first().map(|exchange| exchange.source) else {
		return Ok(false);
	};
	let contents = Contents::of_item(queue_name, item_id, files);
	let (code, notify_conductor, held_intervention) =
		match inspect_recipient(store, tx, state, who, &contents).await? {
			RecipientCheck::Hold {
				code,
				notify_conductor,
				intervention,
			} => (code, notify_conductor, intervention),
			RecipientCheck::Ready {
				run, intervention, ..
			} => {
				let receives_node_inputs =
					seat_member(&state.runtime, who).is_some_and(|m| m.receives_node_inputs);
				let prior = state.state.clone();
				tx.savepoint("wq_outbox_files").await?;
				let attempt = async {
					for exchange in &contents.files {
						files::deliver(store, tx, run.id, exchange, state.cause()).await?;
					}
					teams::wake(
						tx,
						state,
						who.to_owned(),
						None,
						receives_node_inputs,
						format!("wake-files:{first}:{}", run.id),
					)
					.await?;
					Ok::<_, Error>(())
				}
				.await;
				match attempt {
					Ok(()) => {
						tx.release_savepoint("wq_outbox_files").await?;
						if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
							queue_rt.update_progress(item_id, |prog| {
								mark_files_sent(prog, who, &contents.files);
								push_unique_event(prog, "deliver", Some(who), None);
								if let Some(info) = &intervention {
									push_unique_event(
										prog,
										"recipient_intervention",
										Some(who),
										Some(&info.marker),
									);
								}
							});
						}
						if let Some(info) = &intervention {
							notify_conductor_intervention_once(
								store,
								tx,
								state,
								queue_name,
								Some(item_id),
								who,
								info,
							)
							.await?;
						}
						return Ok(true);
					}
					Err(err) => {
						let _ = tx.rollback_to_savepoint("wq_outbox_files").await;
						state.state = prior;
						if batch::requires_rollback(&err) {
							return Err(err);
						}
						(BLOCKER_LEDGER_REJECTED, true, None)
					}
				}
			}
		};
	if let Some(info) = &held_intervention {
		notify_conductor_intervention_once(store, tx, state, queue_name, Some(item_id), who, info)
			.await?;
	}
	report_held(
		store,
		tx,
		state,
		queue_name,
		item_id,
		who,
		code,
		notify_conductor,
	)
	.await
}

async fn recover_legacy_item(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	ledger: &mut LedgerIndex,
) -> Result<bool> {
	let q_members = queued_member_ids(&state.runtime);
	let (attempts, source_task, recipients, pending_already) = {
		let Some(q) = state.runtime.queues.get(queue_name) else {
			return Ok(false);
		};
		let Some(exec) = q.executions.get(item_id) else {
			return Ok(false);
		};
		if exec.phase != ItemPhase::Completed {
			return Ok(false);
		}
		let attempts = q.state.items.get(item_id).map_or(1, |r| r.attempts);
		let source_task = q.state.items.get(item_id).and_then(|r| r.child_task_id);
		let mut recipients = BTreeSet::new();
		for d in exec.deliveries.values() {
			recipients.insert(d.recipient.clone());
		}
		recipients.extend(exec.files.keys().cloned());
		if exec.deliveries.is_empty() {
			recipients.extend(legacy_deliver_recipients(exec));
		}
		let pending_already: BTreeSet<_> = exec
			.pending_notices
			.iter()
			.filter_map(|p| p.recipient.clone())
			.collect();
		(attempts, source_task, recipients, pending_already)
	};

	let mut changed = false;
	for recipient in recipients {
		if q_members.contains(&recipient) || pending_already.contains(&recipient) {
			continue;
		}
		let expected_task = seat_member(&state.runtime, &recipient).map(|m| m.task);
		let missing = {
			let Some(exec_ro) = state
				.runtime
				.queues
				.get(queue_name)
				.and_then(|q| q.executions.get(item_id))
				.cloned()
			else {
				continue;
			};
			let Some((found, added)) =
				state
					.runtime
					.queues
					.get_mut(queue_name)
					.and_then(|queue_rt| {
						queue_rt.update_progress(item_id, |prog| {
							let before = prog.deliveries.len();
							let found = missing_deliveries(
								&exec_ro,
								prog,
								&recipient,
								expected_task,
								ledger,
								item_id,
							);
							(found, prog.deliveries.len() != before)
						})
					})
			else {
				continue;
			};
			if added {
				changed = true;
			}
			found
		};
		let mut by_message = BTreeMap::<Option<Uuid>, Vec<Uuid>>::new();
		for (id, message) in missing {
			by_message.entry(message).or_default().push(id);
		}
		// Reset unverified Member bindings back to Waiting while holding in outbox so
		// independent verification never credits them prematurely.
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			changed |= queue_rt
				.update_progress(item_id, |prog| {
					let mut reset = false;
					for (message, ids) in &by_message {
						for id in ids {
							if let Some(d) = prog.deliveries.get_mut(id)
								&& matches!(d.destination, Destination::Member { .. })
							{
								d.destination = Destination::Waiting;
								d.lost_message = *message;
								d.waiting_for_evidence = true;
								reset = true;
							}
						}
					}
					reset
				})
				.unwrap_or(false);
		}
		let mut left = Vec::new();
		for (message, ids) in by_message {
			if let Some(message) = message
				&& let Some(sent) =
					resend_message(store, tx, state, ledger, &recipient, message).await?
			{
				changed |= sent;
			} else {
				left.extend(ids.into_iter().map(|id| (id, message)));
			}
		}
		if left.is_empty() {
			changed |= send_held_files(store, tx, state, queue_name, item_id, &recipient).await?;
			continue;
		}
		let legacy = state
			.runtime
			.queues
			.get(queue_name)
			.and_then(|q| q.executions.get(item_id))
			.is_some_and(summary_is_the_result);
		// Without a message the result has not been sent yet, as for work at a join.
		let waiting = state.runtime.work.waiting_results(&recipient);
		let Some(&(delivery_id, _)) = left
			.iter()
			.find(|(id, message)| message.is_some() || (legacy && !waiting.contains(id)))
		else {
			continue;
		};
		let body = if legacy {
			legacy_recovery_body(&mut **tx, attempts, source_task, delivery_id).await?
		} else {
			None
		};
		let Some(body) = body else {
			notify_conductor_blocker(
				store,
				tx,
				state,
				queue_name,
				Some(item_id),
				Some(&recipient),
				"missing_item_completion",
			)
			.await?;
			continue;
		};
		state.runtime.work.forget_released_result(delivery_id);
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			queue_rt.update_progress(item_id, |prog| {
				if let Some(d) = prog.deliveries.get_mut(&delivery_id) {
					d.lost_message = None;
				}
			});
		}
		let key = format!("{TEAM_NOTICE_PREFIX}queue:{queue_name}:{item_id}:recover:{delivery_id}");
		let notice = Notice {
			recipient: Some(recipient),
			messages: vec![body],
			pieces: Vec::new(),
		};
		changed |= process_one_item_notice(
			store,
			tx,
			state,
			DeliveryScope {
				root_thread_id,
				queue_name,
				item_id: Some(item_id),
			},
			notice,
			&key,
		)
		.await?;
	}
	Ok(changed)
}

/// Reconciles all pending outbox notices, buffered attachments, and unverified
/// legacy deliveries across every queue in `state` when recipients recover,
/// bind new Runs, or get replaced.
pub(crate) fn reconcile<'a>(
	access: &'a mut Access,
	store: &'a Store,
	root_thread_id: Uuid,
	state: &'a mut Saved,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	Box::pin(reconcile_inner(access, store, root_thread_id, state))
}

async fn reconcile_inner(
	access: &mut Access,
	store: &Store,
	root_thread_id: Uuid,
	state: &mut Saved,
) -> Result<bool> {
	let mut changed = false;
	let queue_names: Vec<String> = state
		.runtime
		.queues
		.iter()
		.filter(|(_, queue)| !queue.state.stopped)
		.map(|(name, _)| name.clone())
		.collect();
	for queue_name in queue_names {
		let candidate_items: Vec<String> = state
			.runtime
			.queues
			.get(&queue_name)
			.map(|q| {
				q.executions
					.iter()
					.filter(|(_, exec)| {
						// A cancelled or failed item can still hold a notice
						// deferred while its recipient was unavailable (for
						// example a circuit breaker tripping while the
						// collector restarts). Nothing else retries it, and
						// `settled` waits on it, so reconcile it here too.
						(exec.phase.is_terminal() && !exec.pending_notices.is_empty())
							|| (exec.phase == ItemPhase::Completed
								&& (item_has_pending_delivery(exec)
									|| exec.deliveries.values().any(|d| {
										matches!(d.destination, Destination::Member { .. })
									}) || (exec.deliveries.is_empty()
									&& !legacy_deliver_recipients(exec).is_empty())))
					})
					.map(|(id, _)| id.clone())
					.collect()
			})
			.unwrap_or_default();
		if candidate_items.is_empty() {
			continue;
		}
		for item_id in &candidate_items {
			let pending: Vec<PendingItemNotice> = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.executions.get(item_id))
				.map(|e| e.pending_notices.clone())
				.unwrap_or_default();
			for (idx, item_notice) in pending.into_iter().enumerate() {
				let key = format!(
					"{TEAM_NOTICE_PREFIX}queue:{queue_name}:{item_id}:outbox:{idx}:{}",
					item_notice.recipient.as_deref().unwrap_or("conductor")
				);
				let notice = Notice {
					recipient: item_notice.recipient,
					messages: item_notice.messages,
					pieces: item_notice.pieces,
				};
				changed |= process_one_item_notice(
					store,
					access.tx.native_mut(),
					state,
					DeliveryScope {
						root_thread_id,
						queue_name: &queue_name,
						item_id: Some(item_id),
					},
					notice,
					&key,
				)
				.await?;
			}
		}

		// Load ledger after pending-notice reconciliation so newly bound
		// `Destination::Member` deliveries are recognized immediately. Legacy
		// reconstruction only applies to completed items.
		let item_refs: Vec<&str> = candidate_items
			.iter()
			.filter(|id| {
				let exec = &state.runtime.queues[&queue_name].executions[*id];
				exec.phase == ItemPhase::Completed && exec.deliveries.is_empty()
			})
			.map(String::as_str)
			.collect();
		let extra_msgs: Vec<Uuid> = state
			.runtime
			.queues
			.get(&queue_name)
			.map(|q| {
				candidate_items
					.iter()
					.filter_map(|id| q.executions.get(id))
					.flat_map(|e| e.deliveries.values())
					.filter_map(|d| match d.destination {
						Destination::Member { message, .. } => Some(message),
						_ => None,
					})
					.collect()
			})
			.unwrap_or_default();
		let mut ledger =
			LedgerIndex::load(&mut **access.tx, &queue_name, &item_refs, &extra_msgs).await?;

		for item_id in &candidate_items {
			changed |= recover_legacy_item(
				store,
				access.tx.native_mut(),
				state,
				root_thread_id,
				&queue_name,
				item_id,
				&mut ledger,
			)
			.await?;
		}
	}

	Ok(changed)
}

/// Finds active open Cards with terminal journal items that
/// have not yet been audited at their latest subnode journal sequence since
/// server start so legacy completed items missing a `run_inputs` row recover on
/// restart without scanning already-audited Cards on every tick.
pub(super) async fn legacy_recovery_cards(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	already_seen: &HashSet<Uuid>,
) -> Result<Vec<(Uuid, String, i64)>> {
	let sql = Query::select()
		.column(("threads", "id"))
		.column(("threads", "tenant"))
		.expr_as(
			Expr::subquery(
				Query::select()
					.column(Alias::new("sequence"))
					.from(Alias::new("subnode_journal_events"))
					.and_where(Expr::col("subnode").equals(("threads", "id")))
					.order_by(Alias::new("sequence"), Order::Desc)
					.limit(1)
					.to_owned(),
			),
			Alias::new("sequence"),
		)
		.from(Alias::new("threads"))
		.and_where(Expr::col(("threads", "deleted_at")).is_null())
		.and_where(Expr::col(("threads", "closed_at")).is_null())
		.and_where(Expr::col(("threads", "archived_at")).is_null())
		.and_where(Expr::exists(
			Query::select()
				.expr(Expr::value(1))
				.from(Alias::new("subnode_journal_items"))
				.and_where(Expr::col("subnode").eq(Expr::col(("threads", "id"))))
				.and_where(Expr::col("status").is_in([
					"completed",
					"failed",
					"cancelled",
					"fold_conflict",
				]))
				.to_owned(),
		))
		.and_where(
			Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("subnode_journal_items"))
					.and_where(Expr::col("subnode").eq(Expr::col(("threads", "id"))))
					.and_where(Expr::col("status").is_in(["pending", "running", "delivery_check"]))
					.to_owned(),
			)
			.not(),
		)
		.to_string(PostgresQueryBuilder);
	let rows = native::query(&sql)
		.fetch_all(store.pool.in_scope_with(outside, scope))
		.await?;
	let cache = legacy_recovery_cache()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let mut cards = Vec::new();
	for row in rows {
		let id: Uuid = row.try_get("id")?;
		if already_seen.contains(&id) {
			continue;
		}
		let seq: i64 = row.try_get("sequence")?;
		if cache.get(&id).copied() == Some(seq) {
			continue;
		}
		let tenant: String = row.try_get("tenant")?;
		cards.push((id, tenant, seq));
	}
	Ok(cards)
}

#[cfg(test)]
mod tests {
	use super::super::{WorkQueueRuntime, fixtures, settled};
	use super::*;
	use crate::database::fixture::AccessFixture as _;
	use crate::database::fixture::PoolFixture as _;

	/// A held result as Aidash labels it: the reference, then the words.
	fn referenced(delivery: Uuid, words: &str) -> NoticeText {
		NoticeText::Work {
			aidash: vec![aidash_domain::agent_result::HostNotice::Team(
				aidash_domain::agent_result::TeamNotice::ResultReference { delivery },
			)],
			words: vec![aidash_domain::agent_result::Said {
				exchange: None,
				producers: Vec::new(),
				by: aidash_domain::agent_result::Writer::Agent,
				text: words.into(),
			}],
		}
	}
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use aidash_domain::{
		FailureTarget, NewTask, RunState, ToolCallState, WaitingState,
		nodes::DeploymentId,
		qualified_agent,
		registry::EntityRef,
		run_state::{TerminalState, encode},
		subnodes::Allowance,
		topology::{
			ALL_PARTICIPANTS, QueueItemSpec, Topology, parse as parse_topology,
			team::QueuedSlot,
			work_queue::{
				DispatchAdmission, QueueItemStatus, WorkQueueState, delivery::DeliveryView,
			},
		},
	};
	use reinhardt::db::orm::execution::convert_values;
	use reinhardt::query::Func;
	use serde_json::json;

	fn test_member(task: Uuid, run: Option<Uuid>) -> teams::Member {
		teams::Member {
			task,
			run,
			pending: vec![],
			allowance: Allowance::default(),
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			receives_node_inputs: false,
			model: None,
			role_prompt: None,
			returned: false,
			external_agent: None,
		}
	}

	fn sample_exec_with_pending(recipient: &str) -> ItemExecution {
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["worker".to_owned()]));
		exec.phase = ItemPhase::Completed;
		exec.pending_notices.push(PendingItemNotice {
			recipient: Some(recipient.to_owned()),
			messages: vec![NoticeText::agent("delivery_ref: test\ndone")],
			pieces: Vec::new(),
		});
		let mut delivery = Delivery::legacy(recipient.to_owned(), None);
		delivery.waiting_for_evidence = true;
		exec.deliveries.insert(Uuid::new_v4(), delivery);
		exec
	}

	#[test]
	fn a_finished_item_keeps_its_queue_and_pinned_recipient_until_receipt() {
		use super::super::sync_queues;
		let doc = collector_topology();
		let mut saved = empty_saved(doc.clone(), None);
		let delivery = add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"wave",
			Uuid::new_v4(),
			"collector",
		);
		let mut removed = doc.clone();
		removed.load_balancing.retain(|q| q.queue != "pages");
		let mut other = doc.clone();
		let Participant::Agent { agent, .. } = other
			.participants
			.iter_mut()
			.find(|p| p.id() == "collector")
			.unwrap()
		else {
			panic!("expected a local collector");
		};
		*agent = "other@1.0.0".into();
		let mut changed_model = doc.clone();
		if let Participant::Agent { model, .. } = &mut changed_model.participants[2] {
			*model = Some("different-model".into());
		}
		// The same check protects the Conductor's preview.
		for changed in [&removed, &other, &changed_model] {
			let preview =
				super::super::super::migration::preview(Some(&saved), &json!({}), changed, vec![]);
			assert!(
				preview["violations"].to_string().contains("Work Queue"),
				"{preview}"
			);
			assert!(matches!(
				sync_queues(changed, &BTreeMap::new(), &mut saved.runtime),
				Err(Error::Conflict(_))
			));
			assert!(
				saved.runtime.queues["pages"].executions["p1"]
					.deliveries
					.contains_key(&delivery)
			);
		}
		// Editing the reason keeps the same recipient.
		let mut clarified = doc.clone();
		if let Participant::Agent { why, .. } = &mut clarified.participants[2] {
			*why = "Checks the page citations".into();
		}
		sync_queues(&clarified, &BTreeMap::new(), &mut saved.runtime).unwrap();
		let item = saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap();
		item.deliveries.get_mut(&delivery).unwrap().destination = Destination::Member {
			task: Uuid::new_v4(),
			message: Uuid::new_v4(),
		};
		sync_queues(&removed, &BTreeMap::new(), &mut saved.runtime).unwrap();
		assert!(!saved.runtime.queues.contains_key("pages"));
	}

	#[test]
	fn an_open_ask_keeps_its_original_expert_until_answered() {
		use super::super::{OpenRequest, OpenRequestKind, check_pinned_recipients};
		let mut doc = collector_topology();
		doc.threads[1]
			.ask
			.push(["worker".into(), "collector".into()]);
		let mut item = ItemExecution::new("p1", BTreeSet::from(["worker".into()]));
		item.phase = ItemPhase::Running;
		fixtures::start(&mut item, fixtures::pin(&doc));
		item.open_requests.push(OpenRequest {
			request_id: "page-one".into(),
			asker: "worker".into(),
			asker_task: Uuid::new_v4(),
			target: "collector".into(),
			thread: "collect_pages".into(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
		check_pinned_recipients(&doc, "pages", &item).unwrap();
		let mut removed = doc.clone();
		removed.participants.retain(|p| p.id() != "collector");
		assert!(matches!(
			check_pinned_recipients(&removed, "pages", &item),
			Err(Error::Conflict(_))
		));
		let mut changed = doc;
		if let Participant::Agent { agent, .. } = &mut changed.participants[2] {
			*agent = "other@1.0.0".into();
		}
		assert!(matches!(
			check_pinned_recipients(&changed, "pages", &item),
			Err(Error::Conflict(_))
		));
		item.open_requests.clear();
		check_pinned_recipients(&removed, "pages", &item).unwrap();
		// The Item can issue another Ask until it finishes.
		assert!(matches!(
			check_pinned_recipients(&changed, "pages", &item),
			Err(Error::Conflict(_))
		));
		item.phase = ItemPhase::Completed;
		check_pinned_recipients(&changed, "pages", &item).unwrap();
	}

	#[test]
	fn held_delivery_blocks_completion_keeps_seat_referenced_and_clears_on_stop() {
		let mut exec = sample_exec_with_pending("collector");
		assert!(item_has_pending_delivery(&exec));

		let mut referenced = BTreeSet::new();
		collect_pending_recipients(&exec, &mut referenced);
		assert!(referenced.contains("collector"));

		exec.push_event(
			"delivery_blocked",
			None,
			Some("collector".into()),
			None,
			None,
			None,
			Some(BLOCKER_ENDED.into()),
		);
		let mut state = WorkQueueState::new("pages", Some(1));
		state
			.enqueue_wave(
				"worker",
				Some("w1".into()),
				vec![QueueItemSpec {
					item_id: "p1".into(),
					instruction: "ocr".into(),
					inputs: vec![],
					completion_criteria: None,
					evidence_requirements: vec![],
				}],
			)
			.unwrap();
		let mut entry = state.summary().items.remove(0);
		annotate_summary(&exec, &mut entry);
		assert_eq!(entry.wait_reason.as_deref(), Some("Recipient Run ended"));
		assert_eq!(entry.deliveries, Vec::<DeliveryView>::new());

		let received = Uuid::new_v4();
		let mut prior = Delivery::legacy("other_seat".into(), None);
		prior.destination = Destination::Member {
			task: Uuid::new_v4(),
			message: Uuid::new_v4(),
		};
		exec.deliveries.insert(received, prior);
		clear_on_stop(&mut exec);
		assert_eq!(exec.deliveries.len(), 1);
		assert!(exec.deliveries[&received].delivered());
		assert!(!item_has_pending_delivery(&exec));
		assert!(exec.pending_notices.is_empty());
	}

	fn collector_topology() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits waves to queues"},
				{"id": "worker", "agent": "ocr@1.0.0", "why": "Processes pages"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects results"},
				{"id": "sibling_worker", "agent": "ocr@1.0.0", "why": "Processes sibling queue items"},
				{"id": "other_seat", "agent": "other@1.0.0", "why": "Collects sibling results"}
			],
			"threads": [
				{
					"id": "feed_pages",
					"participants": ["feeder", "worker"],
					"writers": ["feeder", "worker"],
					"ask": [],
					"pass": [["feeder", "worker"]],
					"why": "Feeder submits pages to worker"
				},
				{
					"id": "collect_pages",
					"participants": ["worker", "collector"],
					"writers": ["worker", "collector"],
					"ask": [],
					"pass": [["worker", "collector"]],
					"why": "Worker delivers page outputs to collector"
				},
				{
					"id": "feed_sibling",
					"participants": ["feeder", "sibling_worker"],
					"writers": ["feeder", "sibling_worker"],
					"ask": [],
					"pass": [["feeder", "sibling_worker"]],
					"why": "Feeder submits sibling items"
				},
				{
					"id": "collect_sibling",
					"participants": ["sibling_worker", "other_seat"],
					"writers": ["sibling_worker", "other_seat"],
					"ask": [],
					"pass": [["sibling_worker", "other_seat"]],
					"why": "Sibling worker delivers to other_seat"
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector", "other_seat"],
			"why_entry_exit": "Feeder starts work and each collector gathers its own queue.",
			"load_balancing": [
				{
					"queue": "pages",
					"members": ["worker"],
					"completion_criteria": "Process page and deliver to collector.",
					"why": "OCR queue"
				},
				{
					"queue": "sibling",
					"members": ["sibling_worker"],
					"completion_criteria": "Process sibling item and deliver to other_seat.",
					"why": "Isolated sibling queue"
				}
			]
		});
		parse_topology(&raw.to_string(), &ALL_PARTICIPANTS).expect("valid collector topology")
	}

	use crate::apps::identity::services::execution::conductor::registry_fixtures::test_entry as entry;

	#[derive(Clone, Copy)]
	enum SeedState {
		Live,
		Finalizing,
		TerminalFailed,
		CancelledControl,
		FailureDelivery,
	}

	struct OutboxFixture {
		_database: DatabaseFixture,
		store: Store,
		scope: TenancyScope,
		agent: crate::registry::Entry,
		agent_subject: String,
		identity: crate::authorization::identity::SubjectIdentity,
		card_id: Uuid,
	}

	impl OutboxFixture {
		async fn new(database: DatabaseFixture) -> Self {
			let store = Store::from_pool(
				database.connection.clone().into_postgres().unwrap(),
				DeploymentId::parse("aidash://journal").unwrap(),
			)
			.await
			.unwrap()
			.with_cache_salt(Some(
				aidash_integrations::inference::CacheSaltKeys::new(
					&[aidash_integrations::inference::CacheSaltKey {
						version: 1,
						secret: "fixture-cache-salt-secret".into(),
					}],
					1,
				)
				.unwrap(),
			));
			let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
			let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			let registry =
				crate::registry::Registry::new(store.pool.clone(), &store.deployment).unwrap();
			crate::database::test_root(async |outside| {
				registry
					.register(
						outside,
						&acme,
						entry(
							"model",
							"model",
							json!({
								"provider": "openai_compatible",
								"model_id": "fixture",
								"endpoint": "http://127.0.0.1:9999/v1",
								"context_window": 128000,
								"provider_max_output_tokens": 4096,
								"modalities": ["text"],
								"cost": {}
							}),
						),
					)
					.await
			})
			.await
			.unwrap();
			let agent = crate::database::test_root(async |outside| {
				registry
					.register(
						outside,
						&acme,
						entry(
							"agent",
							"worker",
							json!({
								"model": {"id": "model", "version": "1.0.0"},
								"instructions": "Work",
								"bindings": [],
								"remove_default": []
							}),
						),
					)
					.await
			})
			.await
			.unwrap();
			let node = crate::tenant_roots::default_node(&store, "acme").await;
			let agent_subject = qualified_agent(&node, &agent.id, &agent.version);
			let authorization = crate::authorization::Authorization {
				pool: store.pool.clone(),
			};
			let current = crate::database::test_root(async |outside| {
				authorization.snapshot(outside, "acme").await
			})
			.await
			.unwrap();
			let mut bundle = serde_json::to_value(&current.bundle).unwrap();
			bundle["subjects"][&agent_subject] = json!({"kind": "agent", "node": node.node});
			authorization
				.replace(
					"acme",
					current.revision,
					serde_json::from_value(bundle).unwrap(),
					"deployment_administrator",
				)
				.await
				.unwrap();

			let token = crate::database::test_root(async |outside| {
				authorization
					.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
					.await
			})
			.await
			.unwrap()
			.token;
			let crate::authorization::identity::Actor::Subject(identity) =
				crate::database::test_root(async |outside| {
					authorization.authenticate(outside, &token).await
				})
				.await
				.unwrap()
			else {
				panic!("expected subject credential");
			};
			let card_id = store
				.create_thread(&scope, "alice", "Card")
				.await
				.unwrap()
				.id;
			Self {
				_database: database,
				store,
				scope,
				agent,
				agent_subject,
				identity,
				card_id,
			}
		}

		async fn create_thread(&self, title: &str) -> Uuid {
			self.store
				.create_thread(&self.scope, "alice", title)
				.await
				.unwrap()
				.id
		}

		async fn seed_member_run(
			&self,
			thread_id: Uuid,
			title: &str,
			seed_state: SeedState,
		) -> (Uuid, Uuid) {
			let task = self
				.store
				.create_task(
					&self.scope,
					thread_id,
					&NewTask {
						task_model: None,
						title: title.into(),
						description: "member".into(),
						goal: None,
						requirements: json!({}),
						dependencies: vec![],
						parent_id: None,
					},
					"alice",
					None,
				)
				.await
				.unwrap();
			let run =
				crate::tenant_roots::local_run(&self.store, &self.scope, &task, &self.agent).await;
			let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
			crate::transactions::gate::read_in(&mut tx).await.unwrap();
			let (sql, values) = Query::insert()
				.into_table(Alias::new("authorization_execution"))
				.columns([
					Alias::new("run_id"),
					Alias::new("task_id"),
					Alias::new("thread_id"),
					Alias::new("tenant"),
					Alias::new("credential_id"),
					Alias::new("root_subject"),
					Alias::new("subject_chain"),
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(run.id))
						.expr(Expr::value(task.id))
						.expr(Expr::value(thread_id))
						.expr(Expr::value("acme"))
						.expr(Expr::value(self.identity.credential_id))
						.expr(Expr::value(&self.identity.subject))
						.expr(crate::database::text_array(vec![
							self.identity.subject.clone(),
							self.agent_subject.clone(),
						]))
						.to_owned(),
				)
				.build(PostgresQueryBuilder);
			tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
				.await
				.unwrap();

			match seed_state {
				SeedState::Live => {}
				SeedState::TerminalFailed => {
					let pending =
						encode(&RunState::Failed(TerminalState {}), &Default::default()).unwrap();
					crate::database::lock_order::execute_update_for_mode(
						&mut *tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(Alias::new("phase"), "FAILED")
								.value(Alias::new("pending"), pending)
								.and_where(Expr::col("id").eq(Expr::value(run.id)));
						},
					)
					.await
					.unwrap();
				}
				SeedState::CancelledControl => {
					crate::database::lock_order::execute_update_for_mode(
						&mut *tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(Alias::new("control"), "CANCELLED")
								.value_expr(
									Alias::new("control_source"),
									Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
								)
								.value_expr(
									Alias::new("control_revision"),
									Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
								)
								.and_where(Expr::col("id").eq(Expr::value(run.id)));
						},
					)
					.await
					.unwrap();
				}
				SeedState::Finalizing => {
					let tool_call = ToolCallState {
						finalizing: true,
						..Default::default()
					};
					let pending = encode(
						&RunState::ToolCall(Box::new(tool_call)),
						&Default::default(),
					)
					.unwrap();
					crate::database::lock_order::execute_update_for_mode(
						&mut *tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(Alias::new("phase"), "TOOL_CALL")
								.value(Alias::new("pending"), pending)
								.and_where(Expr::col("id").eq(Expr::value(run.id)));
						},
					)
					.await
					.unwrap();
				}
				SeedState::FailureDelivery => {
					let pending = encode(
						&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
							target: FailureTarget::Failed,
							wake_at: chrono::Utc::now(),
							last_delivery_error: None,
						})),
						&Default::default(),
					)
					.unwrap();
					crate::database::lock_order::execute_update_for_mode(
						&mut *tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(Alias::new("phase"), "WAITING")
								.value(Alias::new("pending"), pending)
								.and_where(Expr::col("id").eq(Expr::value(run.id)));
						},
					)
					.await
					.unwrap();
				}
			}
			tx.commit().await.unwrap();
			(task.id, run.id)
		}
	}

	fn empty_saved(doc: Topology, conductor: Option<Uuid>) -> Saved {
		let mut saved = Saved {
			document: doc,
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		saved.runtime.conductor = conductor;
		saved
	}

	fn add_completed_item(
		saved: &mut Saved,
		queue: &str,
		member: &str,
		item_id: &str,
		wave: &str,
		child_task: Uuid,
		recipient: &str,
	) -> Uuid {
		let doc = saved.document.clone();
		let q_rt = saved.runtime.queues.entry(queue.into()).or_insert_with(|| {
			let slot = QueuedSlot {
				queue: queue.into(),
				members: BTreeSet::from([member.into()]),
				entries: BTreeSet::from([member.into()]),
				exits: BTreeSet::from([member.into()]),
				upstream: BTreeSet::new(),
			};
			WorkQueueRuntime::new(queue, Some(1), slot)
		});
		q_rt.state
			.enqueue_wave(
				member,
				Some(wave.into()),
				vec![QueueItemSpec {
					item_id: item_id.into(),
					instruction: format!("process {item_id}"),
					inputs: vec![],
					completion_criteria: None,
					evidence_requirements: vec![],
				}],
			)
			.unwrap();
		assert_eq!(
			q_rt.state.next_dispatch_batch(DispatchAdmission {
				budget_refused: false,
				capacity_waiting: false,
				now: chrono::Utc::now(),
			}),
			[item_id]
		);
		q_rt.state.bind_child_task(item_id, child_task, None);
		q_rt.state.record_success(item_id, None, None);
		let delivery_id = Uuid::new_v4();
		let mut exec = ItemExecution::new(item_id, BTreeSet::from([member.into()]));
		exec.phase = ItemPhase::Completed;
		fixtures::start(&mut exec, fixtures::pin(&doc));
		exec.push_event("complete", None, None, None, None, None, None);
		exec.deliveries
			.insert(delivery_id, Delivery::legacy(recipient.into(), None));
		q_rt.executions.insert(item_id.into(), exec);
		delivery_id
	}

	async fn run_input_count(tx: &mut dyn TransactionExecutor, run_id: Uuid) -> i64 {
		native::query_scalar::<i64>(
			&Query::select()
				.expr(Func::count(Expr::col("seq").into()))
				.from(Alias::new("run_inputs"))
				.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(tx)
		.await
		.unwrap()
	}

	async fn drop_input(tx: &mut dyn TransactionExecutor, message: Uuid) {
		let (sql, values) = Query::delete()
			.from_table(Alias::new("run_inputs"))
			.and_where(Expr::col("message_id").eq(Expr::value(message)))
			.build(PostgresQueryBuilder);
		let deleted = tx.execute(&sql, convert_values(values)).await.unwrap();
		assert_eq!(deleted.rows_affected, 1);
	}

	/// `run` has the text of one result as an input, and `author` is its producer.
	async fn assert_resent(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		message: Uuid,
		author: Uuid,
		result: Uuid,
		text: &str,
	) {
		let content: String = native::query_scalar(
			&Query::select()
				.column("content")
				.from(Alias::new("run_inputs"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("message_id").eq(Expr::value(message)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		assert_eq!(content, referenced(result, text).render());
		let (_, publication, _) = Message::published(tx, message).await.unwrap().unwrap();
		assert_eq!(publication.producer, Some(author));
	}

	/// Deliver through the real ledger before the Collector places the result on hold.
	async fn held_result(fx: &OutboxFixture) -> (Saved, Uuid, Uuid, Uuid) {
		use aidash_domain::topology::work_queue::delivery::{Action, Decision, Reason};
		let thread = fx.create_thread("Collector").await;
		let (task, run) = fx
			.seed_member_run(thread, "collector", SeedState::Live)
			.await;
		let (item, _) = fx
			.seed_member_run(
				fx.create_thread("Item").await,
				"item",
				SeedState::TerminalFailed,
			)
			.await;
		let mut saved = empty_saved(collector_topology(), None);
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(task, Some(run)));
		let id = add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		deliver_or_defer_item_notices(
			&fx.store,
			&mut tx,
			&mut saved,
			fx.card_id,
			"pages",
			"p1",
			vec![Notice {
				recipient: Some("collector".into()),
				messages: vec![referenced(id, "page 1 done")],
				pieces: Vec::new(),
			}],
		)
		.await
		.unwrap();
		assert_eq!(run_input_count(&mut *tx, run).await, 1);
		tx.commit().await.unwrap();
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |progress| {
				let delivery = progress.deliveries.get_mut(&id).unwrap();
				delivery.requests = Some(BTreeSet::new());
				delivery
					.decide(
						0,
						Decision {
							decision: Action::Hold,
							reason: Some(Reason::Access),
							explanation: None,
						},
					)
					.unwrap();
			})
			.unwrap();
		(saved, run, thread, id)
	}

	/// Two exits of one item reach an External Agent seat as two messages. Each result
	/// is proved by its own message, so a lost one is seen and sent again.
	#[rstest::rstest]
	#[tokio::test]
	async fn results_of_two_authors_are_proved_by_their_own_messages(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let thread = fx.create_thread("Collector").await;
		let (task, run) = fx
			.seed_member_run(thread, "collector", SeedState::Live)
			.await;
		let item_thread = fx.create_thread("Item").await;
		let (item, first_author) = fx
			.seed_member_run(item_thread, "first", SeedState::TerminalFailed)
			.await;
		let thread = fx.create_thread("Second").await;
		let (_, second_author) = fx
			.seed_member_run(thread, "second", SeedState::TerminalFailed)
			.await;
		let mut doc = collector_topology();
		*doc.participants
			.iter_mut()
			.find(|seat| seat.id() == "collector")
			.unwrap() = serde_json::from_value(json!({
			"id": "collector", "external_agent": "claude-ext@1.0.0", "why": "Collects results"
		}))
		.unwrap();
		let mut saved = empty_saved(doc.clone(), None);
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(task, Some(run)));
		let first =
			add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
		let second = Uuid::new_v4();
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.deliveries
					.insert(second, Delivery::legacy("collector".into(), None));
			})
			.unwrap();
		let results = |[one, two]: [Uuid; 2]| {
			staged(
				&doc,
				&[
					(one, Some(first_author), "page 1 done"),
					(two, Some(second_author), "page 2 done"),
				],
			)
		};
		let held = results([first, second]);
		let notices = saved.runtime.work.absorb(&doc, held);
		assert_eq!(notices.len(), 1);
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		deliver_or_defer_item_notices(
			&fx.store, &mut tx, &mut saved, fx.card_id, "pages", "p1", notices,
		)
		.await
		.unwrap();
		assert_eq!(run_input_count(&mut *tx, run).await, 2);
		let exec = saved.runtime.queues["pages"].executions["p1"].clone();
		assert!(
			verified_item_deliveries(&mut *tx, &saved, "pages", "p1", &exec)
				.await
				.unwrap()
				.all_verified
		);
		tx.commit().await.unwrap();

		let message = |exec: &ItemExecution, id: Uuid| match exec.deliveries[&id].destination {
			Destination::Member { message, .. } => message,
			ref other => panic!("{other:?}"),
		};
		assert_ne!(message(&exec, first), message(&exec, second));
		// The second author wrote last, and the item has a summary of its own. Neither
		// may stand for a result that is sent again.
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.last_exit_participant = Some("second".into());
				prog.output_sources.insert(
					"second".into(),
					aidash_domain::topology::work_queue::execution::ItemSource {
						task: item,
						run: second_author,
						attempt: 1,
					},
				);
			})
			.unwrap();
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		Message::insert_fixture(
			&mut **access.tx,
			item_thread,
			"system",
			"summary of the item",
			&super::super::item_completion_key(item, 1),
			None,
		)
		.await
		.unwrap();
		for (lost, author, text) in [
			(first, first_author, "page 1 done"),
			(second, second_author, "page 2 done"),
		] {
			drop_input(&mut **access.tx, message(&exec, lost)).await;
			assert_eq!(run_input_count(&mut **access.tx, run).await, 1);
			assert!(
				reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
					.await
					.unwrap()
			);
			let after = saved.runtime.queues["pages"].executions["p1"].clone();
			assert_eq!(message(&after, lost), message(&exec, lost));
			assert_resent(
				&mut **access.tx,
				run,
				message(&after, lost),
				author,
				lost,
				text,
			)
			.await;
			assert_eq!(run_input_count(&mut **access.tx, run).await, 2);
			assert!(
				verified_item_deliveries(&mut **access.tx, &saved, "pages", "p1", &after)
					.await
					.unwrap()
					.all_verified
			);
			assert!(
				!reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
					.await
					.unwrap()
			);
		}
		access.finish(Ok(())).await.unwrap();

		// Another Run of the seat gets a copy with the same text and author.
		let thread = fx.create_thread("Replacement").await;
		let (task, run) = fx
			.seed_member_run(thread, "replacement", SeedState::Live)
			.await;
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(task, Some(run)));
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		drop_input(&mut **access.tx, message(&exec, first)).await;
		reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		let after = saved.runtime.queues["pages"].executions["p1"].clone();
		let copy = message(&after, first);
		assert_ne!(copy, message(&exec, first));
		assert_eq!(message(&after, second), message(&exec, second));
		assert_resent(
			&mut **access.tx,
			run,
			copy,
			first_author,
			first,
			"page 1 done",
		)
		.await;

		// A message that does not exist any more is not replaced by something else.
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.deliveries.get_mut(&first).unwrap().destination = Destination::Member {
					task,
					message: Uuid::new_v4(),
				};
			})
			.unwrap();
		reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		let after = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(after.deliveries[&first].destination, Destination::Waiting);
		assert_eq!(run_input_count(&mut **access.tx, run).await, 1);
		assert!(
			!verified_item_deliveries(&mut **access.tx, &saved, "pages", "p1", after)
				.await
				.unwrap()
				.all_verified
		);
		access.finish(Ok(())).await.unwrap();

		// A seat that has no Run yet gets both messages when it starts.
		let later = [Uuid::new_v4(), Uuid::new_v4()];
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				for id in later {
					prog.deliveries
						.insert(id, Delivery::legacy("collector".into(), None));
				}
			})
			.unwrap();
		saved.runtime.members.get_mut("collector").unwrap().run = None;
		let held = results(later);
		let notice = saved.runtime.work.absorb(&doc, held).remove(0);
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let key = format!("{TEAM_NOTICE_PREFIX}release:0");
		teams::deliver_queue_notice(&fx.store, &mut tx, &mut saved, notice, key, None)
			.await
			.unwrap();
		tx.rollback().await.unwrap();
		let deliveries = &saved.runtime.queues["pages"].executions["p1"].deliveries;
		let pending = &saved.runtime.members["collector"].pending;
		assert_eq!(pending.len(), 2);
		for (id, (message, _)) in later.iter().zip(pending) {
			assert_eq!(
				deliveries[id].destination,
				Destination::Member {
					task,
					message: *message
				}
			);
		}
	}

	/// The second message of a notice is refused after the first one was bound. The held
	/// notice still knows both results, and a later pass delivers and proves each of them.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_notice_that_fails_halfway_keeps_all_of_its_results(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let thread = fx.create_thread("Item").await;
		let (item, first_author) = fx
			.seed_member_run(thread, "first", SeedState::TerminalFailed)
			.await;
		let other = fx.create_thread("Second").await;
		let (_, second_author) = fx
			.seed_member_run(other, "second", SeedState::TerminalFailed)
			.await;
		let mut doc = collector_topology();
		*doc.participants
			.iter_mut()
			.find(|seat| seat.id() == "collector")
			.unwrap() = serde_json::from_value(json!({
			"id": "collector", "external_agent": "claude-ext@1.0.0", "why": "Collects results"
		}))
		.unwrap();
		let mut saved = empty_saved(doc.clone(), None);
		let run = seat_collector(&fx, &mut saved, SeedState::Live).await;
		let first =
			add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
		let second = Uuid::new_v4();
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.deliveries
					.insert(second, Delivery::legacy("collector".into(), None));
			})
			.unwrap();
		let held = staged(
			&doc,
			&[
				(first, Some(first_author), "page 1 done"),
				(second, Some(second_author), "page 2 done"),
			],
		);
		let notices = saved.runtime.work.absorb(&doc, held);

		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		Message::insert_fixture(
			&mut *tx,
			other,
			"system",
			"in the way",
			&format!("{TEAM_NOTICE_PREFIX}queue:pages:p1:0:copy-1"),
			None,
		)
		.await
		.unwrap();
		deliver_or_defer_item_notices(
			&fx.store, &mut tx, &mut saved, fx.card_id, "pages", "p1", notices,
		)
		.await
		.unwrap();
		assert_eq!(run_input_count(&mut *tx, run).await, 0);
		tx.commit().await.unwrap();
		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert!(blocked_by(exec, BLOCKER_LEDGER_REJECTED));
		for id in [first, second] {
			assert_eq!(exec.deliveries[&id].destination, Destination::Waiting);
			assert!(
				exec.held_pieces
					.iter()
					.any(|held| held.content == PieceContent::Result(id))
			);
		}

		assert!(reconcile_once(&fx, &mut saved).await);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		assert_ne!(
			sent_message(&saved, "p1", first),
			sent_message(&saved, "p1", second)
		);
	}

	/// The seat holds the result of one item back while it gets the result of another
	/// one. Only the message that carries a result proves it.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_delivered_item_does_not_prove_the_held_result_of_another_item(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::topology::team::Work;

		let fx = OutboxFixture::new(database.await).await;
		let (item, _) = fx
			.seed_member_run(
				fx.create_thread("Item").await,
				"item",
				SeedState::TerminalFailed,
			)
			.await;
		let (task, ended) = fx
			.seed_member_run(
				fx.create_thread("Ended").await,
				"ended",
				SeedState::TerminalFailed,
			)
			.await;
		let mut saved = empty_saved(collector_topology(), None);
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(task, Some(ended)));
		let doc = saved.document.clone();
		let a = add_completed_item(&mut saved, "pages", "worker", "a", "w1", item, "collector");
		let b = add_completed_item(&mut saved, "pages", "worker", "b", "w2", item, "collector");
		let destination = |saved: &Saved, item: &str, id: Uuid| {
			saved.runtime.queues["pages"].executions[item].deliveries[&id]
				.destination
				.clone()
		};

		// The run that takes the seat over between the two items.
		let (live_task, run) = fx
			.seed_member_run(
				fx.create_thread("Collector").await,
				"collector",
				SeedState::Live,
			)
			.await;
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		for (item_id, id) in [("a", a), ("b", b)] {
			let mut output = Work::default();
			output.handoff_to(&doc, "collector", item_id);
			output.label_results(|_, _| id);
			let notices = saved.runtime.work.absorb(&doc, output);
			assert_eq!(notices[0].pieces.len(), 1, "a result is named");
			deliver_or_defer_item_notices(
				&fx.store, &mut tx, &mut saved, fx.card_id, "pages", item_id, notices,
			)
			.await
			.unwrap();
			assert_eq!(destination(&saved, "a", a), Destination::Waiting);
			if item_id == "a" {
				// The seat is available again before the second item ends.
				saved
					.runtime
					.members
					.insert("collector".into(), test_member(live_task, Some(run)));
			}
		}
		let Destination::Member { message, .. } = destination(&saved, "b", b) else {
			panic!("the second result was not delivered");
		};
		// A note to the seat proves nothing either.
		let note = Notice {
			recipient: Some("collector".into()),
			messages: vec![NoticeText::agent("note")],
			pieces: Vec::new(),
		};
		let key = format!("{TEAM_NOTICE_PREFIX}note:0");
		teams::deliver_queue_notice(&fx.store, &mut tx, &mut saved, note, key, None)
			.await
			.unwrap();
		assert_eq!(destination(&saved, "a", a), Destination::Waiting);
		assert_eq!(
			saved.runtime.queues["pages"].executions["a"]
				.pending_notices
				.len(),
			1
		);
		tx.commit().await.unwrap();

		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		let Destination::Member { message: own, .. } = destination(&saved, "a", a) else {
			panic!("the held result was not delivered");
		};
		assert_ne!(own, message);
		assert_eq!(run_input_count(&mut **access.tx, run).await, 3);
		access.finish(Ok(())).await.unwrap();
	}

	/// The output of an item for the Collector, one labelled result for each text, as it
	/// is staged until the item completes.
	fn staged(
		doc: &Topology,
		results: &[(Uuid, Option<Uuid>, &str)],
	) -> aidash_domain::topology::team::Work {
		use aidash_domain::topology::team::{PassResult, Work};
		let pass = PassResult {
			notices: Vec::new(),
			destinations: BTreeMap::from([(
				"worker".into(),
				BTreeSet::from(["collector".to_owned()]),
			)]),
			requests: BTreeMap::new(),
			added: 1,
			returned_links: None,
			ceilings_reached: BTreeSet::new(),
		};
		let mut held = Work::default();
		for &(id, author, text) in results {
			let mut work = Work::default();
			work.handoff_to(doc, "collector", text);
			if let Some(author) = author {
				work.record_author(1, author);
			}
			let mut output = work.stage_exit(&BTreeSet::new(), &pass, text);
			output.label_results(|_, _| id);
			held.stage_outputs(output);
		}
		held
	}

	/// The results of items `a` and `b`, which leave a join in one notice.
	struct Merged {
		saved: Saved,
		notices: Vec<Notice>,
		tasks: [Uuid; 2],
		results: [Uuid; 2],
		conductor: Uuid,
		run: Uuid,
	}

	impl Merged {
		async fn new(fx: &OutboxFixture) -> Self {
			Self::with_texts(fx, ["text of a", "text of b"]).await
		}

		async fn with_texts(fx: &OutboxFixture, texts: [&str; 2]) -> Self {
			let mut tasks = [Uuid::nil(); 2];
			for (task, name) in tasks.iter_mut().zip(["Item a", "Item b"]) {
				let thread = fx.create_thread(name).await;
				*task = fx
					.seed_member_run(thread, name, SeedState::TerminalFailed)
					.await
					.0;
			}
			let thread = fx.create_thread("Conductor").await;
			let (_, conductor) = fx
				.seed_member_run(thread, "conductor", SeedState::Live)
				.await;
			let mut saved = empty_saved(collector_topology(), Some(conductor));
			let results =
				[("a", "w1", tasks[0]), ("b", "w2", tasks[1])].map(|(item, wave, task)| {
					add_completed_item(&mut saved, "pages", "worker", item, wave, task, "collector")
				});
			let run = seat_collector(fx, &mut saved, SeedState::Live).await;
			let doc = saved.document.clone();
			let held = staged(
				&doc,
				&[(results[0], None, texts[0]), (results[1], None, texts[1])],
			);
			let notices = saved.runtime.work.absorb(&doc, held);
			assert_eq!(notices.len(), 1);
			assert_eq!(notices[0].pieces.len(), 2);
			Self {
				saved,
				notices,
				tasks,
				results,
				conductor,
				run,
			}
		}

		async fn deliver(&mut self, fx: &OutboxFixture) {
			let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
			deliver_or_defer_item_notices(
				&fx.store,
				&mut tx,
				&mut self.saved,
				fx.card_id,
				"pages",
				"a",
				std::mem::take(&mut self.notices),
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}

		/// Loses the input that shows the message of both results.
		async fn lose_message(&self, fx: &OutboxFixture) -> Uuid {
			let message = self.message();
			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			drop_input(&mut **access.tx, message).await;
			access.finish(Ok(())).await.unwrap();
			message
		}

		/// Gives item `b` files for the Collector, which are held until it gets them.
		async fn hold_files_of_b(&mut self, fx: &OutboxFixture) {
			let thread = fx.create_thread("Author").await;
			let (_, author) = fx
				.seed_member_run(thread, "author", SeedState::TerminalFailed)
				.await;
			let exchange = exchange_of(fx, thread, author).await;
			let pages = self.saved.runtime.queues.get_mut("pages").unwrap();
			pages
				.update_progress("b", |prog| {
					prog.files.insert("collector".into(), vec![exchange]);
				})
				.unwrap();
		}

		/// The message that carries both results.
		fn message(&self) -> Uuid {
			let [a, b] = [("a", 0), ("b", 1)]
				.map(|(item, index)| sent_message(&self.saved, item, self.results[index]));
			assert_eq!(a, b);
			a
		}

		fn assert_held(&self, lost: Option<Uuid>, code: &str) {
			for (item, id) in ["a", "b"].into_iter().zip(self.results) {
				let exec = &self.saved.runtime.queues["pages"].executions[item];
				assert_eq!(exec.deliveries[&id].destination, Destination::Waiting);
				assert_eq!(exec.deliveries[&id].lost_message, lost);
				if lost.is_some() || item == "a" {
					assert!(blocked_by(exec, code), "{item}");
				}
			}
		}
	}

	fn blocked_by(exec: &ItemExecution, code: &str) -> bool {
		exec.history.iter().any(|e| {
			e.operation == "delivery_blocked"
				&& e.to.as_deref() == Some("collector")
				&& e.reason.as_deref() == Some(code)
		})
	}

	fn sent_message(saved: &Saved, item: &str, id: Uuid) -> Uuid {
		match saved.runtime.queues["pages"].executions[item].deliveries[&id].destination {
			Destination::Member { message, .. } => message,
			ref other => panic!("{other:?}"),
		}
	}

	/// Gives the Collector seat a new Task and Run.
	async fn seat_collector(fx: &OutboxFixture, saved: &mut Saved, state: SeedState) -> Uuid {
		let thread = fx.create_thread("Collector").await;
		let (task, run) = fx.seed_member_run(thread, "collector", state).await;
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(task, Some(run)));
		run
	}

	async fn reconcile_once(fx: &OutboxFixture, saved: &mut Saved) -> bool {
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let changed = reconcile(&mut access, &fx.store, fx.card_id, saved)
			.await
			.unwrap();
		access.finish(Ok(())).await.unwrap();
		changed
	}

	/// A file in `message`, as an upload stores it.
	async fn attach(
		tx: &mut dyn TransactionExecutor,
		message: &aidash_domain::Message,
		filename: &str,
		position: i32,
		exchange: Option<Uuid>,
	) {
		native::query(
			&Query::insert()
				.into_table(Alias::new("channel_attachments"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"message_id",
						"planned_completion",
						"uploaded_by",
						"idempotency_key",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"position",
						"content",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(Uuid::new_v4()),
					Expr::value("acme"),
					Expr::value(message.thread_id),
					Expr::value(message.id),
					Expr::value(exchange),
					Expr::value(message.sender.clone()),
					Expr::value(Uuid::new_v4()),
					Expr::value(filename),
					Expr::value("text/plain"),
					Expr::value("a".repeat(64)),
					Expr::value(1_i64),
					Expr::value(position),
					Expr::value("a"),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(tx)
		.await
		.unwrap();
	}

	/// A queue release can finish an ordinary seat's wait. Exercise the stored
	/// source, recipient ledger and link copies across a repeat of that release.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_deferred_team_exchange_reaches_its_link_once(#[future] database: DatabaseFixture) {
		use aidash_domain::{agent_result::DeferredExchange, provenance::Audience};

		let fx = OutboxFixture::new(database.await).await;
		let thread = fx.create_thread("Earlier sender").await;
		let (_, author) = fx.seed_member_run(thread, "worker", SeedState::Live).await;
		let link = fx.create_thread("Collector link").await;
		let mut saved = empty_saved(collector_topology(), None);
		let receiver = seat_collector(&fx, &mut saved, SeedState::Live).await;
		saved.runtime.links.insert("collect_pages".into(), link);
		saved.stream = Some(crate::apps::execution::models::subnode_journal::Stream {
			tenant: "acme".into(),
			node: fx.store.deployment.as_str().into(),
			card: fx.card_id,
			subnode: thread,
		});
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let source = Message::insert_fixture(
			&mut *tx,
			thread,
			&fx.agent_subject,
			"Earlier words",
			"team-file-source:earlier",
			Some(author),
		)
		.await
		.unwrap();
		let exchange = Uuid::new_v4();
		for (position, name) in [(1, "two.txt"), (0, "one.txt")] {
			attach(&mut *tx, &source, name, position, Some(exchange)).await;
		}
		let originals = files::attached(&mut tx, thread, source.id).await.unwrap();
		let mut text = NoticeText::agent("Earlier words");
		let NoticeText::Words(words) = &mut text else {
			panic!("agent text must carry words");
		};
		words.exchange = Some(Box::new(DeferredExchange {
			author,
			receiver,
			link,
			source: source.id,
			exchange,
			attachments: originals.iter().map(|file| file.id).collect(),
		}));
		tx.commit().await.unwrap();

		let key = format!("{TEAM_NOTICE_PREFIX}release:0");
		for _ in 0..2 {
			let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
			let notice = Notice {
				recipient: Some("collector".into()),
				messages: vec![text.clone()],
				pieces: Vec::new(),
			};
			teams::deliver_queue_notice(&fx.store, &mut tx, &mut saved, notice, key.clone(), None)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}

		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		assert_eq!(run_input_count(&mut *tx, receiver).await, 1);
		let key = format!("{key}{TEAM_FILE_EXCHANGE_SUFFIX}");
		let id = Message::keyed_id(link, &key);
		let (message, publication, _) = Message::published(&mut *tx, id).await.unwrap().unwrap();
		assert_eq!(publication.producer, Some(author));
		assert_eq!(publication.audience, Audience::Run(receiver));
		let copies = files::attached(&mut tx, link, id).await.unwrap();
		assert_eq!(copies.len(), 2);
		assert_eq!(copies[0].filename, "one.txt");
		assert_eq!(copies[1].filename, "two.txt");
		for (file, original) in copies.iter().zip(originals) {
			assert_eq!(file.id, ChannelAttachment::exchanged_id(original.id, &key));
			assert!(message.content.contains(&file.id.to_string()));
			assert!(message.content.contains(&file.sha256));
			assert_eq!(
				RunInput::delivered_input_thread(&mut *tx, receiver, "attachment", file.id)
					.await
					.unwrap(),
				Some(link)
			);
			assert_eq!(
				RunInput::delivered_input_thread(&mut *tx, receiver, "attachment", original.id)
					.await
					.unwrap(),
				None
			);
		}
		tx.rollback().await.unwrap();
	}

	/// A file that `publisher` sent from `thread`, as [`files::archive`] keeps it.
	async fn exchange_of(fx: &OutboxFixture, thread: Uuid, publisher: Uuid) -> Exchange {
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let source = Message::insert_fixture(
			&mut **access.tx,
			thread,
			&fx.agent_subject,
			"files",
			&format!("wq-file-source:{}", Uuid::new_v4()),
			Some(publisher),
		)
		.await
		.unwrap();
		attach(&mut **access.tx, &source, "report.txt", 0, None).await;
		access.finish(Ok(())).await.unwrap();
		Exchange {
			source: source.id,
			thread,
			publisher,
			sender: source.sender,
			request_id: None,
			files: 1,
		}
	}

	/// Changes the message ID of the one input that shows `message`.
	async fn rebind_input(tx: &mut dyn TransactionExecutor, message: Uuid, other: Option<Uuid>) {
		let (sql, values) = Query::update()
			.table(Alias::new("run_inputs"))
			.value_expr(Alias::new("message_id"), Expr::value(other))
			.and_where(Expr::col("message_id").eq(Expr::value(message)))
			.build(PostgresQueryBuilder);
		let changed = tx.execute(&sql, convert_values(values)).await.unwrap();
		assert_eq!(changed.rows_affected, 1);
	}

	/// One message carries the results of two items. A replacement Run that may read only
	/// one of them gets nothing, and both results stay reported.
	#[rstest::rstest]
	#[case::first_delivery(false)]
	#[case::sent_again(true)]
	#[tokio::test]
	async fn a_merged_message_goes_only_to_a_run_that_may_read_every_item_in_it(
		#[future] database: DatabaseFixture,
		#[case] again: bool,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		let mut lost = None;
		if again {
			merged.deliver(&fx).await;
			let message = merged.lose_message(&fx).await;
			merged.run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
			lost = Some(message);
		}
		let auth = crate::authorization::Authorization {
			pool: fx.store.pool.clone(),
		};
		let prior =
			crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
				.await
				.unwrap();
		let mut policy = serde_json::to_value(&prior.bundle).unwrap();
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id": "item-b-hidden", "effect": "deny", "subjects": {"ids": [fx.agent_subject]},
			"actions": ["task.read"],
			"resources": {"kinds": ["task"], "ids": [merged.tasks[1].to_string()]}
		}));
		let denied = auth
			.replace(
				"acme",
				prior.revision,
				serde_json::from_value(policy).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();

		if again {
			assert!(reconcile_once(&fx, &mut merged.saved).await);
			assert!(!reconcile_once(&fx, &mut merged.saved).await);
		} else {
			merged.deliver(&fx).await;
		}
		merged.assert_held(lost, BLOCKER_DENIED);
		assert!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, merged.run)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
		let reports = crate::database::test_root(async |outside| {
			fx.store
				.run_inputs(outside, &fx.scope, merged.conductor)
				.await
		})
		.await
		.unwrap();
		assert_eq!(reports.len(), if again { 2 } else { 1 });

		auth.replace(
			"acme",
			denied.revision,
			prior.bundle,
			"deployment_administrator",
		)
		.await
		.unwrap();
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		assert_ne!(Some(merged.message()), lost);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, merged.run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 1);
		for text in ["text of a", "text of b"] {
			assert_eq!(inputs[0].content.matches(text).count(), 1);
		}
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
	}

	/// A join released the result of item `b` through the notice of item `a`. The files of
	/// `b` follow on their own, and no result goes twice.
	#[rstest::rstest]
	#[tokio::test]
	async fn files_of_a_result_released_by_another_item_follow_without_a_second_copy(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		merged.hold_files_of_b(&fx).await;
		merged.deliver(&fx).await;
		let message = merged.message();

		assert!(reconcile_once(&fx, &mut merged.saved).await);
		assert_eq!(merged.message(), message);
		let exec = &merged.saved.runtime.queues["pages"].executions["b"];
		assert!(exec.files.is_empty());
		assert_eq!(exec.delivered_files["collector"].len(), 1);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, merged.run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		assert!(inputs[1].content.contains("report.txt"));
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
	}

	/// The result with files is lost while the seat has no live Run. The other result of
	/// the same item keeps its proof, and only the lost one reaches the replacement.
	#[rstest::rstest]
	#[tokio::test]
	async fn held_files_belong_to_their_own_result(#[future] database: DatabaseFixture) {
		let fx = OutboxFixture::new(database.await).await;
		let thread = fx.create_thread("Item").await;
		let (item, first_author) = fx
			.seed_member_run(thread, "first", SeedState::TerminalFailed)
			.await;
		let (_, second_author) = fx
			.seed_member_run(
				fx.create_thread("Second").await,
				"second",
				SeedState::TerminalFailed,
			)
			.await;
		let mut doc = collector_topology();
		*doc.participants
			.iter_mut()
			.find(|seat| seat.id() == "collector")
			.unwrap() = serde_json::from_value(json!({
			"id": "collector", "external_agent": "claude-ext@1.0.0", "why": "Collects results"
		}))
		.unwrap();
		let mut saved = empty_saved(doc.clone(), None);
		seat_collector(&fx, &mut saved, SeedState::Live).await;
		let first =
			add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
		let second = Uuid::new_v4();
		let exchange = exchange_of(&fx, thread, first_author).await;
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.deliveries
					.insert(second, Delivery::legacy("collector".into(), None));
				prog.files.insert("collector".into(), vec![exchange]);
			})
			.unwrap();
		let held = staged(
			&doc,
			&[
				(first, Some(first_author), "page 1 done"),
				(second, Some(second_author), "page 2 done"),
			],
		);
		let notices = saved.runtime.work.absorb(&doc, held);
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		deliver_or_defer_item_notices(
			&fx.store, &mut tx, &mut saved, fx.card_id, "pages", "p1", notices,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let lost = sent_message(&saved, "p1", first);
		let proved = sent_message(&saved, "p1", second);
		assert_ne!(lost, proved);

		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		drop_input(&mut **access.tx, lost).await;
		access.finish(Ok(())).await.unwrap();
		seat_collector(&fx, &mut saved, SeedState::TerminalFailed).await;
		assert!(reconcile_once(&fx, &mut saved).await);
		assert!(!reconcile_once(&fx, &mut saved).await);
		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(exec.deliveries[&first].destination, Destination::Waiting);
		assert!(blocked_by(exec, BLOCKER_ENDED));
		assert_eq!(sent_message(&saved, "p1", second), proved);

		let run = seat_collector(&fx, &mut saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut saved).await);
		assert_ne!(sent_message(&saved, "p1", first), lost);
		assert_eq!(sent_message(&saved, "p1", second), proved);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		assert!(inputs[0].content.contains("report.txt"));
		assert!(inputs[1].content.contains("page 1 done"));
		assert!(!reconcile_once(&fx, &mut saved).await);
	}

	/// Another seat's Pass with files released the result. A replacement Run gets the same
	/// text with files of its own, and nothing when the files are not complete any more.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_lost_notice_with_attachments_is_copied_for_a_replacement_run(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::provenance::Audience;

		let fx = OutboxFixture::new(database.await).await;
		let (item, _) = fx
			.seed_member_run(
				fx.create_thread("Item").await,
				"item",
				SeedState::TerminalFailed,
			)
			.await;
		let passer_thread = fx.create_thread("Passer").await;
		let (_, passer) = fx
			.seed_member_run(passer_thread, "passer", SeedState::TerminalFailed)
			.await;
		let mut saved = empty_saved(collector_topology(), None);
		let run = seat_collector(&fx, &mut saved, SeedState::Live).await;
		let id = add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
		let task = saved.runtime.members["collector"].task;

		// Store the notice as `teams::deliver_local_part` does.
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let thread = goals::task(&mut **access.tx, task, false)
			.await
			.unwrap()
			.thread_id;
		let source = Message::insert_fixture(
			&mut **access.tx,
			passer_thread,
			&fx.agent_subject,
			"files",
			"passed-files",
			Some(passer),
		)
		.await
		.unwrap();
		for (position, name) in ["one.txt", "two.txt"].into_iter().enumerate() {
			attach(&mut **access.tx, &source, name, position as i32, None).await;
		}
		let originals = files::attached(access.tx.native_mut(), passer_thread, source.id)
			.await
			.unwrap();
		let key = format!("{TEAM_NOTICE_PREFIX}{passer}:pass:0{TEAM_FILE_EXCHANGE_SUFFIX}");
		let body = referenced(id, "page 1 done\n\nThe reports are attached.").render();
		let list = teams::exchange_summary(&originals, |file| {
			ChannelAttachment::exchanged_id(file.id, &key)
		});
		let (notice, _) = Message::publish_message_keyed(
			&mut **access.tx,
			NewMessage {
				thread,
				sender: &fx.agent_subject,
				content: &format!("{body}{list}"),
				key: Some(&key),
				publisher: Publisher::Run(passer),
				cause: None,
			},
			Audience::Run(run),
		)
		.await
		.unwrap();
		ChannelAttachment::copy_exchange(&mut **access.tx, &originals, &notice, &key)
			.await
			.unwrap();
		super::super::admit_notice_message(&fx.store, &mut **access.tx, run, &notice, &key)
			.await
			.unwrap();
		drop_input(&mut **access.tx, notice.id).await;
		access.finish(Ok(())).await.unwrap();
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.update_progress("p1", |prog| {
				prog.deliveries.get_mut(&id).unwrap().destination = Destination::Member {
					task,
					message: notice.id,
				};
				prog.deliveries.get_mut(&id).unwrap().sent_with = Some(BTreeSet::new());
			})
			.unwrap();

		let replacement = seat_collector(&fx, &mut saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut saved).await);
		let copy = sent_message(&saved, "p1", id);
		assert_ne!(copy, notice.id);
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let (message, publication, _) = Message::published(&mut **access.tx, copy)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(message.run_id, Some(passer));
		assert_eq!(message.sender, notice.sender);
		assert_eq!(publication.producer, Some(passer));
		assert_eq!(publication.audience, Audience::Run(replacement));
		let copies = files::attached(access.tx.native_mut(), message.thread_id, copy)
			.await
			.unwrap();
		assert_eq!(
			copies
				.iter()
				.map(|file| file.filename.as_str())
				.collect::<Vec<_>>(),
			["one.txt", "two.txt"]
		);
		assert_eq!(
			message.content,
			format!("{body}{}", teams::exchange_summary(&copies, |file| file.id))
		);
		assert_ne!(message.content, notice.content);
		access.finish(Ok(())).await.unwrap();
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, replacement).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].content, message.content);
		assert!(!reconcile_once(&fx, &mut saved).await);

		// The same Run lost only the message ID of its input. The files are complete first,
		// and then one of them is missing.
		for complete in [true, false] {
			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			rebind_input(&mut **access.tx, copy, None).await;
			if !complete {
				native::query(
					&Query::delete()
						.from_table(Alias::new("channel_attachments"))
						.and_where(Expr::col("id").eq(Expr::value(copies[1].id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await
				.unwrap();
			}
			access.finish(Ok(())).await.unwrap();
			assert!(reconcile_once(&fx, &mut saved).await);
			if complete {
				assert_eq!(sent_message(&saved, "p1", id), copy);
			}
		}
		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(exec.deliveries[&id].destination, Destination::Waiting);
		assert_eq!(exec.deliveries[&id].lost_message, Some(copy));
		assert!(blocked_by(exec, BLOCKER_NOT_RESENDABLE));

		// Another Run does not get the incomplete message either.
		let last = seat_collector(&fx, &mut saved, SeedState::Live).await;
		assert!(!reconcile_once(&fx, &mut saved).await);
		assert!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, last)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
	}

	/// A Participant quoted the reference of another Card. The host knows from its own
	/// record what the message carries, so the quote blocks nothing. A result that the
	/// message did carry and that is not on record any more does.
	#[rstest::rstest]
	#[case::quoted(None)]
	#[case::not_on_record(Some("b"))]
	#[case::list_not_recorded(Some("a"))]
	#[tokio::test]
	async fn only_recorded_results_decide_whether_a_message_goes_again(
		#[future] database: DatabaseFixture,
		#[case] forgotten: Option<&str>,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let quote = format!("As they wrote:\ndelivery_ref: {}\nquoted", Uuid::new_v4());
		let mut merged = Merged::with_texts(&fx, [&quote, "text of b"]).await;
		let [a, b] = merged.results;
		merged.deliver(&fx).await;
		let lost = merged.lose_message(&fx).await;
		let pages = merged.saved.runtime.queues.get_mut("pages").unwrap();
		assert_eq!(
			pages.executions["a"].deliveries[&a].sent_with,
			Some(BTreeSet::from([b]))
		);
		match forgotten {
			Some("b") => pages
				.update_progress("b", |prog| prog.deliveries.clear())
				.unwrap(),
			// The result of `b` still names the message, but not what `a` knew of it.
			Some(item) => pages
				.update_progress(item, |prog| {
					prog.deliveries.get_mut(&a).unwrap().sent_with = None;
				})
				.unwrap(),
			None => {}
		}
		let run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		if forgotten.is_some() {
			assert!(inputs.is_empty());
			let exec = &merged.saved.runtime.queues["pages"].executions["a"];
			assert_eq!(exec.deliveries[&a].destination, Destination::Waiting);
			assert_eq!(exec.deliveries[&a].lost_message, Some(lost));
			assert!(blocked_by(exec, BLOCKER_NOT_RESENDABLE));
		} else {
			assert_eq!(inputs.len(), 1);
			// An Agent wrote it, so every line is delivered marked (ADR 0258).
			assert!(inputs[0].content.contains(&quote.replace('\n', "\n> ")));
			assert_ne!(merged.message(), lost);
		}
	}

	/// The Collector ended its turn while the notice was held back, so its work does not
	/// name the results any more. The notice still proves both of them.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_held_notice_keeps_its_results_after_the_seat_ended_its_turn(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		seat_collector(&fx, &mut merged.saved, SeedState::TerminalFailed).await;
		merged.deliver(&fx).await;
		merged.assert_held(None, BLOCKER_ENDED);
		let doc = merged.saved.document.clone();
		merged
			.saved
			.runtime
			.work
			.release(&doc, "collector")
			.unwrap();

		let run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		merged.message();
		let exec = &merged.saved.runtime.queues["pages"].executions["a"];
		assert!(exec.held_pieces.is_empty());
		assert!(!item_has_pending_delivery(exec));
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 1);
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
	}

	/// Every piece that a held notice names must be known. A piece that is other work is
	/// recorded as such, and that is not the same as no record.
	#[rstest::rstest]
	#[case::other_work(Some(PieceContent::NoResult), true)]
	#[case::not_on_record(None, false)]
	#[tokio::test]
	async fn a_held_notice_goes_only_when_each_piece_in_it_is_known(
		#[future] database: DatabaseFixture,
		#[case] content: Option<PieceContent>,
		#[case] goes: bool,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		seat_collector(&fx, &mut merged.saved, SeedState::TerminalFailed).await;
		merged.deliver(&fx).await;
		merged.assert_held(None, BLOCKER_ENDED);
		let pages = merged.saved.runtime.queues.get_mut("pages").unwrap();
		pages
			.update_progress("a", |prog| {
				assert_eq!(prog.held_pieces.len(), 2);
				let piece = 99;
				prog.pending_notices[0].pieces.push(piece);
				prog.held_pieces.extend(content.map(|content| HeldPiece {
					seat: "collector".into(),
					piece,
					content,
				}));
			})
			.unwrap();

		let run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		let exec = &merged.saved.runtime.queues["pages"].executions["a"];
		assert_eq!(blocked_by(exec, BLOCKER_NOT_RESENDABLE), !goes);
		assert_eq!(exec.pending_notices.is_empty(), goes);
		assert_eq!(inputs.len(), usize::from(goes));
		if goes {
			assert!(exec.held_pieces.is_empty());
			merged.message();
		} else {
			merged.assert_held(None, BLOCKER_NOT_RESENDABLE);
		}
	}

	/// The files of `b` were still held when the Collector got a new Task. The new Run gets
	/// the result with them and can decide on it. A result of its own message stays where
	/// it was received.
	#[rstest::rstest]
	#[tokio::test]
	async fn held_files_take_their_result_to_the_new_task_of_the_seat(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		merged.hold_files_of_b(&fx).await;
		merged.deliver(&fx).await;
		let first = merged.message();
		let other = add_completed_item(
			&mut merged.saved,
			"pages",
			"worker",
			"c",
			"w3",
			merged.tasks[0],
			"collector",
		);
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		deliver_or_defer_item_notices(
			&fx.store,
			&mut tx,
			&mut merged.saved,
			fx.card_id,
			"pages",
			"c",
			vec![Notice {
				recipient: Some("collector".into()),
				messages: vec![referenced(other, "text of c")],
				pieces: Vec::new(),
			}],
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let proved = sent_message(&merged.saved, "c", other);

		let run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
		let task = merged.saved.runtime.members["collector"].task;
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		let message = merged.message();
		assert_ne!(message, first);
		assert_eq!(sent_message(&merged.saved, "c", other), proved);
		let exec = &merged.saved.runtime.queues["pages"].executions["b"];
		let id = merged.results[1];
		assert_eq!(
			exec.deliveries[&id].destination,
			Destination::Member { task, message }
		);
		assert!(exec.files.is_empty());
		assert_eq!(exec.delivered_files["collector"].len(), 1);
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let reader = RunInput::read_run(&mut **access.tx, run).await.unwrap();
		access.finish(Ok(())).await.unwrap();
		deliveries::authorize(
			&merged.saved,
			&reader,
			"collector",
			&json!({"delivery_ref": id}),
		)
		.unwrap();
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		assert!(inputs[0].content.contains("report.txt"));
		assert!(inputs[1].content.contains("text of b"));
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
	}

	/// A queue that a person closed shares the message. Its receipts and files stay as they
	/// are, and only the running queue reports that the message is held.
	#[rstest::rstest]
	#[tokio::test]
	async fn a_message_shared_with_a_stopped_queue_is_held_and_changes_nothing_there(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		let [a, b] = merged.results;
		// Item `b` belongs to another queue here.
		let pages = merged.saved.runtime.queues.get_mut("pages").unwrap();
		pages.executions.remove("b").unwrap();
		pages.state.items.remove("b").unwrap();
		let unused = add_completed_item(
			&mut merged.saved,
			"sibling",
			"sibling_worker",
			"b",
			"w2",
			merged.tasks[1],
			"collector",
		);
		let thread = fx.create_thread("Author").await;
		let (_, author) = fx
			.seed_member_run(thread, "author", SeedState::TerminalFailed)
			.await;
		let exchange = exchange_of(&fx, thread, author).await;
		let sibling = merged.saved.runtime.queues.get_mut("sibling").unwrap();
		sibling
			.update_progress("b", |prog| {
				let delivery = prog.deliveries.remove(&unused).unwrap();
				prog.deliveries.insert(b, delivery);
				prog.delivered_files
					.insert("collector".into(), vec![exchange]);
			})
			.unwrap();
		merged.deliver(&fx).await;
		let lost = sent_message(&merged.saved, "a", a);
		let stopped = |saved: &Saved| {
			serde_json::to_value(&saved.runtime.queues["sibling"].executions["b"]).unwrap()
		};
		let sibling = merged.saved.runtime.queues.get_mut("sibling").unwrap();
		assert!(matches!(
			sibling.executions["b"].deliveries[&b].destination,
			Destination::Member { message, .. } if message == lost
		));
		sibling.state.stopped = true;
		let before = stopped(&merged.saved);
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		drop_input(&mut **access.tx, lost).await;
		access.finish(Ok(())).await.unwrap();

		let run = seat_collector(&fx, &mut merged.saved, SeedState::Live).await;
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
		assert_eq!(stopped(&merged.saved), before);
		let exec = &merged.saved.runtime.queues["pages"].executions["a"];
		assert_eq!(exec.deliveries[&a].destination, Destination::Waiting);
		assert_eq!(exec.deliveries[&a].lost_message, Some(lost));
		assert!(blocked_by(exec, BLOCKER_NOT_RESENDABLE));
		assert!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, run)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
		let reports = crate::database::test_root(async |outside| {
			fx.store
				.run_inputs(outside, &fx.scope, merged.conductor)
				.await
		})
		.await
		.unwrap();
		assert_eq!(reports.len(), 1);
		assert!(reports[0].content.contains("\"queue\":\"pages\""));
	}

	/// The input is there but lost its message ID. The resend binds it again, and it never
	/// takes over an input that is bound to another message.
	#[rstest::rstest]
	#[tokio::test]
	async fn an_input_without_its_message_id_is_bound_again(#[future] database: DatabaseFixture) {
		let fx = OutboxFixture::new(database.await).await;
		let mut merged = Merged::new(&fx).await;
		merged.deliver(&fx).await;
		let message = merged.message();
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		rebind_input(&mut **access.tx, message, None).await;
		access.finish(Ok(())).await.unwrap();

		assert!(reconcile_once(&fx, &mut merged.saved).await);
		assert_eq!(merged.message(), message);
		assert!(!reconcile_once(&fx, &mut merged.saved).await);
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		assert_eq!(run_input_count(&mut **access.tx, merged.run).await, 1);
		for item in ["a", "b"] {
			let exec = &merged.saved.runtime.queues["pages"].executions[item];
			assert!(
				verified_item_deliveries(&mut **access.tx, &merged.saved, "pages", item, exec)
					.await
					.unwrap()
					.all_verified
			);
		}

		let task = merged.saved.runtime.members["collector"].task;
		let thread = goals::task(&mut **access.tx, task, false)
			.await
			.unwrap()
			.thread_id;
		let other = Message::insert_fixture(
			&mut **access.tx,
			thread,
			"system",
			"another message",
			"another-message",
			None,
		)
		.await
		.unwrap()
		.id;
		rebind_input(&mut **access.tx, message, Some(other)).await;
		access.finish(Ok(())).await.unwrap();
		assert!(reconcile_once(&fx, &mut merged.saved).await);
		merged.assert_held(Some(message), BLOCKER_LEDGER_REJECTED);
		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		assert_eq!(run_input_count(&mut **access.tx, merged.run).await, 1);
		assert!(
			ledger_has_member_delivery(&mut **access.tx, task, other)
				.await
				.unwrap()
		);
		access.finish(Ok(())).await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn borrowed_recheck_audits_the_denied_recipient_and_retries_after_policy_change(
		#[future] database: DatabaseFixture,
	) {
		use crate::apps::identity::models::AuthorizationDecision;

		let fx = OutboxFixture::new(database.await).await;
		let f = fx._database.federation(fx.store.clone());
		let (mut saved, run, thread, id) = held_result(&fx).await;
		let auth = crate::authorization::Authorization {
			pool: fx.store.pool.clone(),
		};
		let prior =
			crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
				.await
				.unwrap();
		let mut policy = serde_json::to_value(&prior.bundle).unwrap();
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id": "collector-denied", "effect": "deny", "subjects": {"ids":[fx.agent_subject]},
			"actions":["thread.read"], "resources":{"kinds":["thread"]}
		}));
		let denied = auth
			.replace(
				"acme",
				prior.revision,
				serde_json::from_value(policy).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();

		// The pass owner can read this Thread. The recipient's agent cannot.
		let mut owner = Access::begin(&fx.store, &fx.identity).await.unwrap();
		deliveries::prelock_recheck_threads(&mut **owner.tx, &saved.runtime, &[thread])
			.await
			.unwrap();
		let resource = owner.thread(thread).await.unwrap();
		owner.require(&resource, "thread.read").await.unwrap();
		native::borrowed(deliveries::recheck(
			&mut owner,
			&f,
			&mut BTreeSet::new(),
			&mut saved,
		))
		.await
		.unwrap();
		assert!(
			saved.runtime.queues["pages"].executions["p1"].deliveries[&id].waiting_for_evidence
		);
		assert_eq!(owner.subjects, std::slice::from_ref(&fx.identity.subject));
		assert_eq!(owner.read_run, None);
		assert_eq!(run_input_count(&mut **owner.tx, run).await, 1);
		let error = owner
			.finish::<()>(Err(Error::Conflict("abort pass".into())))
			.await
			.unwrap_err();
		assert!(matches!(error, Error::Conflict(_)));

		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let decisions = AuthorizationDecision::objects()
			.filter(AuthorizationDecision::field_run_id().eq(Some(run)))
			.filter(AuthorizationDecision::field_revision().eq(denied.revision))
			.filter(AuthorizationDecision::field_subject().eq(fx.agent_subject.clone()))
			.filter(AuthorizationDecision::field_action().eq("thread.read".to_owned()))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		assert_eq!(decisions.len(), 1);
		assert_eq!(decisions[0].resource_id, thread.to_string());
		assert_eq!(decisions[0].decision.0["allowed"], false);
		tx.commit().await.unwrap();

		auth.replace(
			"acme",
			denied.revision,
			prior.bundle,
			"deployment_administrator",
		)
		.await
		.unwrap();
		let mut owner = Access::begin(&fx.store, &fx.identity).await.unwrap();
		for _ in 0..2 {
			native::borrowed(deliveries::recheck(
				&mut owner,
				&f,
				&mut BTreeSet::new(),
				&mut saved,
			))
			.await
			.unwrap();
		}
		assert!(
			!saved.runtime.queues["pages"].executions["p1"].deliveries[&id].waiting_for_evidence
		);
		owner.finish(Ok(())).await.unwrap();
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, run).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		let content = &inputs.last().unwrap().content;
		assert!(
			content.starts_with("Aidash notice [delivery_updates]: "),
			"{content}"
		);
		// The notice quotes its fields as one line of JSON.
		let (_, quote) = content.split_once("\n> ").expect("quoted fields");
		let notice: Value = serde_json::from_str(quote).unwrap();
		assert_eq!(
			notice["delivery_updates"],
			json!([{
				"delivery_ref": id, "status":"verification_available", "version":1
			}])
		);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn borrowed_recheck_rejects_a_revoked_recipient_credential(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let f = fx._database.federation(fx.store.clone());
		let (mut saved, run, _, id) = held_result(&fx).await;
		let auth = crate::authorization::Authorization {
			pool: fx.store.pool.clone(),
		};
		let mut sender = fx.identity.clone();
		sender.credential_id = crate::database::test_root(async |outside| {
			auth.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
				.await
		})
		.await
		.unwrap()
		.credential
		.id;
		crate::database::test_root(async |outside| {
			auth.revoke_credential(outside, "acme", fx.identity.credential_id)
				.await
		})
		.await
		.unwrap();
		let mut owner = Access::begin(&fx.store, &sender).await.unwrap();
		let result = native::borrowed(deliveries::recheck(
			&mut owner,
			&f,
			&mut BTreeSet::new(),
			&mut saved,
		))
		.await;
		let error = owner.finish(result).await.unwrap_err();
		assert!(
			matches!(
				error,
				Error::CredentialUnauthorized(crate::error::CredentialReason::Revoked)
			),
			"{error:?}"
		);
		assert!(
			saved.runtime.queues["pages"].executions["p1"].deliveries[&id].waiting_for_evidence
		);
		assert_eq!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, run)
				.await)
			.await
			.unwrap()
			.len(),
			1
		);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn borrowed_recheck_yields_a_busy_grant_and_retries_after_release(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let f = fx._database.federation(fx.store.clone());
		let (mut saved, run, _, id) = held_result(&fx).await;
		let mut holder = fx.store.pool.begin(&fx.scope).await.unwrap();
		crate::database::lock_order::query_one(
			&mut *holder,
			crate::database::lock_order::LockResource::AuthorizationExecution,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("run_id"))
				.from(Alias::new("authorization_execution"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await
		.unwrap();

		let mut owner = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let result = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			native::borrowed(deliveries::recheck(
				&mut owner,
				&f,
				&mut BTreeSet::new(),
				&mut saved,
			)),
		)
		.await
		.expect("the pass waited on the recipient grant");
		let error = owner.finish(result).await.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		assert!(
			saved.runtime.queues["pages"].executions["p1"].deliveries[&id].waiting_for_evidence
		);
		assert_eq!(run_input_count(&mut *holder, run).await, 1);
		holder.rollback().await.unwrap();

		let mut owner = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let result = native::borrowed(deliveries::recheck(
			&mut owner,
			&f,
			&mut BTreeSet::new(),
			&mut saved,
		))
		.await;
		owner.finish(result).await.unwrap();
		assert_eq!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, run)
				.await)
			.await
			.unwrap()
			.len(),
			2
		);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn an_unfinished_recipient_read_keeps_its_denial_and_cannot_commit(
		#[future] database: DatabaseFixture,
	) {
		use super::super::recipient::Recipient;
		use crate::apps::identity::models::AuthorizationDecision;

		let fx = OutboxFixture::new(database.await).await;
		let (_, run, thread, _) = held_result(&fx).await;
		let auth = crate::authorization::Authorization {
			pool: fx.store.pool.clone(),
		};
		let current =
			crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
				.await
				.unwrap();
		let mut policy = serde_json::to_value(&current.bundle).unwrap();
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id":"no-collector-events", "effect":"deny", "subjects":{"ids":[fx.agent_subject]},
			"actions":["thread.events"], "resources":{"kinds":["thread"]}
		}));
		let denied = auth
			.replace(
				"acme",
				current.revision,
				serde_json::from_value(policy).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
		let mut owner = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let record = RunInput::read_run(&mut **owner.tx, run).await.unwrap();
		let mut retire = BTreeSet::new();
		let mut reader =
			native::borrowed(Recipient::Recheck(&mut owner, &mut retire).bind(&fx.store, &record))
				.await
				.unwrap()
				.unwrap();
		let resource = reader.thread(thread).await.unwrap();
		assert!(matches!(
			reader.require(&resource, "thread.events").await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied
			))
		));
		// Abandon the proof before its normal finish_borrow boundary.
		drop(reader);
		let error = owner.finish(Ok(())).await.unwrap_err();
		assert!(
			format!("{error:?}").contains("cancelled before completion"),
			"{error:?}"
		);
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let decisions = AuthorizationDecision::objects()
			.filter(AuthorizationDecision::field_run_id().eq(Some(run)))
			.filter(AuthorizationDecision::field_revision().eq(denied.revision))
			.filter(AuthorizationDecision::field_subject().eq(fx.agent_subject.clone()))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(decisions.len(), 1);
		assert_eq!(decisions[0].action, "thread.events");
		assert_eq!(decisions[0].decision.0["allowed"], false);
	}

	struct PendingOrigin {
		source: Uuid,
		entered: tokio::sync::Notify,
	}

	#[async_trait::async_trait]
	impl aidash_application::ports::accounts::Authority for PendingOrigin {
		async fn validate_interactive(&self, _: Uuid, _: Uuid) -> aidash_application::Result<()> {
			panic!("a recipient has no interactive session")
		}
		async fn validate_origin(&self, source: Uuid) -> aidash_application::Result<()> {
			assert_eq!(source, self.source);
			Ok(())
		}
		async fn origin_binding(
			&self,
			_: Uuid,
		) -> aidash_application::Result<aidash_domain::accounts::DurableOrigin> {
			// A new admission would see different epochs. Delivery must use (3, 2).
			Ok(aidash_domain::accounts::DurableOrigin {
				identity_id: self.source,
				account_id: Some(self.source),
				suspension_epoch: Some(4),
				source_disable_epoch: Some(3),
			})
		}
		async fn validate_bound_origin_within_t(
			&self,
			_: &aidash_domain::accounts::DurableOrigin,
		) -> aidash_application::Result<()> {
			panic!("delivery needs an online check")
		}
		async fn validate_bound_origin(
			&self,
			origin: &aidash_domain::accounts::DurableOrigin,
		) -> aidash_application::Result<()> {
			assert_eq!(origin.identity_id, self.source);
			assert_eq!(origin.account_id, Some(self.source));
			assert_eq!(origin.suspension_epoch, Some(3));
			assert_eq!(origin.source_disable_epoch, Some(2));
			self.entered.notify_one();
			std::future::pending().await
		}
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cancelling_the_online_recipient_check_never_opens_the_pass(
		#[future] database: DatabaseFixture,
	) {
		use aidash_application::ports::authorization::dashboard::{AccountPolicy, Issuer};
		use std::sync::Arc;

		let mut fx = OutboxFixture::new(database.await).await;
		let (_, run, _, _) = held_result(&fx).await;
		let source = Uuid::new_v4();
		let mapping = Uuid::new_v4();
		let issuer = "https://issuer.example.test";
		let mut tx = fx._database.begin_fixture().await;
		for insert in [
			Query::insert()
				.into_table(Alias::new("dashboard_identities"))
				.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
				.values_panic([
					Expr::value(source),
					Expr::value(issuer),
					Expr::value("alice"),
					Expr::value(chrono::Utc::now()),
				])
				.to_string(PostgresQueryBuilder),
			Query::insert()
				.into_table(Alias::new("dashboard_mappings"))
				.columns(
					["id", "identity_id", "tenant", "subject", "credential_id"].map(Alias::new),
				)
				.values_panic([
					Expr::value(mapping),
					Expr::value(source),
					Expr::value("acme"),
					Expr::value("alice"),
					Expr::value(fx.identity.credential_id),
				])
				.to_string(PostgresQueryBuilder),
			Query::insert()
				.into_table(Alias::new("dashboard_execution_origins"))
				.columns(
					[
						"run_id",
						"tenant",
						"identity_id",
						"mapping_id",
						"account_id",
						"suspension_epoch",
						"source_disable_epoch",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run),
					Expr::value("acme"),
					Expr::value(source),
					Expr::value(mapping),
					Expr::value(source),
					Expr::value(3_i64),
					Expr::value(2_i64),
				])
				.to_string(PostgresQueryBuilder),
		] {
			native::query(&insert).execute(&mut *tx).await.unwrap();
		}
		tx.commit().await.unwrap();
		let authority = Arc::new(PendingOrigin {
			source,
			entered: tokio::sync::Notify::new(),
		});
		fx.store.pool = fx
			.store
			.pool
			.clone()
			.with_dashboard_policy(Some(AccountPolicy {
				authority: Some(authority.clone()),
				issuers: Arc::new(Issuer(issuer.into())),
				personal_tenants: false,
				demo_data: false,
			}));
		let mut pass = std::pin::pin!(Access::begin(&fx.store, &fx.identity));
		tokio::select! {
		  _ = &mut pass => panic!("origin was bypassed"),
		  () = authority.entered.notified() => (),
		  () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("the online check was never reached"),
		}
		// Keep the suspended future alive while a concurrent revoker takes the row.
		let mut revoker = fx._database.begin_fixture().await;
		let query = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("dashboard_identities"))
			.and_where(Expr::col("id").eq(Expr::value(source)))
			.to_owned();
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
		assert!(
			lock_order::query_optional(
				&mut *revoker,
				LockResource::DashboardIdentities,
				vec![LockKey::Uuid(source)],
				LockMode::Update,
				Some(NonBlocking::Nowait),
				query,
				None,
			)
			.await
			.unwrap()
			.is_some()
		);
		revoker.rollback().await.unwrap();
		assert_eq!(
			crate::database::test_root(async |outside| fx
				.store
				.run_inputs(outside, &fx.scope, run)
				.await)
			.await
			.unwrap()
			.len(),
			1
		);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn busy_second_receiver_rolls_back_both_notices_but_not_a_sibling(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let (task, first) = fx
			.seed_member_run(
				fx.create_thread("Collector").await,
				"collector",
				SeedState::Live,
			)
			.await;
		let (_, second) = fx
			.seed_member_run(
				fx.create_thread("Conductor").await,
				"conductor",
				SeedState::Live,
			)
			.await;
		let (item, _) = fx
			.seed_member_run(
				fx.create_thread("Item").await,
				"item",
				SeedState::TerminalFailed,
			)
			.await;
		let snapshot = || {
			let mut saved = empty_saved(collector_topology(), Some(second));
			saved
				.runtime
				.members
				.insert("collector".into(), test_member(task, Some(first)));
			add_completed_item(&mut saved, "pages", "worker", "p1", "w1", item, "collector");
			saved
		};
		let notices = || {
			vec![
				Notice {
					recipient: Some("collector".into()),
					messages: vec![NoticeText::agent("page one")],
					pieces: Vec::new(),
				},
				Notice {
					recipient: None,
					messages: vec![NoticeText::agent("wave one")],
					pieces: Vec::new(),
				},
			]
		};
		let mut holder = fx.store.pool.begin_elsewhere(&fx.scope).await.unwrap();
		RunInput::locked_run(&mut *holder, second).await.unwrap();
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let mut saved = snapshot();
		let error = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			deliver_or_defer_item_notices(
				&fx.store,
				&mut tx,
				&mut saved,
				fx.card_id,
				"pages",
				"p1",
				notices(),
			),
		)
		.await
		.expect("settlement waited for a busy Conductor")
		.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		assert!(
			saved.runtime.queues["pages"].executions["p1"]
				.deliveries
				.values()
				.all(Delivery::delivered)
		);
		tx.rollback().await.unwrap();
		for run in [first, second] {
			assert!(
				crate::database::test_root(async |outside| fx
					.store
					.run_inputs(outside, &fx.scope, run)
					.await)
				.await
				.unwrap()
				.is_empty()
			);
		}

		// Even the inner savepoint for a blocker notice must preserve 55P03.
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let error = notify_conductor_blocker(
			&fx.store,
			&mut tx,
			&saved,
			"pages",
			Some("p1"),
			Some("collector"),
			BLOCKER_DENIED,
		)
		.await
		.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		tx.rollback().await.unwrap();

		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		notify_run_caused(
			&fx.store,
			&mut tx,
			first,
			&[aidash_domain::agent_result::NoticeText::agent("page two")],
			format!("{TEAM_NOTICE_PREFIX}queue:pages:p2:0"),
			None,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		holder.rollback().await.unwrap();
		for _ in 0..2 {
			let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
			let mut saved = snapshot();
			deliver_or_defer_item_notices(
				&fx.store,
				&mut tx,
				&mut saved,
				fx.card_id,
				"pages",
				"p1",
				notices(),
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, first).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 2);
		assert_eq!(
			inputs
				.iter()
				.filter(|input| input.content.contains("page one"))
				.count(),
			1
		);
		assert_eq!(
			inputs
				.iter()
				.filter(|input| input.content.contains("page two"))
				.count(),
			1
		);
		let inputs = crate::database::test_root(async |outside| {
			fx.store.run_inputs(outside, &fx.scope, second).await
		})
		.await
		.unwrap();
		assert_eq!(inputs.len(), 1);
		assert!(inputs[0].content.contains("wave one"));
	}

	#[rstest::rstest]
	#[case::closing(SeedState::Finalizing, BLOCKER_CLOSING)]
	#[case::cancelled_control(SeedState::CancelledControl, BLOCKER_ENDED)]
	#[case::failure_delivery(SeedState::FailureDelivery, BLOCKER_ENDED)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn closing_and_cancelled_runs_hold_delivery_without_writing_ledger(
		#[future] database: DatabaseFixture,
		#[case] seed_state: SeedState,
		#[case] expected_blocker: &str,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let item_thread = fx.create_thread("ItemThread").await;
		let collector_thread = fx.create_thread("CollectorThread").await;
		let (collector_task, collector_run) = fx
			.seed_member_run(collector_thread, "collector", seed_state)
			.await;
		let (item_task, _) = fx
			.seed_member_run(item_thread, "item", SeedState::TerminalFailed)
			.await;

		let mut saved = empty_saved(collector_topology(), None);
		saved.runtime.members.insert(
			"collector".into(),
			test_member(collector_task, Some(collector_run)),
		);
		let delivery_id = add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"w1",
			item_task,
			"collector",
		);

		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		deliver_or_defer_item_notices(
			&fx.store,
			&mut tx,
			&mut saved,
			fx.card_id,
			"pages",
			"p1",
			vec![Notice {
				recipient: Some("collector".into()),
				messages: vec![referenced(delivery_id, "page 1 done")],
				pieces: Vec::new(),
			}],
		)
		.await
		.unwrap();

		assert_eq!(run_input_count(&mut *tx, collector_run).await, 0);
		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(exec.phase, ItemPhase::Completed);
		assert!(!exec.deliveries[&delivery_id].delivered());
		assert!(exec.deliveries[&delivery_id].waiting_for_evidence);
		assert_eq!(exec.pending_notices.len(), 1);
		assert!(exec.history.iter().any(|e| {
			e.operation == "delivery_blocked"
				&& e.to.as_deref() == Some("collector")
				&& e.reason.as_deref() == Some(expected_blocker)
		}));
		assert!(!settled(&saved.document, &saved.runtime));

		let verified = verified_item_deliveries(&mut *tx, &saved, "pages", "p1", exec)
			.await
			.unwrap();
		assert!(!verified.all_verified);
		assert_eq!(verified.outstanding.len(), 1);
		assert_eq!(verified.outstanding[0]["recipient"], json!("collector"));
		assert_eq!(verified.outstanding[0]["reason"], json!(expected_blocker));
		tx.commit().await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn terminal_and_missing_collector_hold_without_replaying_to_healthy_sibling(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let item_thread = fx.create_thread("ItemThread").await;
		let sibling_thread = fx.create_thread("SiblingItemThread").await;
		let collector_thread = fx.create_thread("CollectorThread").await;
		let other_thread = fx.create_thread("OtherThread").await;
		let conductor_thread = fx.create_thread("ConductorThread").await;

		let (_, conductor_run) = fx
			.seed_member_run(conductor_thread, "conductor", SeedState::Live)
			.await;
		let (ended_task, ended_run) = fx
			.seed_member_run(collector_thread, "ended", SeedState::TerminalFailed)
			.await;
		let (other_task, other_run) = fx
			.seed_member_run(other_thread, "other_seat", SeedState::Live)
			.await;
		let (item_task, _) = fx
			.seed_member_run(item_thread, "item", SeedState::TerminalFailed)
			.await;
		let (sibling_item_task, _) = fx
			.seed_member_run(sibling_thread, "sibling_item", SeedState::TerminalFailed)
			.await;

		let mut saved = empty_saved(collector_topology(), Some(conductor_run));
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(ended_task, Some(ended_run)));
		saved.runtime.members.insert(
			"other_seat".into(),
			test_member(other_task, Some(other_run)),
		);

		let p1_delivery = add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"w1",
			item_task,
			"collector",
		);
		saved
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap()
			.pending_notices
			.push(PendingItemNotice {
				recipient: Some("collector".into()),
				messages: vec![referenced(p1_delivery, "page 1 done")],
				pieces: Vec::new(),
			});

		let s1_delivery = add_completed_item(
			&mut saved,
			"sibling",
			"sibling_worker",
			"s1",
			"w-sib",
			sibling_item_task,
			"other_seat",
		);
		saved
			.runtime
			.queues
			.get_mut("sibling")
			.unwrap()
			.executions
			.get_mut("s1")
			.unwrap()
			.pending_notices
			.push(PendingItemNotice {
				recipient: Some("other_seat".into()),
				messages: vec![referenced(s1_delivery, "sibling s1 done")],
				pieces: Vec::new(),
			});

		// 1. Terminal collector holds `p1` without writing to `ended_run` or replaying to
		//    `other_seat`, while healthy sibling `s1` delivers cleanly to `other_seat`.
		{
			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			let changed = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
				.await
				.unwrap();
			assert!(changed);
			assert_eq!(run_input_count(&mut **access.tx, ended_run).await, 0);
			assert_eq!(run_input_count(&mut **access.tx, other_run).await, 1);

			let p1_exec = &saved.runtime.queues["pages"].executions["p1"];
			assert_eq!(p1_exec.pending_notices.len(), 1);
			assert!(p1_exec.history.iter().any(|e| {
				e.operation == "delivery_blocked"
					&& e.to.as_deref() == Some("collector")
					&& e.reason.as_deref() == Some(BLOCKER_ENDED)
			}));

			let s1_exec = &saved.runtime.queues["sibling"].executions["s1"];
			assert!(s1_exec.pending_notices.is_empty());
			assert!(s1_exec.deliveries[&s1_delivery].delivered());
			assert!(!settled(&saved.document, &saved.runtime));

			let s1_contents: Vec<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("content"))
					.from(Alias::new("run_inputs"))
					.and_where(Expr::col("run_id").eq(Expr::value(other_run)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **access.tx)
			.await
			.unwrap();
			assert_eq!(s1_contents.len(), 1);
			assert!(s1_contents[0].contains("sibling s1 done"));
			assert!(!s1_contents[0].contains("page 1 done"));
			access.finish(Ok(())).await.unwrap();
		}

		// 2. Removing the collector seat holds with BLOCKER_MISSING and still never replays `p1`
		//    or duplicates `s1` on `other_seat`.
		let _ = saved.runtime.members.remove("collector").unwrap();
		{
			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			let changed = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
				.await
				.unwrap();
			assert!(changed);
			assert!(
				saved.runtime.queues["pages"].executions["p1"]
					.history
					.iter()
					.any(|e| {
						e.operation == "delivery_blocked"
							&& e.to.as_deref() == Some("collector")
							&& e.reason.as_deref() == Some(BLOCKER_MISSING)
					})
			);
			assert_eq!(run_input_count(&mut **access.tx, other_run).await, 1);
			access.finish(Ok(())).await.unwrap();
		}
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn reconcile_recovers_deferred_and_legacy_deliveries_idempotently(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let item_thread = fx.create_thread("ItemThread").await;
		let collector_thread = fx.create_thread("CollectorThread").await;
		let conductor_thread = fx.create_thread("ConductorThread").await;

		let (_, conductor_run) = fx
			.seed_member_run(conductor_thread, "conductor", SeedState::Live)
			.await;
		let (ended_task, _) = fx
			.seed_member_run(collector_thread, "ended", SeedState::TerminalFailed)
			.await;
		let (live_task, live_run) = fx
			.seed_member_run(collector_thread, "replacement", SeedState::Live)
			.await;
		let (item_task, _) = fx
			.seed_member_run(item_thread, "item", SeedState::TerminalFailed)
			.await;

		let mut saved = empty_saved(collector_topology(), Some(conductor_run));
		saved
			.runtime
			.members
			.insert("collector".into(), test_member(live_task, Some(live_run)));

		let p1_delivery = add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"w1",
			item_task,
			"collector",
		);
		{
			let exec = saved
				.runtime
				.queues
				.get_mut("pages")
				.unwrap()
				.executions
				.get_mut("p1")
				.unwrap();
			exec.pending_notices.push(PendingItemNotice {
				recipient: Some("collector".into()),
				messages: vec![referenced(p1_delivery, "page 1 done")],
				pieces: Vec::new(),
			});
			exec.deliveries
				.get_mut(&p1_delivery)
				.unwrap()
				.waiting_for_evidence = true;
		}

		// 1. Replacement live collector receives deferred `p1` notice + ledger row once,
		//    and repeating `reconcile` is idempotent.
		{
			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			let changed =
				native::borrowed(reconcile(&mut access, &fx.store, fx.card_id, &mut saved))
					.await
					.unwrap();
			assert!(changed);
			assert_eq!(run_input_count(&mut **access.tx, live_run).await, 1);

			let repeated = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
				.await
				.unwrap();
			assert!(!repeated);
			assert_eq!(run_input_count(&mut **access.tx, live_run).await, 1);

			let exec = &saved.runtime.queues["pages"].executions["p1"];
			assert!(exec.pending_notices.is_empty());
			assert!(exec.deliveries[&p1_delivery].delivered());
			assert!(settled(&saved.document, &saved.runtime));

			let verified = verified_item_deliveries(&mut **access.tx, &saved, "pages", "p1", exec)
				.await
				.unwrap();
			assert!(verified.all_verified);
			assert!(verified.outstanding.is_empty());
			access.finish(Ok(())).await.unwrap();
		}

		// 2. Legacy completed item claiming Member delivery without a `run_inputs` row stays
		//    unverified until `reconcile` recovers it once from its keyed completion message.
		{
			let legacy_delivery = add_completed_item(
				&mut saved,
				"pages",
				"worker",
				"p2",
				"w2",
				item_task,
				"collector",
			);
			let q = saved.runtime.queues.get_mut("pages").unwrap();
			assert_eq!(q.state.items["p2"].attempts, 1);
			let p2_exec = q.executions.get_mut("p2").unwrap();
			p2_exec.push_event(
				"deliver",
				None,
				Some("collector".into()),
				None,
				None,
				None,
				None,
			);
			p2_exec
				.deliveries
				.get_mut(&legacy_delivery)
				.unwrap()
				.destination = Destination::Member {
				task: ended_task,
				message: Uuid::new_v4(),
			};

			let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
			let _ = Message::insert_fixture(
				&mut **access.tx,
				item_thread,
				"system",
				"legacy completion payload",
				&super::super::item_completion_key(item_task, 1),
				None,
			)
			.await
			.unwrap();
			let unverified = verified_item_deliveries(
				&mut **access.tx,
				&saved,
				"pages",
				"p2",
				&saved.runtime.queues["pages"].executions["p2"],
			)
			.await
			.unwrap();
			assert!(!unverified.all_verified);
			assert_eq!(
				unverified.outstanding[0]["reason"],
				json!("missing_ledger_delivery")
			);

			let changed = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
				.await
				.unwrap();
			assert!(changed);
			assert_eq!(run_input_count(&mut **access.tx, live_run).await, 2);

			let repeated = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
				.await
				.unwrap();
			assert!(!repeated);
			assert_eq!(run_input_count(&mut **access.tx, live_run).await, 2);

			let recovered = verified_item_deliveries(
				&mut **access.tx,
				&saved,
				"pages",
				"p2",
				&saved.runtime.queues["pages"].executions["p2"],
			)
			.await
			.unwrap();
			assert!(recovered.all_verified);
			assert!(settled(&saved.document, &saved.runtime));
			access.finish(Ok(())).await.unwrap();
		}
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn reconcile_delivers_notice_held_on_cancelled_item_after_recipient_recovers(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let item_thread = fx.create_thread("ItemThread").await;
		let collector_thread = fx.create_thread("CollectorThread").await;
		let (collector_task, collector_run) = fx
			.seed_member_run(collector_thread, "collector", SeedState::Live)
			.await;
		let (item_task, _) = fx
			.seed_member_run(item_thread, "item", SeedState::TerminalFailed)
			.await;

		let mut saved = empty_saved(collector_topology(), None);
		saved.runtime.members.insert(
			"collector".into(),
			test_member(collector_task, Some(collector_run)),
		);
		let delivery_id = add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"w1",
			item_task,
			"collector",
		);
		{
			// A circuit breaker cancelled the item, then a pass notice was held
			// because the collector could not receive it at that moment.
			let q = saved.runtime.queues.get_mut("pages").unwrap();
			q.state.items.get_mut("p1").unwrap().status = QueueItemStatus::Cancelled;
			let exec = q.executions.get_mut("p1").unwrap();
			exec.phase = ItemPhase::Cancelled;
			exec.pending_notices.push(PendingItemNotice {
				recipient: Some("collector".into()),
				messages: vec![referenced(delivery_id, "page 1 done")],
				pieces: Vec::new(),
			});
			exec.deliveries
				.get_mut(&delivery_id)
				.unwrap()
				.waiting_for_evidence = true;
		}
		assert!(!settled(&saved.document, &saved.runtime));

		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let changed = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		assert!(changed);
		assert_eq!(run_input_count(&mut **access.tx, collector_run).await, 1);

		let repeated = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		assert!(!repeated);
		assert_eq!(run_input_count(&mut **access.tx, collector_run).await, 1);

		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(exec.phase, ItemPhase::Cancelled);
		assert!(exec.pending_notices.is_empty());
		assert!(exec.deliveries[&delivery_id].delivered());
		assert!(settled(&saved.document, &saved.runtime));
		access.finish(Ok(())).await.unwrap();
	}

	#[test]
	fn conductor_and_node_notice_keys_carry_the_card() {
		let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
		let raw = format!("{TEAM_NOTICE_PREFIX}queue:pages:page-1:0");
		assert_eq!(
			card_notice_key(first, &raw),
			format!("{TEAM_NOTICE_PREFIX}queue:{first}:pages:page-1:0")
		);
		assert_eq!(
			card_notice_key(first, &raw),
			super::super::item_notice_key(first, "pages", "page-1", "queue", 0)
		);
		assert_ne!(card_notice_key(first, &raw), card_notice_key(second, &raw));
	}

	#[test]
	fn paused_collector_accepts_input_and_reports_intervention_without_ending() {
		use aidash_domain::{
			ControlSource, RecoveryState, RunControl, RunState,
			run_state::{TerminalState, ThinkingState, ToolCallState, WaitingState},
		};
		let make_run = |state: RunState,
		                control: RunControl,
		                control_source: ControlSource,
		                ledger_worker_ready: bool,
		                lease_owner: Option<Uuid>| Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			node: aidash_domain::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap(),
			home_node: "aidash://home/brave-otter-k3m9q2xa".into(),
			agent_id: "collector".into(),
			agent_version: "1.0.0".into(),
			state_version: Default::default(),
			state,
			recovery: RecoveryState::default(),
			control,
			control_revision: 0,
			control_source,
			context: aidash_domain::context::Context::default(),
			step: 1,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready,
			causes: Default::default(),
			lease_owner,
			updated_at: chrono::Utc::now(),
		};

		let paused = make_run(
			RunState::Thinking(ThinkingState::default()),
			RunControl::Paused,
			ControlSource::System,
			true,
			None,
		);
		assert_eq!(classify_recipient_admission(&paused, false), Ok(()));
		let summary = InterventionKind::ContextUnreducible.summary(Uuid::new_v4(), true);
		let info =
			classify_recipient_intervention(&paused, Some(&summary), None, "accept").unwrap();
		assert_eq!(info.kind, InterventionKind::ContextUnreducible);
		assert_eq!(info.input_admission, "accept");
		assert_eq!(
			info.marker,
			format!("intervention:{}", summary.intervention_id)
		);
		let denied_info =
			classify_recipient_intervention(&paused, Some(&summary), None, "refuse").unwrap();
		assert_eq!(denied_info.input_admission, "refuse");
		let deferred_info =
			classify_recipient_intervention(&paused, Some(&summary), None, "defer").unwrap();
		assert_eq!(deferred_info.input_admission, "defer");
		// Tenant deletion owns progress responsibility during grace period (ADR 0060).
		assert!(
			classify_recipient_intervention(
				&paused,
				Some(&summary),
				Some(Uuid::new_v4()),
				"accept"
			)
			.is_none()
		);

		let allowance_wait = make_run(
			RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
				resets_at: None,
				resume: Default::default(),
			})),
			RunControl::Active,
			ControlSource::System,
			true,
			None,
		);
		assert_eq!(classify_recipient_admission(&allowance_wait, false), Ok(()));
		assert_eq!(
			classify_recipient_intervention(&allowance_wait, None, None, "accept")
				.unwrap()
				.kind,
			InterventionKind::ExternalAgentAllowance
		);

		let completed = make_run(
			RunState::Completed(TerminalState {}),
			RunControl::Active,
			ControlSource::System,
			true,
			None,
		);
		assert_eq!(
			classify_recipient_admission(&completed, false),
			Err(BLOCKER_ENDED)
		);
		let finalizing = ToolCallState {
			finalizing: true,
			..Default::default()
		};
		let closing = make_run(
			RunState::ToolCall(Box::new(finalizing)),
			RunControl::Active,
			ControlSource::System,
			true,
			None,
		);
		assert_eq!(
			classify_recipient_admission(&closing, false),
			Err(BLOCKER_CLOSING)
		);
		let leased = make_run(
			RunState::Thinking(ThinkingState::default()),
			RunControl::Active,
			ControlSource::System,
			false,
			Some(Uuid::new_v4()),
		);
		assert_eq!(
			classify_recipient_admission(&leased, false),
			Err(BLOCKER_LEASED)
		);
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn conductor_notice_refuses_a_busy_conductor_instead_of_waiting(
		#[future] database: DatabaseFixture,
	) {
		let fx = OutboxFixture::new(database.await).await;
		let item_thread = fx.create_thread("ItemThread").await;
		let conductor_thread = fx.create_thread("ConductorThread").await;
		let (item_task, _) = fx
			.seed_member_run(item_thread, "item", SeedState::Live)
			.await;
		let (_, conductor_run) = fx
			.seed_member_run(conductor_thread, "conductor", SeedState::Live)
			.await;
		let mut saved = empty_saved(collector_topology(), Some(conductor_run));
		add_completed_item(
			&mut saved,
			"pages",
			"worker",
			"p1",
			"w1",
			item_task,
			"collector",
		);
		{
			let exec = saved
				.runtime
				.queues
				.get_mut("pages")
				.unwrap()
				.executions
				.get_mut("p1")
				.unwrap();
			exec.deliveries.clear();
			exec.pending_notices.push(PendingItemNotice {
				recipient: None,
				messages: vec![NoticeText::agent("page 1 done")],
				pieces: Vec::new(),
			});
		}

		let mut holder = fx.store.pool.begin(&fx.scope).await.unwrap();
		RunInput::locked_run(&mut *holder, conductor_run)
			.await
			.unwrap();

		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let err = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			reconcile(&mut access, &fx.store, fx.card_id, &mut saved),
		)
		.await
		.expect("outbox reconcile waited on a busy Conductor Run")
		.unwrap_err();
		assert!(
			err.has_database_code("55P03") && err.is_transient_database(),
			"{err:?}"
		);
		let _ = access.finish(Err::<(), _>(err)).await;
		{
			let q = &saved.runtime.queues["pages"];
			assert_eq!(q.state.items["p1"].status, QueueItemStatus::Completed);
			let exec = &q.executions["p1"];
			assert_eq!(exec.phase, ItemPhase::Completed);
			assert_eq!(exec.pending_notices.len(), 1);
		}
		holder.rollback().await.unwrap();

		let mut access = Access::begin(&fx.store, &fx.identity).await.unwrap();
		let changed = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		assert!(changed);
		assert_eq!(run_input_count(&mut **access.tx, conductor_run).await, 1);

		let repeated = reconcile(&mut access, &fx.store, fx.card_id, &mut saved)
			.await
			.unwrap();
		assert!(!repeated);
		assert_eq!(run_input_count(&mut **access.tx, conductor_run).await, 1);
		let exec = &saved.runtime.queues["pages"].executions["p1"];
		assert_eq!(exec.phase, ItemPhase::Completed);
		assert!(exec.pending_notices.is_empty());
		access.finish(Ok(())).await.unwrap();
	}
}
