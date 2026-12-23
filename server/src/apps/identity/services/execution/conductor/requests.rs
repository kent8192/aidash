//! The Card Writer's Conductor Requests (ADR 0240 §1, §2, §6).
//!
//! A Card's ledger is read and written only while the transaction holds the
//! Card's head (`card_heads`). The Card is the Conductor's Thread: the Root
//! Task Plan's Thread, or for a Task-Plan-less team the Thread its Conductor
//! runs on. Every ledger change commits, in the same transaction, the effects
//! the domain reducer returned: a wake RunInput for the Conductor or a
//! durable pending wake on opening, and on resolution an active reply
//! RunInput, a durable `PendingDelivery`, or a formal terminal closure.
//! Stage changes are mirrored into the Subnode Journals that routed the
//! requests, and `conductor_request.opened` / `conductor_request.resolved`
//! events are recorded last (ADR 0220).
//!
//! Lock order (ADR 0240 §6): the Card's head before any Subnode head, both
//! before any Run row, recipient FK parents before inbox heads, and the event
//! sequence last. A caller that holds a Run lock reaches here only when it took
//! the Card's head before it, as a team tool call does.
use super::*;
use crate::{
	apps::execution::models::{CardHead, ConductorRequestLedgerRow, RunInput},
	database::lock_order::LockMode,
	store::Store,
};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::request::RequestRefusal;
use aidash_domain::{
	conductor_request::{
		ConductorRequest, ConductorRequestEffect, ConductorRequestId, ConductorRequestKind,
		ConductorRequestLedger, ConductorSeat, DeliveryState, LedgerCommand, LedgerRefusal,
		OwedReply, ReaderRun, RecipientSeat, RequestOrigin, RequestRecipient,
		RequestResolutionOutcome, RequestStage, ResumeEligibility, SeatHolder, TerminalClosure,
		WaitCommit,
	},
	conductor_wait::{AbandoningWait, CardWaitSnapshot, ConductorWaitDenial, ConductorWaitIntent},
	run_input::{CONDUCTOR_REPLY_PREFIX, CONDUCTOR_REQUEST_PREFIX},
	run_state::{InputAdmission, RunActivity, WaitResolverSummary},
	topology::{
		journal::{AdmissionPolicy, Change as JournalChange},
		team::deadlock::{ProgressOwner, WaitGraph, WaitNode},
	},
};
use reinhardt::db::backends::TransactionExecutor;
use std::collections::BTreeSet;

#[path = "requests/intake.rs"]
pub(crate) mod intake;
#[path = "requests/resolution.rs"]
pub(crate) mod resolution;

/// The Card of the team whose Journal is kept on `team_card` (the Subnode
/// Card): its parent Card, or `team_card` itself for a Task-Plan-less team.
pub(crate) async fn card_of_team(
	tx: &mut dyn TransactionExecutor,
	team_card: Uuid,
) -> Result<Uuid> {
	Ok(parent_card(tx, team_card).await?.unwrap_or(team_card))
}

pub(crate) async fn parent_card(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
	.map(Option::flatten)
}

