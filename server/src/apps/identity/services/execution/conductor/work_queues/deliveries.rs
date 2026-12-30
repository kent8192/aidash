//! Bind a released result to the Task that received it. References are addresses,
//! never capabilities. Reads use the live authority, including on retry.
use super::*;
use crate::apps::workspaces::repositories::topology_history::filter_current_queues;
use aidash_domain::agent_result::{BlockCause, DeliveryUpdate, QueueNotice, UpdateStatus};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::topology::work_queue::delivery::{
	Counts, Decision, DecisionState, Delivery, DeliveryProducer, Destination, Evidence,
	EvidenceStatus,
};
use aidash_domain::topology::work_queue::execution::{DownstreamStatus, RecipientStatus};

fn producer_for_delivery(
	exec: &ItemExecution,
	prog: &aidash_domain::topology::journal::ItemExecutionProgress,
	recipient: &str,
) -> Option<DeliveryProducer> {
	let pin = exec.pinned()?;
	let participant = prog
		.last_exit_participant
		.as_ref()
		.or(exec.last_exit_participant.as_ref())
		.or_else(|| {
			prog.history
				.iter()
				.rev()
				.find(|e| e.operation == "pass" && e.to.as_deref() == Some(recipient))
				.and_then(|e| e.from.as_ref())
		})?;
	let source = exec.output_sources.get(participant).cloned().or_else(|| {
		exec.participants
			.get(participant)
			.and_then(ItemParticipant::source)
	})?;
	let binding = &pin.bindings.get(participant)?.agent;
	if binding.is_latest() {
		return None;
	}
	let attempt_id = aidash_domain::settlement::AttemptId::for_queue_item(pin.item_task_id);
	let deliverable_id =
		crate::apps::workspaces::repositories::lineage::outputs::item_result_id(pin.item_task_id);
	Some(DeliveryProducer {
		participant: participant.clone(),
		task_id: source.task,
		run_id: source.run,
		attempt_id,
		agent_binding: binding.clone(),
		deliverable_id,
	})
}

pub(super) fn label(
	exec: &ItemExecution,
	prog: &mut aidash_domain::topology::journal::ItemExecutionProgress,
) {
	let mut staged = std::mem::take(&mut prog.held_outside);
	staged.label_results(|recipient, requests| {
		let id = Uuid::new_v4();
		let delivery = match producer_for_delivery(exec, prog, recipient) {
			Some(producer) => Delivery::new(recipient.to_owned(), requests.cloned(), producer),
			None => Delivery::legacy(recipient.to_owned(), requests.cloned()),
		};
		prog.deliveries.insert(id, delivery);
		id
	});
	prog.held_outside = staged;
}

fn bind(runtime: &mut teams::Runtime, who: &str, only: Option<&[u64]>, destination: Destination) {
	// A message with work that the seat does not hold any more can have more results.
	let complete = only.is_none_or(|pieces| {
		let held = runtime.work.contents_of(who, pieces);
		pieces.iter().all(|piece| held.contains_key(piece))
	});
	let results = runtime
		.work
		.take_released_results(who, only)
		.into_iter()
		.collect();
	bind_results(runtime, who, results, complete, destination);
}

/// Binds the `results` that one message or handoff carried to `who`. `complete` says
/// whether the message is known to carry no other result.
pub(super) fn bind_results(
	runtime: &mut teams::Runtime,
	who: &str,
	results: BTreeSet<Uuid>,
	complete: bool,
	destination: Destination,
) {
	let mut ids = results.clone();
	if ids.is_empty() {
		return;
	}
	for q in runtime.queues.values_mut() {
		q.map_progress(|_, prog| {
			for (id, delivery) in &mut prog.deliveries {
				// The same message can be named again with a fuller record of it.
				let open = delivery.destination == destination
					|| (delivery.destination == Destination::Waiting
						&& delivery.lost_message.is_none());
				if ids.remove(id) && delivery.recipient == who && open {
					delivery.destination = destination.clone();
					if matches!(destination, Destination::Member { .. }) {
						delivery.sent_with =
							complete.then(|| results.iter().copied().filter(|r| r != id).collect());
						// It waited only for this message.
						delivery.waiting_for_evidence = false;
					}
				}
			}
		});
		if ids.is_empty() {
			break;
		}
	}
}

/// `pieces` comes from the notice that `message` stores, and only the results it names
/// are bound: the seat can hold a result whose own notice was held back, and an External
/// Agent seat gets one message for each author.
pub(crate) fn bind_member(
	runtime: &mut teams::Runtime,
	who: &str,
	task: Uuid,
	message: Uuid,
	pieces: &[u64],
) {
	bind(
		runtime,
		who,
		Some(pieces),
		Destination::Member { task, message },
	);
}

pub(super) fn bind_queue(runtime: &mut teams::Runtime, who: &str, queue: &str, item: &str) {
	bind(
		runtime,
		who,
		None,
		Destination::Queue {
			queue: queue.to_owned(),
			item: item.to_owned(),
		},
	);
}

pub(crate) fn bind_node(runtime: &mut teams::Runtime, who: &str, key: &str, task: Option<Uuid>) {
	bind(
		runtime,
		who,
		None,
		Destination::Node {
			key: key.to_owned(),
			task,
			delivered: false,
		},
	);
}

pub(crate) fn reserve_node(runtime: &mut teams::Runtime, key: &str, task: Uuid) {
	for q in runtime.queues.values_mut() {
		q.map_progress(|_, prog| {
			for d in prog.deliveries.values_mut() {
				d.reserve_node(key, task);
			}
		});
	}
}