/// The Journal stream (Subnode Card Thread) of the Subnode `subnode`.
pub(crate) async fn team_card(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column((Alias::new("threads"), Alias::new("card_thread_id")))
			.from(Alias::new("subnodes"))
			.inner_join(
				Alias::new("threads"),
				Expr::col((Alias::new("threads"), Alias::new("id")))
					.equals((Alias::new("subnodes"), Alias::new("thread_id"))),
			)
			.and_where(
				Expr::col((Alias::new("subnodes"), Alias::new("id"))).eq(Expr::value(subnode)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
	.map(Option::flatten)
}

/// The Card's Conductor Run: the Run of the Card's latest Root Task.
pub(crate) async fn conductor_run(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
) -> Result<Option<Run>> {
	let id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column((Alias::new("task_executions"), Alias::new("id")))
			.from(Alias::new("task_executions"))
			.inner_join(
				Alias::new("tasks"),
				Expr::col((Alias::new("tasks"), Alias::new("id")))
					.equals((Alias::new("task_executions"), Alias::new("task_id"))),
			)
			.and_where(
				Expr::col((Alias::new("tasks"), Alias::new("thread_id"))).eq(Expr::value(card)),
			)
			.and_where(Expr::col((Alias::new("tasks"), Alias::new("parent_id"))).is_null())
			.order_by(
				(Alias::new("task_executions"), Alias::new("created_at")),
				reinhardt::query::Order::Desc,
			)
			.order_by(
				(Alias::new("task_executions"), Alias::new("id")),
				reinhardt::query::Order::Desc,
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match id {
		Some(id) => Ok(Some(RunInput::read_run(tx, id).await?)),
		None => Ok(None),
	}
}

/// The latest Run of `task`, if it has one.
async fn task_run(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<Option<Run>> {
	let id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.order_by(Alias::new("id"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match id {
		Some(id) => Ok(Some(RunInput::read_run(tx, id).await?)),
		None => Ok(None),
	}
}

/// The inbox admission of `run` now (the predicate the inbox applies), read
/// without its locks.
async fn admission(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<InputAdmission> {
	let terminal: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	let task_terminal = terminal
		.as_deref()
		.is_some_and(|status| matches!(status, "COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"));
	Ok(run.input_admission(
		task_terminal,
		run.ledger_worker_ready,
		run.lease_owner.is_some(),
	))
}

/// Whether `run` takes a new input now.
async fn accepts_inputs(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<bool> {
	Ok(matches!(admission(tx, run).await?, InputAdmission::Accept))
}

/// Why no request opens now, while the Card's Conductor ends.
pub(crate) const CARD_ENDING: &str =
	"The Card is completing: its Conductor takes no new Conductor Requests.";

/// Refuse a new request while the Card's Conductor is settling its end or
/// its Root Task is over (ADR 0240 §6, lock invariant 4). Normal completion
/// takes the Card's head before it checks for open requests and keeps it to
/// its commit, and every intake takes that head first, so a request either
/// opens before the completion's check (which then refuses the completion)
/// or is refused here: none is left behind a Card that ended.
pub(crate) async fn refuse_if_ending(
	tx: &mut dyn TransactionExecutor,
	conductor: &Run,
) -> Result<()> {
	use aidash_domain::run_state::InputRefusal;
	match admission(tx, conductor).await? {
		InputAdmission::Refuse(InputRefusal::SettleWait | InputRefusal::TaskTerminal) => {
			Err(Error::ToolRefused(
				RequestRefusal::CardEnding {
					words: CARD_ENDING.into(),
				}
				.refused(),
			))
		}
		_ => Ok(()),
	}
}

/// Whether new Conductor Requests are admitted on `card`: the Deployment's
/// phase-2 switch is on and the Card's Conductor is a local Run bound to the
/// tool set with `request_reply` (ADR 0240 §8). Returns that Conductor.
pub(crate) async fn contract(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
) -> Result<Option<Run>> {
	if !store.conductor_requests_enabled() {
		return Ok(None);
	}
	let Some(conductor) = conductor_run(tx, card).await? else {
		return Ok(None);
	};
	Ok(
		(conductor.is_local(store.deployment.as_str()) && binds_requests(&conductor))
			.then_some(conductor),
	)
}

/// Whether `run` is a Conductor Run bound to the tool set with
/// `request_reply` (ADR 0240 §8). Another agent's version number never
/// counts, even when it reads the same.
pub(crate) fn binds_requests(run: &Run) -> bool {
	run.agent_id == aidash_domain::tool::conductor::ID
		&& aidash_domain::tool::conductor::supports_conductor_requests(&run.agent_version)
}

/// Whether the Card's Root Task is over, so no Conductor will decide again.
async fn card_ended(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
	let (roots, open): (i64, i64) = native::query_as(
		&Query::select()
			.expr_as(Expr::cust("COUNT(*)"), Alias::new("roots"))
			.expr_as(
				Expr::cust(
					"COUNT(*) FILTER (WHERE status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'ABANDONED'))",
				),
				Alias::new("open"),
			)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("parent_id").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["roots", "open"])
	.fetch_one(tx)
	.await?;
	Ok(roots > 0 && open == 0)
}

/// Where the Card's Conductor can take a wake now.
async fn seat(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<ConductorSeat> {
	let Some(run) = conductor_run(tx, card).await? else {
		return Ok(ConductorSeat::Absent);
	};
	if accepts_inputs(tx, &run).await? {
		Ok(ConductorSeat::Accepting { run: run.id })
	} else if run.phase().is_terminal() {
		Ok(ConductorSeat::Absent)
	} else {
		Ok(ConductorSeat::Busy { run: run.id })
	}
}

/// A Card's ledger as the Card Writer holds it in one transaction.
pub(crate) struct CardLedger {
	pub(crate) ledger: ConductorRequestLedger,
	revision: i64,
	stored: bool,
	/// The lock a Run that receives a notice needs in this transaction. A held
	/// lock never gets stronger (ADR 0256), so a delivery takes at once what a
	/// later step asks for.
	recipient_lock: LockMode,
	/// The Run this transaction acts for, which can be such a recipient itself,
	/// and the lock it needs on that Run.
	own_run: Option<(Uuid, LockMode)>,
}

impl CardLedger {
	fn recipient_lock(&self, run: Uuid) -> LockMode {
		match self.own_run {
			Some((own, lock)) if own == run => lock,
			_ => self.recipient_lock,
		}
	}

	pub(crate) fn card(&self) -> Uuid {
		self.ledger.card()
	}

	pub(crate) fn open_ids(&self) -> Vec<ConductorRequestId> {
		self.ledger
			.open_requests()
			.map(ConductorRequest::id)
			.collect()
	}

	/// Whether a requester still waits for a decision or for its reply.
	fn owes(&self) -> bool {
		self.ledger
			.requests()
			.any(|request| request.stage().is_outstanding())
	}
}

/// Lock the Card's head and read its ledger. A Card without a row gets an
/// empty ledger that is written only once something changes.
pub(crate) async fn lock(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
) -> Result<Option<CardLedger>> {
	if !CardHead::lock_ordered(&mut *tx, card).await? {
		return Ok(None);
	}
	Ok(Some(read(tx, card).await?))
}

/// Read the Card's ledger. The caller holds the Card's head.
pub(crate) async fn read(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<CardLedger> {
	Ok(match ConductorRequestLedgerRow::load(tx, card).await? {
		Some(stored) => CardLedger {
			ledger: stored.ledger,
			revision: stored.revision,
			stored: true,
			recipient_lock: LockMode::KeyShare,
			own_run: None,
		},
		None => CardLedger {
			ledger: ConductorRequestLedger::new(card, ConductorSeat::Absent),
			revision: 0,
			stored: false,
			recipient_lock: LockMode::KeyShare,
			own_run: None,
		},
	})
}

/// The request `id` of `ledger`.
pub(crate) fn entry(
	ledger: &ConductorRequestLedger,
	id: ConductorRequestId,
) -> Option<&ConductorRequest> {
	ledger.requests().find(|request| request.id() == id)
}

fn refusal(reason: LedgerRefusal) -> Error {
	match reason {
		LedgerRefusal::UnknownRequest(_) => Error::NotFound(reason.to_string()),
		LedgerRefusal::Invalid(_)
		| LedgerRefusal::EmptyAdmissionKey
		| LedgerRefusal::EmptyResolves => Error::ToolRefused(
			CallRefusal::LedgerNotAccepted {
				words: reason.to_string(),
			}
			.refused(),
		),
		_ => Error::ToolRefused(
			RequestRefusal::Ledger {
				words: reason.to_string(),
			}
			.refused(),
		),
	}
}

/// A Subnode Journal the caller already holds in memory, so the Card Writer
/// mirrors stages into it instead of a stale second copy.
pub(crate) struct HeldTeam<'a> {
	pub(crate) subnode: Uuid,
	pub(crate) team: &'a mut Saved,
}

/// Decide `command` on the Card's ledger and commit everything it implies:
/// the effects, the Journal stage mirrors, the ledger row and the events.
/// `by` is the Run that decides it; what it wrote is delivered as its output,
/// so a reader's recheck follows what that Run read (ADR 0221).
pub(crate) async fn decide(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &mut CardLedger,
	command: LedgerCommand,
	by: Option<Uuid>,
	mut held: Option<HeldTeam<'_>>,
) -> Result<Vec<ConductorRequestEffect>> {
	hold_streams(&mut *tx, &ledger.ledger, held.as_ref()).await?;
	let before = ledger.ledger.clone();
	let mut effects = refresh(store, tx, ledger, held.as_mut()).await?;
	let (next, decided) = ledger.ledger.decide_as(command, by).map_err(refusal)?;
	ledger.ledger = next;
	commit_effects(store, tx, ledger, &decided).await?;
	effects.extend(decided);
	finish(store, tx, ledger, &before, held).await?;
	Ok(effects)
}

/// Bring the ledger up to date with the Card without deciding anything new:
/// the Conductor's seat, and every recipient's seat and Run. Commits what that
/// implies, like [`decide`].
pub(crate) async fn reconcile(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &mut CardLedger,
	mut held: Option<HeldTeam<'_>>,
) -> Result<Vec<ConductorRequestEffect>> {
	hold_streams(&mut *tx, &ledger.ledger, held.as_ref()).await?;
	let before = ledger.ledger.clone();
	let effects = refresh(store, tx, ledger, held.as_mut()).await?;
	finish(store, tx, ledger, &before, held).await?;
	Ok(effects)
}

/// Take the heads of the teams whose Journals [`mirror`] may write, before the
/// effects of a decision reach a Run's inbox. The Card's head is held, and a
/// team's follows it. A call that already holds a later lock takes them when
/// it writes them instead, so a decision that changes no stage never waits.
async fn hold_streams(
	tx: &mut dyn TransactionExecutor,
	ledger: &ConductorRequestLedger,
	held: Option<&HeldTeam<'_>>,
) -> Result<()> {
	let subnodes: BTreeSet<Uuid> = ledger
		.requests()
		.filter(|request| request.stage().is_outstanding())
		.filter_map(|request| request.journal().map(|link| link.subnode))
		.filter(|subnode| held.is_none_or(|held| held.subnode != *subnode))
		.collect();
	let mut streams = BTreeSet::new();
	for subnode in subnodes {
		streams.extend(team_card(&mut *tx, subnode).await?);
	}
	CardHead::lock_following(tx, streams).await
}

/// Take the Card's head for an operation that can bind a successor Run on the
/// team kept on `team_card`, and read the ledger under it. Call it before the
/// team's own head is locked (ADR 0240 §6). No read before the lock decides
/// whether it is needed: a request can open and be answered between such a read
/// and the team's lock, and the successor would start without its reply.
pub(crate) async fn hold_for_bind(
	tx: &mut dyn TransactionExecutor,
	team_card: Uuid,
) -> Result<Option<CardLedger>> {
	let card = card_of_team(&mut *tx, team_card).await?;
	lock(tx, card).await
}

/// Move what the Card owes to the Runs the operation just bound, in its own
/// transaction: a successor has its predecessor's unread reply before a worker
/// can start it. `ledger` was read under the head the caller still holds.
pub(crate) async fn settle_bind(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: Option<&mut CardLedger>,
	team: &mut Saved,
) -> Result<()> {
	let (Some(ledger), Some(subnode)) = (ledger, team.subnode) else {
		return Ok(());
	};
	if !ledger.owes() {
		return Ok(());
	}
	let held = HeldTeam {
		subnode: subnode.0,
		team,
	};
	reconcile(store, tx, ledger, Some(held)).await?;
	Ok(())
}

/// The Card whose head a team tool call of `run` holds until [`settle_call`].
pub(super) async fn call_card(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<Uuid> {
	Ok(participant_card(tx, run).await?.unwrap_or(run.thread_id))
}

/// [`settle_bind`] for a team tool call of `run`, once its team state is
/// saved. A Participant's Pass, Ask or return and a Conductor's change can each
/// bind a successor or end an independent reading. Every such call locked the
/// Card's head before the team's, so the ledger is read under it here.
pub(crate) async fn settle_call(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<()> {
	let card = call_card(&mut *tx, run).await?;
	let Some(mut ledger) = lock(&mut *tx, card).await? else {
		return Ok(());
	};
	if ledger.owes() {
		reconcile(store, tx, &mut ledger, None).await?;
	}
	Ok(())
}

async fn finish(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &mut CardLedger,
	before: &ConductorRequestLedger,
	held: Option<HeldTeam<'_>>,
) -> Result<()> {
	if ledger.ledger == *before && ledger.stored {
		return Ok(());
	}
	if ledger.ledger.requests().next().is_none() && !ledger.stored {
		// Nothing to keep yet: a Card without requests stays without a row.
		return Ok(());
	}
	ledger.revision += 1;
	mirror(store, tx, before, &ledger.ledger, ledger.revision, held).await?;
	if !ConductorRequestLedgerRow::save(tx, &ledger.ledger, ledger.revision).await? {
		return Err(Error::Conflict("The Card is gone.".into()));
	}
	ledger.stored = true;
	events(store, tx, before, &ledger.ledger).await
}

/// Apply the Conductor's current seat and every Participant recipient's
/// current seat holder and Run to the ledger, committing their effects.
async fn refresh(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &mut CardLedger,
	mut held: Option<&mut HeldTeam<'_>>,
) -> Result<Vec<ConductorRequestEffect>> {
	let mut effects = Vec::new();
	let seat = seat(tx, ledger.card()).await?;
	let changed = ledger
		.ledger
		.apply(LedgerCommand::ConductorSeatChanged(seat))
		.map_err(refusal)?;
	commit_effects(store, tx, ledger, &changed).await?;
	effects.extend(changed);
	if ledger.ledger.requests().next().is_none() {
		return Ok(effects);
	}
	if card_ended(tx, ledger.card()).await? {
		// Nobody is left to decide: each open request closes and its
		// requester hears why, instead of waiting on a Card that is over.
		let open: Vec<(ConductorRequestId, Option<Uuid>)> = ledger
			.ledger
			.open_requests()
			.map(|request| (request.id(), request.proposal()))
			.collect();
		for (request, proposal) in open {
			let reason = "The Card ended before its Conductor decided this request.".to_owned();
			let command = match proposal {
				Some(proposal) => LedgerCommand::Proposal {
					proposal,
					transition: aidash_domain::conductor_request::ProposalTransition::Withdraw {
						reason,
					},
				},
				None => LedgerCommand::Cancel { request, reason },
			};
			let changed = ledger.ledger.apply(command).map_err(refusal)?;
			commit_effects(store, tx, ledger, &changed).await?;
			effects.extend(changed);
		}
	}
	// What a Run read stays read when it is replaced, so settle this first.
	for (request, run, input) in unread_deliveries(&ledger.ledger) {
		if input_was_read(tx, run, input).await? {
			ledger
				.ledger
				.apply(LedgerCommand::ReplyObserved {
					request,
					run,
					input,
				})
				.map_err(refusal)?;
		}
	}
	let outstanding: Vec<ConductorRequestId> = ledger
		.ledger
		.requests()
		.filter(|request| request.stage().is_outstanding())
		.map(ConductorRequest::id)
		.collect();
	for id in outstanding {
		// Read now: the command for an earlier request moves its whole seat.
		let Some(RequestRecipient::Participant { seat, task, holder }) =
			entry(&ledger.ledger, id).map(|request| request.recipient().clone())
		else {
			continue;
		};
		let Some(command) = recipient_change(tx, &mut held, id, &seat, task, holder).await? else {
			continue;
		};
		let changed = ledger.ledger.apply(command).map_err(refusal)?;
		commit_effects(store, tx, ledger, &changed).await?;
		effects.extend(changed);
	}
	Ok(effects)
}

/// The replies that reached a Run's inbox and that it has not read yet.
fn unread_deliveries(ledger: &ConductorRequestLedger) -> Vec<(ConductorRequestId, Uuid, Uuid)> {
	ledger
		.requests()
		.filter_map(|request| match request.delivery() {
			Some(DeliveryState::Delivered {
				run,
				input,
				observed: false,
				..
			}) => Some((request.id(), *run, *input)),
			_ => None,
		})
		.collect()
}

/// Whether `run` saved that it read the resolution input `input`. The input
/// row alone proves only the delivery: a Run that ends before its next save
/// never read it, and its successor still needs the reply (ADR 0240 §2).
async fn input_was_read(tx: &mut dyn TransactionExecutor, run: Uuid, input: Uuid) -> Result<bool> {
	let key = format!("{CONDUCTOR_REPLY_PREFIX}{input}");
	let Some(seq) = RunInput::sequence(&mut *tx, run, &key).await? else {
		return Ok(false);
	};
	Ok(saved_cursor(tx, run).await?.is_some_and(|read| read >= seq))
}

/// The last input `run` saved as read.
async fn saved_cursor(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<Option<i64>> {
	native::query_scalar::<i64>(
		&Query::select()
			.column(Alias::new("observed_input_seq"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// What changed about a recipient since the ledger last looked, as the one
/// command that records it.
async fn recipient_change(
	tx: &mut dyn TransactionExecutor,
	held: &mut Option<&mut HeldTeam<'_>>,
	id: ConductorRequestId,
	seat: &RecipientSeat,
	task: Uuid,
	holder: SeatHolder,
) -> Result<Option<LedgerCommand>> {
	let stored;
	let team: Option<&Saved> = match held.as_deref().filter(|held| held.subnode == seat.subnode) {
		Some(held) => Some(&*held.team),
		None => {
			stored = match team_card(tx, seat.subnode).await? {
				Some(stream) => super::journal::read(tx, stream).await?,
				None => None,
			};
			stored.as_ref()
		}
	};
	let Some((team, reference)) = team.and_then(|team| {
		let reference = team.state.conductor_requests.get(&id)?;
		Some((team, reference.clone()))
	}) else {
		// A legacy route or a Journal that is gone: the seat no longer exists.
		return Ok(Some(LedgerCommand::OriginEnded {
			seat: seat.clone(),
			task,
			reason: "The requesting Participant's Subnode no longer records the request".into(),
		}));
	};
	if reference.stage == RequestStage::Closed {
		return Ok(Some(LedgerCommand::OriginEnded {
			seat: seat.clone(),
			task,
			reason: "The requesting Participant's seat ended".into(),
		}));
	}
	let current_task = reference.task.unwrap_or(task);
	let current = task_run(tx, current_task).await?;
	let live = match &current {
		// A reply can tell what another reader found. A Run that still reads on
		// its own gets none (ADR 0211): the seat stays vacant, so the reply is
		// owed, and it is delivered once when the readings are released.
		Some(current)
			if holder.live() != Some(current.id)
				&& super::work_queues::reads_alone(team, current) =>
		{
			None
		}
		Some(current) if accepts_inputs(tx, current).await? => Some(current.id),
		_ => None,
	};
	Ok(match (live, holder.live()) {
		(Some(live), held) if current_task != task || held != Some(live) => {
			Some(LedgerCommand::RecipientSucceeded {
				seat: seat.clone(),
				previous_task: task,
				previous_generation: holder.generation,
				task: current_task,
				run: live,
			})
		}
		// Also when a new Task took the seat but has no Run yet: the replaced
		// Run takes no reply, so an unread one waits for the next Run.
		(None, Some(run)) => Some(LedgerCommand::RecipientRunEnded {
			seat: seat.clone(),
			task,
			run,
			generation: holder.generation,
		}),
		_ => None,
	})
}

/// Commit the effects of one reducer step.
async fn commit_effects(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &CardLedger,
	effects: &[ConductorRequestEffect],
) -> Result<()> {
	for effect in effects {
		match effect {
			ConductorRequestEffect::WakeConductor {
				request,
				run,
				input,
			} => {
				let entry = entry(&ledger.ledger, *request)
					.ok_or_else(|| Error::Internal("woken request is missing".into()))?;
				deliver(
					store,
					tx,
					(*run, ledger.recipient_lock(*run)),
					&conductor_notice(entry),
					format!("{CONDUCTOR_REQUEST_PREFIX}{input}"),
					origin_run(entry),
				)
				.await?;
			}
			ConductorRequestEffect::DeliverResolution {
				request,
				run,
				input,
				..
			} => {
				let entry = entry(&ledger.ledger, *request)
					.ok_or_else(|| Error::Internal("delivered request is missing".into()))?;
				deliver(
					store,
					tx,
					(*run, ledger.recipient_lock(*run)),
					&reply_notice(entry),
					format!("{CONDUCTOR_REPLY_PREFIX}{input}"),
					entry.decided_by(),
				)
				.await?;
			}
			ConductorRequestEffect::CloseTerminally {
				request,
				closure,
				notify,
			} => {
				let entry = entry(&ledger.ledger, *request)
					.ok_or_else(|| Error::Internal("closed request is missing".into()))?;
				if let TerminalClosure::PersonOrigin { message } = closure {
					publish_to_person(tx, ledger.card(), *message, entry).await?;
				}
				if let Some(notify) = notify {
					deliver(
						store,
						tx,
						(notify.run, ledger.recipient_lock(notify.run)),
						&reply_notice(entry),
						format!("{CONDUCTOR_REPLY_PREFIX}{}", notify.input),
						entry.decided_by(),
					)
					.await?;
				}
			}
			ConductorRequestEffect::WithdrawProposal { proposal, .. } => {
				super::plan::withdraw_for_request(tx, ledger.card(), *proposal).await?;
			}
			// The ledger row itself is the durable record; the sweep and the
			// next Conductor seat change deliver it.
			ConductorRequestEffect::RecordPendingConductorWake { request }
			| ConductorRequestEffect::RecordPendingDelivery { request } => {
				tracing::debug!(%request, card = %ledger.card(), "Conductor Request delivery owed");
			}
		}
	}
	Ok(())
}

pub(crate) fn origin_run(request: &ConductorRequest) -> Option<Uuid> {
	match request.origin() {
		RequestOrigin::TeamMember { run, .. } | RequestOrigin::WorkQueueParticipant { run, .. } => {
			Some(*run)
		}
		RequestOrigin::Person { .. } => None,
	}
}

/// Insert an active wake RunInput. The recipient's FK parent is protected
/// before its inbox head is taken (ADR 0240 §6, invariant 2).
async fn deliver(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	(run, lock): (Uuid, LockMode),
	content: &str,
	key: String,
	producer: Option<Uuid>,
) -> Result<()> {
	RunInput::reserve_recipient(&mut *tx, run, lock).await?;
	super::work_queues::deliver_notice_in(store, tx, run, content, key, producer, None).await
}

/// A person's Graph View request ends on the Thread the person wrote it in.
async fn publish_to_person(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	message: Uuid,
	request: &ConductorRequest,
) -> Result<()> {
	let thread: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(message)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let thread = thread.unwrap_or(card);
	let content = reply_notice(request);
	let key = format!("conductor-request:{}:closed", request.id());
	crate::apps::workspaces::models::Message::publish_message(
		tx,
		crate::apps::workspaces::models::NewMessage {
			thread,
			sender: "conductor",
			content: &content,
			key: Some(&key),
			publisher: request.decided_by().map_or(
				crate::apps::workspaces::models::Publisher::System,
				crate::apps::workspaces::models::Publisher::SystemRelay,
			),
			cause: None,
		},
		aidash_domain::provenance::Audience::Thread(thread),
	)
	.await?;
	Ok(())
}

fn kind_name(kind: ConductorRequestKind) -> &'static str {
	match kind {
		ConductorRequestKind::TopologyRequest => "Topology Request",
		ConductorRequestKind::ConductorQuestion => "Conductor Question",
	}
}

fn origin_name(request: &ConductorRequest) -> String {
	match request.origin() {
		RequestOrigin::TeamMember { participant, .. } => participant.clone(),
		RequestOrigin::WorkQueueParticipant {
			participant,
			queue,
			item_id,
			attempt,
			..
		} => format!("{participant} (item {queue}/{item_id}, attempt {attempt})"),
		RequestOrigin::Person { .. } => "a person (Graph View)".into(),
	}
}

/// The wake a Conductor reads for an open request.
fn conductor_notice(request: &ConductorRequest) -> String {
	let id = request.id();
	let how = match (request.kind(), request.proposal()) {
		(_, Some(proposal)) => format!(
			"Adopt it with task_plan_apply(proposal=\"{proposal}\") or reject it with task_plan_reject(proposal=\"{proposal}\", reason=...)."
		),
		(ConductorRequestKind::ConductorQuestion, None) => format!(
			"Answer it with request_reply(request_id=\"{id}\", message=...), or resolve it with a change that names resolves=[\"{id}\"]."
		),
		(ConductorRequestKind::TopologyRequest, None) => format!(
			"Make the change with topology_apply or task_plan_apply naming resolves=[\"{id}\"], or decline it with request_reply(request_id=\"{id}\", message=<reason>)."
		),
	};
	format!(
		"{} {id} from {}:\n{}\n\nThe requester waits until you decide. {how}",
		kind_name(request.kind()),
		origin_name(request),
		request.text(),
	)
}

/// The reply a requester reads.
pub(crate) fn reply_notice(request: &ConductorRequest) -> String {
	let id = request.id();
	let kind = kind_name(request.kind());
	match request.outcome() {
		Some(RequestResolutionOutcome::Answered { message }) => {
			format!("The Conductor answered your {kind} {id}:\n{message}")
		}
		Some(RequestResolutionOutcome::Declined { reason }) => {
			format!("The Conductor declined your {kind} {id}:\n{reason}")
		}
		Some(RequestResolutionOutcome::ResolvedByChange { change }) => {
			format!("The Conductor resolved your {kind} {id} with a change: {change}")
		}
		Some(RequestResolutionOutcome::MigratedToSuccessor { migration, .. }) => {
			format!("Your {kind} {id} moved to the item's successor attempt ({migration}).")
		}
		Some(RequestResolutionOutcome::Cancelled { reason }) => {
			format!("Your {kind} {id} was cancelled: {reason}")
		}
		Some(RequestResolutionOutcome::OriginEnded { reason }) => {
			format!("Your {kind} {id} closed: {reason}")
		}
		None => format!("Your {kind} {id} is still open."),
	}
}

/// Mirror every changed stage into the Subnode Journal that routed the
/// request, so `finished()`, Run ends and item settlement read it there.
async fn mirror(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	before: &ConductorRequestLedger,
	after: &ConductorRequestLedger,
	revision: i64,
	mut held: Option<HeldTeam<'_>>,
) -> Result<()> {
	let mut by_subnode: BTreeMap<Uuid, Vec<(ConductorRequestId, RequestStage)>> = BTreeMap::new();
	for request in after.requests() {
		let Some(link) = request.journal() else {
			continue;
		};
		let stage = request.stage();
		if entry(before, request.id()).map(ConductorRequest::stage) == Some(stage.clone()) {
			continue;
		}
		if stage == RequestStage::Open {
			// The route that opened it already recorded it as open.
			continue;
		}
		by_subnode
			.entry(link.subnode)
			.or_default()
			.push((request.id(), stage));
	}
	let mut by_stream: BTreeMap<Uuid, Vec<(ConductorRequestId, RequestStage)>> = BTreeMap::new();
	for (subnode, stages) in by_subnode {
		match held.as_mut().filter(|held| held.subnode == subnode) {
			Some(held) => stage_in(store, tx, held.team, &stages, revision).await?,
			None => {
				if let Some(stream) = team_card(tx, subnode).await? {
					by_stream.entry(stream).or_default().extend(stages);
				}
			}
		}
	}
	for (stream, stages) in by_stream {
		// Held already unless this call took later locks before it decided: then
		// a busy team refuses the call instead of making it wait (ADR 0256 §1.8).
		if !CardHead::lock_ordered(&mut *tx, stream).await? {
			continue;
		}
		let Some(mut team) = super::journal::read(tx, stream).await? else {
			continue;
		};
		stage_in(store, tx, &mut team, &stages, revision).await?;
	}
	Ok(())
}

/// Record `stages` in one Journal. The ledger's `revision` names the
/// transition: a reply owed again after a second Run ended unread is a new
/// transition, not a replay of the first one.
async fn stage_in(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	team: &mut Saved,
	stages: &[(ConductorRequestId, RequestStage)],
	revision: i64,
) -> Result<()> {
	for (id, stage) in stages {
		let Some(reference) = team.state.conductor_requests.get(id) else {
			continue;
		};
		// A reference closed by its own origin's end stays closed.
		if reference.stage == *stage || !reference.stage.may_become(stage) {
			continue;
		}
		let key = format!(
			"conductor-request-stage:{id}:{revision}:{}",
			stage_key(stage)
		);
		let (event, _) = team
			.append_with_policy(
				tx,
				JournalChange::ConductorRequestStaged {
					request_id: *id,
					stage: stage.clone(),
				},
				key,
				None,
				chrono::Utc::now(),
				AdmissionPolicy {
					conductor_requests: true,
				},
			)
			.await?;
		if let JournalChange::Refused(reason) = &event.change {
			tracing::warn!(%id, ?reason, "Subnode Journal refused a Conductor Request stage");
		}
	}
	Ok(())
}

fn stage_key(stage: &RequestStage) -> String {
	match stage {
		RequestStage::Open => "open".into(),
		RequestStage::PendingDelivery => "pending".into(),
		RequestStage::Delivered { run } => format!("delivered:{run}"),
		RequestStage::Observed { run } => format!("observed:{run}"),
		RequestStage::Closed => "closed".into(),
	}
}

/// `conductor_request.opened` and `conductor_request.resolved`, recorded
/// last in the transaction (ADR 0220).
async fn events(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	before: &ConductorRequestLedger,
	after: &ConductorRequestLedger,
) -> Result<()> {
	for request in after.requests() {
		let prior = entry(before, request.id());
		if prior.is_none() {
			store
				.event_in_executor(
					tx,
					Some(after.card()),
					"conductor_request.opened",
					json!({
						"request_id": request.id().to_string(),
						"kind": request.kind(),
						"from": origin_name(request),
						"proposal": request.proposal(),
						"subnode": request.origin().subnode(),
					}),
				)
				.await?;
		}
		if prior.is_none_or(ConductorRequest::is_open) && !request.is_open() {
			store
				.event_in_executor(
					tx,
					Some(after.card()),
					"conductor_request.resolved",
					json!({
						"request_id": request.id().to_string(),
						"kind": request.kind(),
						"outcome": request.outcome(),
						"stage": stage_key(&request.stage()),
					}),
				)
				.await?;
		}
	}
	Ok(())
}

/// Parse the request IDs a Conductor names.
pub(crate) fn parse_ids(value: &Value, field: &str) -> Result<Vec<ConductorRequestId>> {
	match value {
		Value::Null => Ok(Vec::new()),
		Value::String(text) => Ok(vec![parse_id(text, field)?]),
		Value::Array(items) => items
			.iter()
			.map(|item| {
				item.as_str()
					.ok_or_else(|| {
						Error::ToolRefused(
							CallRefusal::NotARequestIdList {
								words: field.to_string(),
							}
							.refused(),
						)
					})
					.and_then(|text| parse_id(text, field))
			})
			.collect(),
		_ => Err(Error::ToolRefused(
			CallRefusal::NotARequestIdList {
				words: field.to_string(),
			}
			.refused(),
		)),
	}
}

pub(crate) fn parse_id(text: &str, field: &str) -> Result<ConductorRequestId> {
	text.parse().map_err(|_| {
		Error::ToolRefused(
			CallRefusal::NotARequestId {
				words: format!("{field} {text}"),
			}
			.refused(),
		)
	})
}

/// The open requests, as a tool result lists them.
pub(crate) fn open_list(ledger: &ConductorRequestLedger) -> Value {
	json!(
		ledger
			.open_requests()
			.map(|request| json!({
				"request_id": request.id().to_string(),
				"kind": request.kind(),
				"from": origin_name(request),
				"text": request.text(),
				"proposal": request.proposal(),
			}))
			.collect::<Vec<_>>()
	)
}

// ---------------------------------------------------------------------------
// Card-wide wait snapshot (ADR 0240 §6)
// ---------------------------------------------------------------------------

/// The Subnode Journals of the Card: its Task Plan's teams and its own team.
async fn card_teams(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<Vec<Saved>> {
	let mut streams: Vec<Uuid> = super::plan::subnode_threads(tx, card).await?;
	streams.push(card);
	streams.sort();
	streams.dedup();
	let mut teams = Vec::new();
	for stream in streams {
		if let Some(team) = super::journal::read(tx, stream).await? {
			teams.push(team);
		}
	}
	Ok(teams)
}

/// The progress owner of a local Run, from its activity.
async fn run_owner(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<ProgressOwner> {
	Ok(
		match crate::apps::execution::repositories::interventions::verify_wait_resolver(
			tx,
			run,
			store.deployment.as_str(),
			false,
		)
		.await
		{
			Ok(RunActivity::Terminal { .. }) => ProgressOwner::Terminal,
			Ok(RunActivity::Runnable) => ProgressOwner::Runnable,
			Ok(RunActivity::Suspended(resolver)) => match resolver.summary() {
				// A wait with an unread input that wakes it is moving, not
				// parked: the worker takes it next.
				WaitResolverSummary::ActivationWatch { .. }
				| WaitResolverSummary::AwaitingConductorDecision
				| WaitResolverSummary::PendingConductorDelivery
					if unread_input(tx, run).await? =>
				{
					ProgressOwner::Runnable
				}
				summary => ProgressOwner::Resolver(summary),
			},
			Err(error) => {
				tracing::warn!(run = %run.id, %error, "Run has no verified wait owner");
				ProgressOwner::Missing
			}
		},
	)
}

/// Whether an input `run` has not read yet wakes its wait. The filter is the
/// one the scheduler and the delivery use: a passive team notice that leaves
/// a team wait parked proves no progress (ADR 0231).
async fn unread_input(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<bool> {
	let filter = aidash_domain::WaitFilter::from_recovery(&run.recovery).inputs();
	Ok(native::query_scalar::<i64>(
		&Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("seq").gt(Expr::value(run.observed_input_seq)))
			.cond_where(crate::apps::execution::repositories::wait_events::inputs(
				filter,
			))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?
	.is_some())
}

fn team_runs(team: &Saved) -> BTreeSet<Uuid> {
	let runtime = &team.runtime;
	let mut runs: BTreeSet<Uuid> = runtime
		.members
		.values()
		.chain(runtime.draining_members.values())
		.filter_map(|member| member.run)
		.collect();
	for queue in runtime.queues.values() {
		for execution in queue.executions.values() {
			runs.extend(execution.participants.values().filter_map(|seat| seat.run));
		}
	}
	runs
}

/// Map awaited Tasks onto nodes of `graph`. A Task no team names gets its
/// own node, owned by its Run. A member's seat is awaited only while it holds
/// unfinished work: an idle seat is no dependency of the wait, and its parked
/// Run proves nothing either way.
async fn awaited_nodes(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	graph: &mut WaitGraph,
	teams: &[Saved],
	tasks: &[Uuid],
) -> Result<Vec<WaitNode>> {
	let mut awaits = Vec::new();
	for task in tasks {
		let mut found = None;
		for team in teams {
			let subnode = team.subnode.map(|subnode| subnode.0);
			let runtime = &team.runtime;
			if let Some((name, _)) = runtime
				.members
				.iter()
				.chain(runtime.draining_members.iter())
				.find(|(_, member)| member.task == *task)
			{
				found = Some(
					runtime
						.work
						.unfinished(name)
						.then(|| WaitNode::TeamParticipant {
							subnode,
							participant: name.clone(),
						}),
				);
				break;
			}
			for (queue, rt) in &runtime.queues {
				if let Some(item) = rt
					.state
					.items
					.values()
					.find(|item| item.child_task_id == Some(*task))
				{
					found = Some(Some(WaitNode::QueueItem {
						subnode,
						queue: queue.clone(),
						item_id: item.item_id.clone(),
					}));
					break;
				}
			}
			if found.is_some() {
				break;
			}
		}
		let node = match found {
			Some(Some(node)) => node,
			Some(None) => continue,
			None => {
				let node = WaitNode::Task {
					task_id: task.to_string(),
				};
				let owner = match task_run(tx, *task).await? {
					Some(run) => run_owner(store, tx, &run).await?,
					None => ProgressOwner::Missing,
				};
				graph.register_node(node.clone(), owner);
				node
			}
		};
		awaits.push(node);
	}
	Ok(awaits)
}

/// The Conductor's registered Duty observations, each an awaited node owned
/// by its watch (`task_plan_observe`).
async fn duty_nodes(
	tx: &mut dyn TransactionExecutor,
	graph: &mut WaitGraph,
	conductor: Uuid,
) -> Result<Vec<WaitNode>> {
	let waits: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("run_id").eq(Expr::value(conductor)))
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	Ok(waits
		.into_iter()
		.map(|id| {
			let node = WaitNode::Task {
				task_id: format!("duty-observation:{id}"),
			};
			graph.register_node(
				node.clone(),
				ProgressOwner::Resolver(WaitResolverSummary::DutyObservation {
					wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
				}),
			);
			node
		})
		.collect())
}

/// The Card-wide wait graph and what a Conductor wait on `tasks` relies on.
pub(crate) async fn wait_graph(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	conductor: Uuid,
	tasks: &[Uuid],
) -> Result<(WaitGraph, Vec<WaitNode>)> {
	let teams = card_teams(tx, card).await?;
	let mut owners = BTreeMap::new();
	for team in &teams {
		for id in team_runs(team) {
			if owners.contains_key(&id) {
				continue;
			}
			let owner = match RunInput::read_run(tx, id).await {
				Ok(run) => run_owner(store, tx, &run).await?,
				Err(Error::NotFound(_)) => ProgressOwner::Missing,
				Err(error) => return Err(error),
			};
			owners.insert(id, owner);
		}
	}
	let mut graph = super::work_queues::card_liveness_wait_graph(teams.iter(), &owners);
	let mut awaits = awaited_nodes(store, tx, &mut graph, &teams, tasks).await?;
	awaits.extend(duty_nodes(tx, &mut graph, conductor).await?);
	awaits.sort();
	awaits.dedup();
	Ok((graph, awaits))
}

/// Evaluate `intent` for the Card's Conductor in this transaction: the Card's
/// head is held, so the ledger and graph are one consistent snapshot.
async fn evaluate(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &ConductorRequestLedger,
	conductor: Uuid,
	wait: Option<AbandoningWait>,
	tasks: &[Uuid],
) -> Result<std::result::Result<(), ConductorWaitDenial>> {
	let (graph, awaits) = wait_graph(store, tx, ledger.card(), conductor, tasks).await?;
	let snapshot = CardWaitSnapshot::new(ledger, graph);
	let intent = match wait {
		Some(wait) => ConductorWaitIntent::Abandon { wait, awaits },
		None => ConductorWaitIntent::Complete,
	};
	Ok(snapshot.evaluate(intent).map(|permit| {
		permit.redeem();
	}))
}

/// The Card ledger a wait or completion of `conductor` is verified against,
/// or `None` when the Card Writer does not gate it: the Run is not its Card's
/// Conductor, its binding predates the request contract, or the contract is
/// off and the Card never ran it. While the Deployment's switch is on the
/// wait graph is checked even before any request opened (ADR 0240 §6); a
/// Card that holds a ledger keeps being checked after the switch goes off,
/// so a request opened earlier is never stranded. The Card's head is then
/// held for the rest of the transaction.
pub(crate) async fn conductor_ledger(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	conductor: &Run,
) -> Result<Option<CardLedger>> {
	if !binds_requests(conductor) {
		return Ok(None);
	}
	let card = conductor.thread_id;
	let Some(ledger) = lock(tx, card).await? else {
		return Ok(None);
	};
	if !ledger.stored && !store.conductor_requests_enabled() {
		return Ok(None);
	}
	let seated = conductor_run(tx, card)
		.await?
		.is_some_and(|seat| seat.id == conductor.id && seat.is_local(store.deployment.as_str()));
	Ok(seated.then_some(ledger))
}

/// The unfinished child Tasks of `task`: what a Conductor holding for its
/// children waits on when it names no Task.
pub(crate) async fn unfinished_children(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Vec<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("parent_id").eq(Expr::value(task)))
			.and_where(Expr::col("status").is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await
}

/// Verify a Conductor wait in this transaction (ADR 0240 §6). `Ok(None)`:
/// the wait may commit, or the Card Writer does not gate this Run. The
/// ledger is brought up to date first: a Run that ended since the last sweep
/// still stands in it as the reader of its reply, and would back the wait.
/// `saves` tells whether this transaction also saves the Conductor's Run.
pub(crate) async fn conductor_wait(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	conductor: &Run,
	saves: bool,
	wait: Option<AbandoningWait>,
	tasks: &[Uuid],
) -> Result<Option<(ConductorWaitDenial, Value)>> {
	let Some(ledger) = wait_ledger(store, tx, conductor, saves).await? else {
		return Ok(None);
	};
	decide_wait(store, tx, &ledger, conductor, wait, tasks).await
}

/// The first half of [`conductor_wait`]: the Card's ledger, brought up to date
/// under the Card's head.
pub(crate) async fn wait_ledger(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	conductor: &Run,
	saves: bool,
) -> Result<Option<CardLedger>> {
	let Some(mut ledger) = conductor_ledger(store, tx, conductor).await? else {
		return Ok(None);
	};
	// `decide_wait` holds the readers in share mode. A check that saves nothing
	// leaves the Conductor's own Run to whoever is writing it.
	ledger.recipient_lock = LockMode::Share;
	let own = if saves {
		LockMode::NoKeyUpdate
	} else {
		LockMode::KeyShare
	};
	ledger.own_run = Some((conductor.id, own));
	reconcile(store, tx, &mut ledger, None).await?;
	Ok(Some(ledger))
}

/// The second half of [`conductor_wait`]: hold every Run that backs the wait as
/// the reader of its reply, then judge the wait on what those Runs are now.
pub(crate) async fn decide_wait(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	ledger: &CardLedger,
	conductor: &Run,
	wait: Option<AbandoningWait>,
	tasks: &[Uuid],
) -> Result<Option<(ConductorWaitDenial, Value)>> {
	let current = hold_readers(tx, &ledger.ledger).await?;
	let tasks = match (wait, tasks.is_empty()) {
		(Some(_), true) => unfinished_children(tx, conductor.task_id).await?,
		_ => tasks.to_vec(),
	};
	Ok(
		match evaluate(store, tx, &current, conductor.id, wait, &tasks).await? {
			Ok(()) => None,
			Err(denial) => Some((denial, open_list(&current))),
		},
	)
}

/// The ledger with every Run that is owed a reply locked in share mode until
/// this transaction ends. A Run's end takes no Card head, so it can commit
/// right after the ledger was brought up to date. Now it either committed
/// before the lock, and the returned ledger has its seat vacant, or it waits
/// for the wait it would have made false. The vacancy is not saved here: that
/// needs a Subnode head, which comes before Run rows (ADR 0240 §6), so the
/// sweep records it.
///
/// Another writer of the Run refuses the lock (55P03) and the caller tries
/// again: a stop can hold this Run and wait for the Conductor's.
async fn hold_readers(
	tx: &mut dyn TransactionExecutor,
	ledger: &ConductorRequestLedger,
) -> Result<ConductorRequestLedger> {
	let mut current = ledger.clone();
	for request in ledger.requests() {
		if request.owed_reply() != Some(OwedReply::LiveRun) {
			continue;
		}
		let RequestRecipient::Participant { seat, task, holder } = request.recipient() else {
			continue;
		};
		let Some(id) = holder.live() else {
			continue;
		};
		let run = RunInput::hold_reader(&mut *tx, id).await?;
		if !accepts_inputs(tx, &run).await? {
			current
				.apply(LedgerCommand::RecipientRunEnded {
					seat: seat.clone(),
					task: *task,
					run: id,
					generation: holder.generation,
				})
				.map_err(refusal)?;
		}
	}
	Ok(current)
}

// ---------------------------------------------------------------------------
// Card sweep (ADR 0240 §6)
// ---------------------------------------------------------------------------

/// Something on a Card that nothing moves on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stall {
	/// `undelivered_resolution`, `conductor_waiting` or `missing_progress`:
	/// the `kind` label of `aidash_wait_graph_stall_total`.
	pub(crate) kind: &'static str,
	pub(crate) detail: String,
}

/// One Card's pass of the 30-second sweep: bring the ledger up to date (the
/// Conductor's seat, recipients that changed, a Card that ended), retry every
/// delivery the host still owes, then report what stays stuck when `report`
/// (the ledger has not changed for a whole sweep interval).
pub(crate) async fn sweep(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	report: bool,
) -> Result<Vec<Stall>> {
	let Some(mut ledger) = lock(tx, card).await? else {
		return Ok(Vec::new());
	};
	reconcile(store, tx, &mut ledger, None).await?;
	let pending: Vec<ConductorRequestId> = ledger
		.ledger
		.requests()
		.filter(|request| request.stage() == RequestStage::PendingDelivery)
		.map(ConductorRequest::id)
		.collect();
	for request in pending {
		decide(
			store,
			tx,
			&mut ledger,
			LedgerCommand::DeliverPending { request },
			None,
			None,
		)
		.await?;
	}
	if !report {
		return Ok(Vec::new());
	}
	let mut stalls: Vec<Stall> = ledger
		.ledger
		.requests()
		.filter(|request| request.stage() == RequestStage::PendingDelivery)
		.map(|request| Stall {
			kind: "undelivered_resolution",
			detail: format!(
				"Conductor Request {} was decided, but no Run of its requester has received the outcome.",
				request.id()
			),
		})
		.collect();
	let Some(conductor) = conductor_run(tx, card).await? else {
		return Ok(stalls);
	};
	let open = ledger.open_ids();
	let conductor_owner = run_owner(store, tx, &conductor).await?;
	if !open.is_empty()
		&& let ProgressOwner::Resolver(
			WaitResolverSummary::ActivationWatch { .. }
			| WaitResolverSummary::DutyObservation { .. },
		) = conductor_owner
	{
		stalls.push(Stall {
			kind: "conductor_waiting",
			detail: format!(
				"Conductor Run {} waits while Conductor Requests are open: {}.",
				conductor.id,
				open.iter()
					.map(ToString::to_string)
					.collect::<Vec<_>>()
					.join(", ")
			),
		});
	}
	let (mut graph, _) = wait_graph(store, tx, card, conductor.id, &[]).await?;
	// A request that waits on a Conductor whose Run is moving, or parked with
	// an owner of its own, is not a wait without an owner. An ended Run
	// answers nothing any more.
	graph.register_node(
		WaitNode::Conductor,
		match conductor_owner {
			ProgressOwner::Terminal => ProgressOwner::Missing,
			owner => owner,
		},
	);
	let snapshot = CardWaitSnapshot::new(&ledger.ledger, graph);
	stalls.extend(
		snapshot
			.graph()
			.find_unresolvable_waits()
			.iter()
			.map(|wait| Stall {
				kind: "missing_progress",
				detail: aidash_domain::topology::team::deadlock::format_unresolvable_wait(wait),
			}),
	);
	Ok(stalls)
}

// ---------------------------------------------------------------------------
// Participant side (ADR 0240 §2)
// ---------------------------------------------------------------------------

/// The Card and seat of a Participant Run's request, if the Run may read it.
fn reader<'a>(request: &'a ConductorRequest, run: &Run) -> Option<ReaderRun<'a>> {
	match request.recipient() {
		RequestRecipient::Participant { seat, .. } => Some(ReaderRun {
			seat,
			task: run.task_id,
			run: run.id,
		}),
		RequestRecipient::ParentThread { .. } => None,
	}
}

/// Commit `ReplyObserved` for every Conductor Request reply that this save of
/// `run` marks as read, in the save's own transaction. Called before the save
/// touches the Run row: the Card's head comes first (ADR 0240 §6).
pub(crate) async fn observe_replies(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<()> {
	let read: i64 = saved_cursor(&mut *tx, run.id).await?.unwrap_or(0);
	if run.observed_input_seq <= read {
		return Ok(());
	}
	let reply = native::query_scalar::<i64>(
		&Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("seq").gt(Expr::value(read)))
			.and_where(Expr::col("seq").lte(Expr::value(run.observed_input_seq)))
			.cond_where(crate::apps::execution::repositories::wait_events::inputs(
				aidash_domain::run_input::InputWakeFilter::ConductorReply,
			))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if reply.is_none() {
		return Ok(());
	}
	let Some(card) = participant_card(&mut *tx, run).await? else {
		return Ok(());
	};
	let Some(mut ledger) = lock(&mut *tx, card).await? else {
		return Ok(());
	};
	ledger.own_run = Some((run.id, LockMode::NoKeyUpdate));
	reconcile(store, tx, &mut ledger, None).await?;
	for (request, reader, input) in unread_deliveries(&ledger.ledger) {
		let key = format!("{CONDUCTOR_REPLY_PREFIX}{input}");
		if reader == run.id
			&& RunInput::sequence(&mut *tx, run.id, &key)
				.await?
				.is_some_and(|seq| seq <= run.observed_input_seq)
		{
			decide(
				store,
				tx,
				&mut ledger,
				LedgerCommand::ReplyObserved {
					request,
					run: run.id,
					input,
				},
				None,
				None,
			)
			.await?;
		}
	}
	Ok(())
}

/// The Card a Participant Run's requests live on.
pub(crate) async fn participant_card(
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<Option<Uuid>> {
	let Some(team) = parent_card(tx, run.thread_id).await? else {
		return Ok(None);
	};
	Ok(Some(card_of_team(tx, team).await?))
}

/// What a Participant gated on `request` may do now.
pub(crate) enum Gate {
	Resume,
	Wait { pending_delivery: bool },
	Closed { note: String },
}

/// Resume eligibility of a Participant Run gated on `request` (ADR 0240 §2).
/// A reply in the Run's inbox lets it go on; it counts as read only once the
/// Run saves that it read the input ([`observe_replies`]).
pub(crate) async fn participant_gate(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	request: ConductorRequestId,
) -> Result<Gate> {
	let Some(card) = participant_card(tx, run).await? else {
		return Ok(Gate::Closed {
			note: "The request's Card is gone.".into(),
		});
	};
	let Some(mut ledger) = lock(tx, card).await? else {
		return Ok(Gate::Closed {
			note: "The request's Card is gone.".into(),
		});
	};
	reconcile(store, tx, &mut ledger, None).await?;
	let Some(entry) = entry(&ledger.ledger, request).cloned() else {
		return Ok(Gate::Closed {
			note: format!("Conductor Request {request} is not on this Card."),
		});
	};
	let Some(reader) = reader(&entry, run) else {
		return Ok(Gate::Closed {
			note: format!("Conductor Request {request} has no Participant recipient."),
		});
	};
	let key = format!(
		"{CONDUCTOR_REPLY_PREFIX}{}",
		request.resolution_input(run.id)
	);
	let readable = RunInput::sequence(tx, run.id, &key).await?.is_some();
	Ok(match entry.resume_eligibility(&reader, |_| readable) {
		ResumeEligibility::Resume => Gate::Resume,
		ResumeEligibility::AwaitDecision => Gate::Wait {
			pending_delivery: false,
		},
		ResumeEligibility::AwaitDelivery | ResumeEligibility::AwaitObservation => Gate::Wait {
			pending_delivery: true,
		},
		ResumeEligibility::Terminal(_) => Gate::Closed {
			note: reply_notice(&entry),
		},
		ResumeEligibility::NotRecipient => Gate::Closed {
			note: format!(
				"Conductor Request {request} belongs to another Run of this seat; it no longer waits on this Run."
			),
		},
	})
}

/// What a Participant may commit before waiting on `request` (the reverse
/// race of ADR 0240 §6): wait, park on a pending delivery, or not wait.
pub(crate) async fn participant_wait(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	request: ConductorRequestId,
) -> Result<std::result::Result<bool, String>> {
	let Some(card) = participant_card(tx, run).await? else {
		return Ok(Err("The request's Card is gone.".into()));
	};
	let Some(mut ledger) = lock(tx, card).await? else {
		return Ok(Err("The request's Card is gone.".into()));
	};
	ledger.own_run = Some((run.id, LockMode::NoKeyUpdate));
	reconcile(store, tx, &mut ledger, None).await?;
	let Some(entry) = entry(&ledger.ledger, request).cloned() else {
		return Ok(Err(format!(
			"Conductor Request {request} is not on this Card."
		)));
	};
	let Some(reader) = reader(&entry, run) else {
		return Ok(Err(format!(
			"Conductor Request {request} has no Participant recipient."
		)));
	};
	Ok(match entry.participant_wait_commit(&reader) {
		WaitCommit::Wait => Ok(false),
		WaitCommit::ParkOnPendingDelivery => Ok(true),
		WaitCommit::AlreadyDelivered | WaitCommit::Closed(_) => Err(reply_notice(&entry)),
		WaitCommit::NotRecipient => Err(format!(
			"Conductor Request {request} belongs to another Run of this seat."
		)),
	})
}

/// Whether the Card ledger backs a Participant wait of exactly this `run` on
/// `request`: the decision is still owed, or the host owes this Run the reply
/// or has just put it in its inbox. A reply sent to another Run, a closed
/// request and a delivery gate (`pending`) on an undecided request never end
/// the wait, so none of them backs it.
pub(crate) async fn backs_participant_wait(
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	request: ConductorRequestId,
	pending: bool,
) -> Result<bool> {
	let Some(card) = participant_card(tx, run).await? else {
		return Ok(false);
	};
	let Some(stored) = ConductorRequestLedgerRow::load(tx, card).await? else {
		return Ok(false);
	};
	let Some(entry) = entry(&stored.ledger, request) else {
		return Ok(false);
	};
	let Some(reader) = reader(entry, run) else {
		return Ok(false);
	};
	Ok(match entry.participant_wait_commit(&reader) {
		WaitCommit::Wait => !pending,
		WaitCommit::ParkOnPendingDelivery | WaitCommit::AlreadyDelivered => true,
		// A cancelled request wakes its live Run with a last input.
		WaitCommit::Closed(_) => unread_input(tx, run).await?,
		WaitCommit::NotRecipient => false,
	})
}