pub(super) fn acknowledge_node(runtime: &mut teams::Runtime, key: &str, task: Uuid) -> bool {
	let mut changed = false;
	for q in runtime.queues.values_mut() {
		q.map_progress(|_, prog| {
			let mut delivered_recipients = Vec::new();
			for d in prog.deliveries.values_mut() {
				if d.acknowledge_node(key, task) {
					d.waiting_for_evidence = false;
					delivered_recipients.push(d.recipient.clone());
					changed = true;
				}
			}
			for recipient in delivered_recipients {
				if !prog.history.iter().any(|e| {
					e.operation == "deliver" && e.to.as_deref() == Some(recipient.as_str())
				}) {
					super::push_progress_event(
						prog,
						"deliver",
						None,
						Some(recipient),
						None,
						None,
						None,
						None,
					);
				}
			}
		});
	}
	changed
}

/// A normal team Pass can complete a join that also releases queue results.
/// The peer call released the lease. Reload before acknowledging those results.
pub(crate) async fn acknowledge_join(
	lease: &Access,
	card: Uuid,
	key: &str,
	task: Uuid,
) -> Result<()> {
	use crate::apps::execution::models::subnode_journal::batch;
	batch::retry!(async {
		let mut access = Access::under_lease(lease).await?;
		batch::begin(&mut **access.tx).await?;
		let result = crate::database::native::borrowed(async {
			if teams::lock_open_root(&mut access, card).await?
				&& let Some(mut state) = super::super::saved(&mut access, card).await?
				&& acknowledge_node(&mut state.runtime, key, task)
			{
				state.persist_in(&mut **access.tx, card).await?;
			}
			Ok(())
		})
		.await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

fn reference(input: &Value) -> Result<Uuid> {
	input["delivery_ref"]
		.as_str()
		.and_then(|s| Uuid::parse_str(s).ok())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::DeliveryRefMissing.refused()))
}

fn recipient(runtime: &teams::Runtime, run: &Run, who: &str, d: &Delivery) -> bool {
	if d.recipient != who || !d.delivered() {
		return false;
	}
	match &d.destination {
		Destination::Member { task, .. } => {
			*task == run.task_id
				&& runtime
					.members
					.get(who)
					.into_iter()
					.chain(runtime.draining_members.get(who))
					.any(|m| m.task == *task && m.run == Some(run.id))
		}
		Destination::Queue { queue, item } => runtime
			.queues
			.get(queue)
			.and_then(|q| q.executions.get(item))
			.and_then(|e| e.participants.get(who))
			.is_some_and(|p| p.task == run.task_id && p.run == Some(run.id)),
		Destination::Node { .. } | Destination::Waiting => false,
	}
}

pub(super) fn locate(runtime: &teams::Runtime, id: Uuid) -> Option<(&str, &str, &Delivery)> {
	runtime.queues.iter().find_map(|(name, q)| {
		q.executions
			.iter()
			.find_map(|(item, e)| Some((name.as_str(), item.as_str(), e.deliveries.get(&id)?)))
	})
}

pub(crate) fn authorize(state: &Saved, run: &Run, who: &str, input: &Value) -> Result<()> {
	let (_, _, d) = locate(&state.runtime, reference(input)?).ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if !recipient(&state.runtime, run, who, d) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(())
}

pub(super) async fn collect_proof_threads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	q: &WorkQueueRuntime,
	items: &[&str],
	recipients: Option<&teams::Runtime>,
) -> Result<BTreeSet<Uuid>> {
	let mut tasks = BTreeSet::new();
	let mut threads = BTreeSet::<Uuid>::new();
	for &item in items {
		let exec = q.executions.get(item).ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		tasks.extend(
			q.state
				.items
				.get(item)
				.and_then(|entry| entry.child_task_id),
		);
		tasks.extend(exec.participants.values().map(|p| p.task));
		tasks.extend(exec.submitter_task);
		threads.extend(exec.links.values().copied());
		if let Some(runtime) = recipients {
			for d in exec.deliveries.values().filter(|d| d.delivered()) {
				match &d.destination {
					Destination::Member { task, .. } => {
						tasks.insert(*task);
					}
					Destination::Node { task, .. } => tasks.extend(*task),
					Destination::Queue { queue, item } => {
						if let Some(next) = runtime.queues.get(queue) {
							tasks.extend(
								next.state
									.items
									.get(item)
									.and_then(|entry| entry.child_task_id),
							);
							if let Some(linked) = next.executions.get(item) {
								tasks.extend(linked.participants.get(&d.recipient).map(|p| p.task));
							}
						}
					}
					Destination::Waiting => {}
				}
			}
		}
	}
	if !tasks.is_empty() {
		let sources = Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").is_in(tasks.into_iter().map(Expr::value)))
			.to_owned();
		let rows = native::query(
			&Query::select()
				.columns(["id", "card_thread_id"].map(Alias::new))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").in_subquery(sources))
				.and_where(Expr::col("deleted_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(tx)
		.await?;
		for row in rows {
			threads.insert(row.try_get::<Uuid>("id")?);
			threads.extend(row.try_get::<Option<Uuid>>("card_thread_id")?);
		}
	}
	Ok(threads)
}

pub(super) async fn lock_authorization_threads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	threads: BTreeSet<Uuid>,
) -> Result<()> {
	if threads.is_empty() {
		return Ok(());
	}
	let ids: Vec<Uuid> = threads.into_iter().collect();
	let query = Query::select()
		.column(Alias::new("thread_id"))
		.from(Alias::new("authorization_threads"))
		.and_where(Expr::col("thread_id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by(Alias::new("thread_id"), reinhardt::query::Order::Asc)
		.to_owned();
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	let keys: Vec<_> = ids.into_iter().map(LockKey::Uuid).collect();
	// One pass can check several recipients after it told an earlier one.
	let behavior = lock_order::late_in(tx, LockResource::AuthorizationThreads, &keys).await?;
	let _ = lock_order::query_all(
		tx,
		LockResource::AuthorizationThreads,
		keys,
		LockMode::Share,
		behavior,
		query,
		None,
		None,
	)
	.await?;
	Ok(())
}

/// Pre-locks all `AuthorizationThreads` that `recheck` will inspect so
/// multiple deliveries and `Recipient::Recheck` share one ascending lock pass.
pub(super) async fn prelock_recheck_threads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	runtime: &teams::Runtime,
	extra_threads: &[Uuid],
) -> Result<()> {
	let mut threads: BTreeSet<Uuid> = extra_threads.iter().copied().collect();
	for (name, q) in &runtime.queues {
		for (item, exec) in &q.executions {
			if !exec.needs_follow_up(name) {
				continue;
			}
			for d in exec.deliveries.values() {
				if !d.delivered() || !d.waiting_for_evidence {
					continue;
				}
				let Some(run_id) = current_run(runtime, d) else {
					continue;
				};
				if let Ok(run) = RunInput::read_run(tx, run_id).await {
					threads.insert(run.thread_id);
				}
				threads.extend(collect_proof_threads(tx, q, &[item.as_str()], None).await?);
			}
		}
	}
	lock_authorization_threads(tx, threads).await
}

/// As for a handoff, an inherited lease can check the source Threads only
/// during the proof. Derive every ID from journaled work. The original
/// subject chain, policies, Read Recheck and any grant still apply.
pub(super) async fn proof_context(
	access: &mut Access,
	q: &WorkQueueRuntime,
	items: &[&str],
	recipients: Option<&teams::Runtime>,
) -> Result<Value> {
	let mut context = access.context.clone();
	if !access.inherited_lease {
		return Ok(context);
	}
	let mut threads = collect_proof_threads(&mut **access.tx, q, items, recipients).await?;
	if let Some(prior) = context["subnode_read_threads"].as_array() {
		threads.extend(
			prior
				.iter()
				.filter_map(|v| Uuid::parse_str(v.as_str()?).ok()),
		);
	}
	context["subnode_read_threads"] = json!(threads);
	Ok(context)
}

/// Check the same Task, descendant, Run and completion visibility as Replay.
/// Never interpret a redacted or missing history as a skipped optional Ask.
pub(super) async fn visible(access: &mut Access, q: &WorkQueueRuntime, item: &str) -> Result<bool> {
	let mut summary = q.summary();
	summary.items.retain(|entry| entry.item_id == item);
	// A recipient never requests another recipient's decision.
	for entry in &mut summary.items {
		entry.deliveries.clear();
	}
	filter_current_queues(access, std::slice::from_mut(&mut summary)).await?;
	Ok(summary.items.first().is_some_and(|entry| {
		entry.child_task_id.is_some()
			&& (q.executions[item].pinned().is_none() || entry.topology.is_some())
			&& !entry.history.is_empty()
			&& entry.history == q.executions[item].history
	}))
}

async fn evidence(
	access: &mut Access,
	q: &WorkQueueRuntime,
	item: &str,
	d: &Delivery,
) -> Result<Evidence> {
	let context = proof_context(access, q, &[item], None).await?;
	let previous = std::mem::replace(&mut access.context, context);
	let result = check_evidence(access, q, item, d).await;
	access.context = previous;
	match result {
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::NodeUnreachable { .. }) => {
			Ok(Evidence::unavailable())
		}
		other => other,
	}
}

async fn check_evidence(
	access: &mut Access,
	q: &WorkQueueRuntime,
	item: &str,
	d: &Delivery,
) -> Result<Evidence> {
	let exec = &q.executions[item];
	if !visible(access, q, item).await? {
		return Ok(Evidence::unavailable());
	}
	let Some(doc) = exec.pinned_document() else {
		return Ok(Evidence::unavailable());
	};
	// Check the whole possible Ask surface, even for a skipped optional Ask.
	// This keeps a denied path indistinguishable from missing records.
	for link in &doc.threads {
		if !link
			.ask
			.iter()
			.any(|[from, _]| exec.participants.contains_key(from))
		{
			continue;
		}
		let Some(id) = exec.links.get(&link.id) else {
			return Ok(Evidence::unavailable());
		};
		let resource = match access.thread(*id).await {
			Ok(resource) => resource,
			Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
				return Ok(Evidence::unavailable());
			}
			Err(e) => return Err(e),
		};
		if !access.decide(&resource, "thread.read").await? {
			return Ok(Evidence::unavailable());
		}
	}
	Ok(d.evidence(&exec.history))
}

fn response(id: Uuid, q: &WorkQueueRuntime, item: &str, d: &Delivery, evidence: Evidence) -> Value {
	json!({"delivery_ref":id,"queue":q.state.queue,"wave":q.state.items[item].wave,
        "item_id":item,"recipient":d.recipient,"version":d.version(),"state":d.state(),
        "reason":d.decisions.last().and_then(|decision|decision.reason),"evidence":evidence})
}

pub(crate) async fn read(
	access: &mut Access,
	state: &Saved,
	run: &Run,
	who: &str,
	input: &Value,
) -> Result<Value> {
	let id = reference(input)?;
	let Some((queue, item, d)) = locate(&state.runtime, id) else {
		return legacy(access, &state.runtime, run, who, id).await;
	};
	if !recipient(&state.runtime, run, who, d) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	if let Destination::Member { task, message } = &d.destination
		&& !super::outbox::ledger_has_member_delivery(&mut **access.tx, *task, *message).await?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let q = &state.runtime.queues[queue];
	Ok(response(
		id,
		q,
		item,
		d,
		evidence(access, q, item, d).await?,
	))
}

/// Old notices have no host reference. Only an actual input ledger entry with
/// the server's deterministic key can stand in for one. Never search message text.
async fn legacy(
	access: &mut Access,
	runtime: &teams::Runtime,
	run: &Run,
	who: &str,
	id: Uuid,
) -> Result<Value> {
	for (name, q) in &runtime.queues {
		for (item, exec) in &q.executions {
			if !exec.deliveries.is_empty() || exec.phase != ItemPhase::Completed {
				continue;
			}
			for (index, event) in exec
				.history
				.iter()
				.filter(|e| e.operation == "deliver")
				.enumerate()
			{
				if event.to.as_deref() != Some(who) {
					continue;
				}
				let key = format!(
					"{}queue:{name}:{item}:{index}",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX
				);
				if Message::keyed_id(run.thread_id, &key) != id {
					continue;
				}
				let found = native::query(
					&Query::select()
						.column(Alias::new("seq"))
						.from(Alias::new("run_inputs"))
						.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
						.and_where(Expr::col("message_id").eq(Expr::value(id)))
						.and_where(Expr::col("idempotency_key").eq(key))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **access.tx)
				.await?;
				if found.is_none() {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				let d = Delivery::legacy(who.to_owned(), legacy_requests(exec, who));
				return Ok(response(
					id,
					q,
					item,
					&d,
					evidence(access, q, item, &d).await?,
				));
			}
		}
	}
	Err(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}

pub(super) fn legacy_requests(exec: &ItemExecution, who: &str) -> Option<BTreeSet<String>> {
	if exec.entries.len() != 1
		|| exec.judge_not_yet_attempts != 0
		|| exec.source_link.is_some()
		|| exec.history.iter().enumerate().any(|(i, e)| {
			e.seq != i as u64 + 1
				|| matches!(
					e.operation.as_str(),
					"back_pass" | "not_yet" | "correction_received" | "retry"
				) || e.operation == "host_return" && e.request_id.is_none()
		}) {
		return None;
	}
	let entry = exec.entries.first()?;
	let mut passes = exec.history.iter().filter(|e| e.operation == "pass");
	let exit = passes.next()?;
	if passes.next().is_some()
		|| exit.from.as_ref() != Some(entry)
		|| exit.to.as_deref() != Some(who)
		|| !exec
			.history
			.iter()
			.any(|e| e.operation == "complete" && e.seq > exit.seq)
	{
		return None;
	}
	let mut requests = BTreeSet::new();
	for event in &exec.history {
		if event.operation == "ask"
			&& (event.from.as_ref() != Some(entry)
				|| event.seq >= exit.seq
				|| !requests.insert(event.request_id.clone()?))
		{
			return None;
		}
		if matches!(event.operation.as_str(), "host_return" | "work_return")
			&& (!requests.contains(event.request_id.as_ref()?) || event.seq >= exit.seq)
		{
			return None;
		}
	}
	(!requests.is_empty()).then_some(requests)
}

fn decision(input: &Value) -> Result<(u64, Decision)> {
	let expected = input["expected_version"]
		.as_u64()
		.ok_or_else(|| Error::ToolRefused(CallRefusal::DecisionVersionMissing.refused()))?;
	let next = serde_json::from_value(
		json!({"decision":input["decision"],"reason":input["reason"],
        "explanation":input["explanation"]}),
	)
	.map_err(|_| Error::ToolRefused(CallRefusal::DeliveryDecisionInvalid.refused()))?;
	Ok((expected, next))
}

fn submitter(runtime: &teams::Runtime, queue: &str, item: &str) -> Option<Uuid> {
	let q = &runtime.queues[queue];
	let wave = &q.state.items[item].wave;
	match q.wave_waiters.get(wave)? {
		// The Conductor can inspect source and Pass waves without a wake.
		None => None,
		Some(seat) => {
			runtime
				.members
				.get(seat)
				.into_iter()
				.chain(runtime.draining_members.get(seat))
				.find(|m| Some(m.task) == q.executions[item].submitter_task)?
				.run
		}
	}
}

pub(crate) async fn decide(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	who: &str,
	input: &Value,
) -> Result<Value> {
	authorize(state, run, who, input)?;
	let id = reference(input)?;
	if let Some((_, _, d)) = locate(&state.runtime, id)
		&& let Destination::Member { task, message } = &d.destination
		&& !super::outbox::ledger_has_member_delivery(&mut **access.tx, *task, *message).await?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	apply_decision(access, None, f, state, input).await
}

pub(crate) async fn apply_decision(
	access: &mut Access,
	mapped: Option<&mut Access>,
	f: &Federation,
	state: &mut Saved,
	input: &Value,
) -> Result<Value> {
	let id = reference(input)?;
	if state.stream.is_some() && state.state.evidence_cutover.is_none() {
		let subnode = state
			.stream
			.as_ref()
			.map(|s| s.subnode)
			.unwrap_or_else(Uuid::nil);
		state
			.change_in(
				&f.store,
				&mut **access.tx,
				super::JournalChange::EvidenceGatesRetired,
				format!("evidence-gates-retired:{subnode}"),
			)
			.await?;
		let names: Vec<String> = state.runtime.queues.keys().cloned().collect();
		for name in names {
			super::sync_queue(state, &name)?;
		}
	}
	let (queue, item, d) = locate(&state.runtime, id).ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let (expected, next) = decision(input)?;
	let prior = d.state();
	let mut updated = d.clone();
	updated
		.decide(expected, next)
		.map_err(|why| Error::Conflict(why.into()))?;
	let q = &state.runtime.queues[queue];
	let who = &d.recipient;
	let required = q.executions[item]
		.requirement(queue)
		.filter(|r| r.recipients.contains(who));
	let retired = state.state.evidence_cutover.is_some();
	let requires_proof = !retired
		&& required.is_some_and(|r| r.require_evidence)
		&& updated.state() == DecisionState::Accepted;
	if retired {
		updated.waiting_for_evidence = false;
	} else if updated.waiting_for_evidence || requires_proof {
		let status = match mapped {
			Some(peer) => remote_evidence(access, peer, q, item, d).await?,
			None => evidence(access, q, item, d).await?,
		}
		.status;
		updated.verified_at_acceptance = requires_proof && status == EvidenceStatus::Verified;
		updated.waiting_for_evidence = status == EvidenceStatus::Unverifiable;
	}
	let blocked = required.is_some()
		&& (updated.state() == DecisionState::Rejected
			|| (!retired
				&& requires_proof
				&& !updated.verified_at_acceptance
				&& !updated.waiting_for_evidence));
	updated.reported_block = blocked;
	let output = json!({"delivery_ref":id,"state":updated.state(),"version":updated.version()});
	let mut recipients = BTreeSet::new();
	if prior != DecisionState::Undecided || updated.state() != DecisionState::Accepted || blocked {
		recipients.extend(submitter(&state.runtime, queue, item));
	}
	if blocked {
		recipients.extend(state.runtime.conductor);
	}
	for target in recipients {
		let notice = QueueNotice::Decision {
			queue: queue.to_string(),
			wave: q.state.items[item].wave.clone(),
			item: item.to_string(),
			recipient: who.clone(),
			state: updated.state(),
			version: updated.version(),
			plan_change_required: blocked,
		}
		.with_reason(updated.decisions.last().and_then(|v| v.reason));
		notify_run_caused(
			&f.store,
			access.tx.native_mut(),
			target,
			&notice,
			format!(
				"{}decision:{id}:{}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				updated.version()
			),
			state.cause(),
		)
		.await?;
	}
	let (queue, item) = (queue.to_owned(), item.to_owned());
	state
		.runtime
		.queues
		.get_mut(&queue)
		.and_then(|q| {
			q.update_progress(&item, |prog| {
				prog.deliveries.insert(id, updated);
			})
		})
		.ok_or_else(|| Error::Internal("a located delivery is missing from its Queue".into()))?;
	// A decision is a new version of the delivery, so a proof of the earlier one
	// no longer clears the queue.
	pilot::refresh_delivery_in(
		&f.store,
		&mut **access.tx,
		state,
		&queue,
		chrono::Utc::now(),
	)
	.await?;
	Ok(output)
}

fn wave_key(input: &Value) -> Result<(&str, &str)> {
	input["queue"]
		.as_str()
		.zip(input["wave"].as_str())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::WaveNotNamed.refused()))
}

pub(crate) async fn wave(
	access: &mut Access,
	state: &Saved,
	run: &Run,
	caller: Option<&str>,
	input: &Value,
) -> Result<Value> {
	let (queue, wave) = wave_key(input)?;
	let q = state
		.runtime
		.queues
		.get(queue)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if let Some(who) = caller {
		if q.wave_waiters.get(wave).and_then(|w| w.as_deref()) != Some(who) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
	} else if state.runtime.conductor != Some(run.id) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let selected: BTreeSet<String> = serde_json::from_value(
		input
			.get("recipients")
			.cloned()
			.unwrap_or_else(|| json!([])),
	)?;
	let mut counts = Counts::default();
	let mut items = Vec::new();
	let mut completed = 0;
	let mut required_met = 0;
	let mut required_items = 0;
	let mut summary = q.summary();
	summary.items.retain(|e| e.wave == wave);
	if summary.items.is_empty() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let ids: Vec<_> = summary
		.items
		.iter()
		.map(|entry| entry.item_id.as_str())
		.collect();
	if caller.is_some()
		&& ids
			.iter()
			.any(|id| q.executions.get(*id).and_then(|e| e.submitter_task) != Some(run.task_id))
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let context = proof_context(access, q, &ids, Some(&state.runtime)).await?;
	let previous = std::mem::replace(&mut access.context, context);
	let filtered = filter_current_queues(access, std::slice::from_mut(&mut summary)).await;
	access.context = previous;
	filtered?;
	let mut total_outstanding = Vec::new();
	for entry in summary.items {
		let exec = q
			.executions
			.get(&entry.item_id)
			.ok_or_else(|| Error::Internal("a summarized work item has no execution".into()))?;
		let mut deliveries = Vec::new();
		let mut item_outstanding = Vec::new();
		if exec.phase == ItemPhase::Completed {
			completed += 1;
			let expected_delivered = exec.deliveries.values().filter(|d| d.delivered()).count();
			if !entry.history.is_empty() && entry.deliveries.len() == expected_delivered {
				let verified = super::outbox::verified_item_deliveries(
					&mut **access.tx,
					state,
					queue,
					&entry.item_id,
					exec,
				)
				.await?;
				counts.count_item(verified.deliveries.iter(), &selected);
				if exec.requirement(queue).is_some() {
					required_items += 1;
					required_met +=
						usize::from(verified.all_verified && exec.acceptance_met(queue));
				}
				for d in verified.deliveries.iter().filter(|d| d.delivered()) {
					deliveries.push(
						json!({"recipient":d.recipient,"state":d.state(),"version":d.version(),
                        "reason":d.decisions.last().and_then(|v|v.reason)}),
					);
				}
				for blocked in &verified.outstanding {
					let mut wave_blocked = blocked.clone();
					if let Some(obj) = wave_blocked.as_object_mut() {
						obj.insert("item_id".into(), json!(entry.item_id));
					}
					total_outstanding.push(wave_blocked);
				}
				item_outstanding = verified.outstanding;
			}
		}
		items.push(json!({
			"item_id": entry.item_id,
			"status": entry.status,
			"deliveries": deliveries,
			"outstanding_deliveries": item_outstanding,
		}));
	}
	Ok(json!({
		"queue": queue,
		"wave": wave,
		"completed": completed,
		"required_items": required_items,
		"requirements_met": required_met,
		"counts": counts,
		"outstanding_deliveries": total_outstanding,
		"items": items,
	}))
}

pub(crate) async fn conductor_wave(access: &mut Access, run: &Run, input: &Value) -> Result<Value> {
	let (queue, id) = wave_key(input)?;
	let mut roots = plan::subnode_threads(&mut **access.tx, run.thread_id).await?;
	roots.push(run.thread_id);
	for root in roots {
		if let Some(state) = super::super::saved(access, root).await?
			&& state
				.runtime
				.queues
				.get(queue)
				.is_some_and(|q| q.state.items.values().any(|r| r.wave == id))
		{
			return wave(access, &state, run, None, input).await;
		}
	}
	Err(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}

pub(super) fn current_run(runtime: &teams::Runtime, d: &Delivery) -> Option<Uuid> {
	match &d.destination {
		Destination::Member { task, .. } => {
			runtime
				.members
				.get(&d.recipient)
				.into_iter()
				.chain(runtime.draining_members.get(&d.recipient))
				.find(|m| m.task == *task)?
				.run
		}
		Destination::Queue { queue, item } => {
			runtime
				.queues
				.get(queue)?
				.executions
				.get(item)?
				.participants
				.get(&d.recipient)?
				.run
		}
		_ => None,
	}
}

/// The dispatcher scans indexed follow-ups even when every item has settled.
/// Recheck as the receiving Run. The creator's access must never stand in for it.
pub(super) async fn recheck(
	access: &mut Access,
	f: &Federation,
	retire: &mut BTreeSet<Uuid>,
	state: &mut Saved,
) -> Result<()> {
	let retired = state.state.evidence_cutover.is_some();
	if !retired {
		prelock_recheck_threads(&mut **access.tx, &state.runtime, &[]).await?;
	}
	let now = chrono::Utc::now();
	let mut notices = BTreeMap::<Uuid, Vec<DeliveryUpdate>>::new();
	let mut changes = Vec::new();
	let mut wait_starts = Vec::new();
	let mut wait_spends = Vec::new();
	for (name, q) in &state.runtime.queues {
		for (item, exec) in &q.executions {
			if retired {
				if exec.phase != ItemPhase::Completed || exec.acceptance_met(name) {
					continue;
				}
				let Some(req) = exec.requirement(name) else {
					continue;
				};
				let mut seat_status = BTreeMap::<String, RecipientStatus>::new();
				for seat in &req.recipients {
					let deliveries_for_seat: Vec<_> = exec
						.deliveries
						.iter()
						.filter(|(_, d)| d.recipient == *seat && d.delivered())
						.collect();
					if deliveries_for_seat.is_empty() {
						seat_status.insert(seat.clone(), RecipientStatus::Live);
						continue;
					}
					let mut ended = false;
					let mut hold_unresolvable = false;
					for (did, d) in deliveries_for_seat {
						if matches!(d.destination, Destination::Node { .. }) {
							// Remote recipients run on another Node and cannot be
							// probed via local `current_run`; keep them live until
							// a remote decision arrives or the acceptance wait expires.
							continue;
						}
						let Some(run_id) = current_run(&state.runtime, d) else {
							ended = true;
							break;
						};
						let run = RunInput::read_run(&mut **access.tx, run_id).await?;
						if run.phase().is_terminal() {
							ended = true;
							break;
						}
						if d.state() == DecisionState::OnHold
							&& !state.state.follow_ups.has_live_for_delivery(*did, now)
						{
							let unresolvable = d.producer.as_ref().is_none_or(|p| {
								state
									.state
									.follow_ups
									.is_budget_exhausted(p.attempt_id, now)
							});
							if unresolvable {
								hold_unresolvable = true;
							}
						}
					}
					let status = if ended {
						RecipientStatus::Ended
					} else if hold_unresolvable {
						RecipientStatus::HoldUnresolvable
					} else {
						RecipientStatus::Live
					};
					seat_status.insert(seat.clone(), status);
				}
				let downstream = exec.downstream_status(name, now, |seat| {
					seat_status
						.get(seat)
						.copied()
						.unwrap_or(RecipientStatus::Live)
				});
				match downstream {
					DownstreamStatus::Satisfied | DownstreamStatus::Waiting { .. } => {}
					DownstreamStatus::NeedsBudget => {
						if state.stream.is_some() {
							wait_starts.push((name.clone(), item.clone()));
						}
					}
					DownstreamStatus::ReferConductor => {
						if state.stream.is_some() && exec.acceptance_wait.is_some() {
							wait_spends.push((name.clone(), item.clone()));
						}
						for (id, d) in &exec.deliveries {
							if !d.delivered()
								|| !req.recipients.contains(&d.recipient)
								|| d.reported_block || d.state() == DecisionState::Accepted
							{
								continue;
							}
							let reason = match seat_status.get(&d.recipient).copied() {
								Some(RecipientStatus::Ended) => BlockCause::RecipientEnded,
								Some(RecipientStatus::HoldUnresolvable) => {
									BlockCause::DeliveryHoldUnresolvable
								}
								_ => BlockCause::AcceptanceWaitExpired,
							};
							let mut changed = d.clone();
							changed.waiting_for_evidence = false;
							changed.reported_block = true;
							let mut targets = BTreeSet::new();
							targets.extend(state.runtime.conductor);
							targets.extend(submitter(&state.runtime, name, item));
							for target in targets {
								notices
									.entry(target)
									.or_default()
									.push(DeliveryUpdate::Blocked {
										queue: name.to_string(),
										wave: q.state.items[item].wave.clone(),
										item_id: item.to_string(),
										recipient: d.recipient.clone(),
										plan_change_required: true,
										reason,
									});
							}
							changes.push((name.clone(), item.clone(), *id, changed));
						}
					}
				}
				continue;
			}
			if !exec.needs_follow_up(name) {
				continue;
			}
			for (id, d) in &exec.deliveries {
				if !d.delivered() {
					continue;
				}
				let required = exec
					.requirement(name)
					.is_some_and(|r| r.recipients.contains(&d.recipient));
				if !d.waiting_for_evidence
					&& (!required || d.reported_block || d.state() == DecisionState::Accepted)
				{
					continue;
				}
				let Some(run_id) = current_run(&state.runtime, d) else {
					continue;
				};
				let run = RunInput::read_run(&mut **access.tx, run_id).await?;
				let mut changed = d.clone();
				let mut cause = None;
				if run.phase().is_terminal() {
					if required && !d.reported_block {
						cause = Some(BlockCause::RecipientEnded);
					}
					changed.waiting_for_evidence = false;
				} else if d.waiting_for_evidence && recipient(&state.runtime, &run, &d.recipient, d)
				{
					let mut reader = match super::recipient::Recipient::Recheck(access, retire)
						.bind(&f.store, &run)
						.await
					{
						Ok(Some(a)) => a,
						Ok(None) | Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => continue,
						Err(e) => return Err(e),
					};
					let check = evidence(&mut reader, q, item, d)
						.await
						.map_err(|error| reader.named(error));
					reader.finish_borrow().await?;
					let check = check?;
					if check.status == EvidenceStatus::Unverifiable {
						continue;
					}
					changed.waiting_for_evidence = false;
					if d.state() == DecisionState::Accepted {
						changed.verified_at_acceptance = check.status == EvidenceStatus::Verified;
						if !changed.verified_at_acceptance {
							cause = Some(BlockCause::RequiredReplyAbsent);
						}
					}
					notices
						.entry(run_id)
						.or_default()
						.push(DeliveryUpdate::Verification {
							delivery_ref: id.to_owned(),
							status: UpdateStatus::VerificationAvailable,
							version: d.version(),
						});
				} else {
					continue;
				}
				if let Some(reason) = cause {
					changed.reported_block = true;
					let mut targets = BTreeSet::new();
					targets.extend(state.runtime.conductor);
					targets.extend(submitter(&state.runtime, name, item));
					for target in targets {
						notices
							.entry(target)
							.or_default()
							.push(DeliveryUpdate::Blocked {
								queue: name.to_string(),
								wave: q.state.items[item].wave.clone(),
								item_id: item.to_string(),
								recipient: d.recipient.clone(),
								plan_change_required: true,
								reason,
							});
					}
				}
				changes.push((name.clone(), item.clone(), *id, changed));
			}
		}
	}
	for (name, item) in wait_starts {
		let deadline = now + aidash_domain::BoundedWaitSeconds::TEAM_CEILING.duration();
		let _ = state
			.change_in(
				&f.store,
				&mut **access.tx,
				super::JournalChange::AcceptanceWaitStarted {
					queue: name.clone(),
					item: item.clone(),
					deadline,
					budget: 1,
				},
				format!("acceptance-wait-start:{name}:{item}"),
			)
			.await?;
		super::sync_queue(state, &name)?;
	}
	for (name, item) in wait_spends {
		let _ = state
			.change_in(
				&f.store,
				&mut **access.tx,
				super::JournalChange::AcceptanceWaitSpent {
					queue: name.clone(),
					item: item.clone(),
				},
				format!("acceptance-wait-spent:{name}:{item}"),
			)
			.await?;
		super::sync_queue(state, &name)?;
	}
	for (name, item, id, d) in changes {
		state
			.runtime
			.queues
			.get_mut(&name)
			.and_then(|q| {
				q.update_progress(&item, |prog| {
					prog.deliveries.insert(id, d);
				})
			})
			.ok_or_else(|| {
				Error::Internal("a located delivery is missing from its Queue".into())
			})?;
	}
	for (target, updates) in notices {
		let content = json!({"delivery_updates":&updates});
		let key = format!(
			"{}delivery-check:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			crate::registry::digest(&content)
		);
		notify_run_caused(
			&f.store,
			access.tx.native_mut(),
			target,
			&[QueueNotice::DeliveryUpdates { updates }.into()],
			key,
			state.cause(),
		)
		.await?;
	}
	Ok(())
}

pub(crate) fn node_references(runtime: &teams::Runtime, key: &str) -> Vec<Uuid> {
	runtime
		.queues
		.values()
		.flat_map(|q| q.executions.values())
		.flat_map(|exec| exec.deliveries.iter())
		.filter_map(|(id, d)| {
			matches!(&d.destination,Destination::Node{key:reserved,..} if reserved==key)
				.then_some(*id)
		})
		.collect()
}

/// Use the origin's handoff pointer. Neither the Card nor the seat is caller-selected.
pub(crate) async fn remote_state(
	access: &mut Access,
	task: Uuid,
	id: Uuid,
	read_only: bool,
) -> Result<(Uuid, Saved)> {
	let card: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff_card_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let card = card.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if read_only {
		teams::require_delivery_history(access, card).await?;
	} else {
		teams::require_open_root(access, card).await?;
	}
	let state = super::super::saved(access, card)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let (_, _, d) = locate(&state.runtime, id).ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if !matches!(d.destination,Destination::Node{task:Some(bound),delivered:true,..} if bound==task)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok((card, state))
}

/// Apply the same two live checks when verifying a Goal as when returning a receipt.
async fn remote_evidence(
	home: &mut Access,
	mapped: &mut Access,
	q: &WorkQueueRuntime,
	item: &str,
	d: &Delivery,
) -> Result<Evidence> {
	let check = evidence(home, q, item, d).await?;
	if check.status == EvidenceStatus::Unverifiable {
		return Ok(check);
	}
	evidence(mapped, q, item, d).await
}

pub(crate) async fn remote_read(
	home: &mut Access,
	mapped: &mut Access,
	state: &Saved,
	id: Uuid,
) -> Result<Value> {
	let (queue, item, d) = locate(&state.runtime, id).ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let q = &state.runtime.queues[queue];
	let result = remote_evidence(home, mapped, q, item, d).await?;
	Ok(response(id, q, item, d, result))
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::topology::work_queue::QueueEvent;

	#[test]
	fn legacy_read_requires_one_intact_path_and_cannot_turn_into_acceptance() {
		let mut exec = ItemExecution::new("page", BTreeSet::from(["reader".to_owned()]));
		exec.phase = ItemPhase::Completed;
		for (operation, from, to, id) in [
			("ask", "reader", "reviewer", Some("a")),
			("work_return", "reviewer", "reader", Some("a")),
			("pass", "reader", "collector", None),
			("complete", "", "", None),
			("deliver", "", "collector", None),
		] {
			exec.history.push(QueueEvent {
				judgment_run: None,
				seq: exec.history.len() as u64 + 1,
				operation: operation.into(),
				from: Some(from.into()),
				to: Some(to.into()),
				request_id: id.map(str::to_owned),
				..QueueEvent::default()
			});
		}
		let status = |item: &ItemExecution| {
			Delivery::legacy("collector".into(), legacy_requests(item, "collector"))
				.evidence(&item.history)
				.status
		};
		assert_eq!(status(&exec), EvidenceStatus::Verified);
		assert!(exec.deliveries.is_empty());
		let mut missing = exec.clone();
		missing.history.remove(1);
		assert_eq!(status(&missing), EvidenceStatus::Unverifiable);
		let mut revised = exec.clone();
		revised.judge_not_yet_attempts = 1;
		assert_eq!(status(&revised), EvidenceStatus::Unverifiable);
		exec.history[1].request_id = Some("sibling".into());
		assert_eq!(status(&exec), EvidenceStatus::Unverifiable);
	}

	#[test]
	fn acknowledge_node_clears_outbox_wait_and_records_deliver_event_once() {
		let mut runtime = teams::Runtime::default();
		let mut q_rt = WorkQueueRuntime::new(
			"pages",
			Some(1),
			aidash_domain::topology::team::QueuedSlot {
				queue: "pages".into(),
				members: BTreeSet::from(["worker".into()]),
				entries: BTreeSet::from(["worker".into()]),
				exits: BTreeSet::from(["worker".into()]),
				upstream: BTreeSet::new(),
			},
		);
		let delivery_id = Uuid::new_v4();
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["worker".into()]));
		exec.phase = ItemPhase::Completed;
		let mut delivery = Delivery::legacy("remote_collector".into(), None);
		delivery.destination = Destination::Node {
			key: "node-key-1".into(),
			task: None,
			delivered: false,
		};
		delivery.waiting_for_evidence = true;
		exec.deliveries.insert(delivery_id, delivery);
		q_rt.executions.insert("p1".into(), exec);
		runtime.queues.insert("pages".into(), q_rt);

		let task_id = Uuid::new_v4();
		reserve_node(&mut runtime, "node-key-1", task_id);
		assert!(acknowledge_node(&mut runtime, "node-key-1", task_id));
		let exec = &runtime.queues["pages"].executions["p1"];
		assert!(exec.deliveries[&delivery_id].delivered());
		assert!(!exec.deliveries[&delivery_id].waiting_for_evidence);
		assert_eq!(
			exec.history
				.iter()
				.filter(|e| e.operation == "deliver" && e.to.as_deref() == Some("remote_collector"))
				.count(),
			1
		);
		assert!(!acknowledge_node(&mut runtime, "node-key-1", task_id));
	}
}
