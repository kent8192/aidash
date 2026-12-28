//! Bounded Card Writer orchestration for Delivery Follow-ups (`queue_delivery_ask`, ADR 0274).
//!
//! A follow-up is strictly outside the original closed item's Work, Task Layer,
//! Goal Judge, and dispatch pool:
//! - Checks live recipient authority before revealing target existence or replaying.
//! - Enforces the shared 2-round / 900s / queue-capacity-2 / per-source-serial ledger
//!   and live WaitGraph cycle prevention via `aidash_domain::topology::work_queue::follow_up::Ledger`.
//! - Spawns a fresh short-lived Task under the delivering Exit Agent's exact pinned
//!   binding without reviving closed Participant Tasks or re-Folding the original Item Output Folder.
//! - Delivers private clarifications only to the asking recipient under live authority,
//!   records independent amended `DeliverableId`s with `CorrectiveLink`s (ADR 0253),
//!   and notifies other authorized recipients without overwriting their Deliveries or
//!   revoking historical `Accepted` decisions.

use super::*;
use crate::apps::workspaces::repositories::lineage;
use aidash_domain::agent_result::NoticeText;
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::settlement::DeliverableId;
use aidash_domain::topology::{
	team::deadlock::WaitNode,
	work_queue::{
		delivery::Destination,
		follow_up::{Admission, Closure, Decision, Event, Origin, Question, Reply, Request},
	},
};

const MAX_QUESTION_CHARS: usize = 4000;

fn admitted_receipt(
	request_id: String,
	delivery_ref: Uuid,
	deadline: chrono::DateTime<Utc>,
	now: chrono::DateTime<Utc>,
	open: bool,
) -> Result<Value> {
	let remaining = if open && deadline > now {
		Some(aidash_domain::BoundedWaitSeconds::try_new(
			(deadline - now).num_seconds().max(1) as u64,
		).map_err(|e| Error::Internal(e.to_string()))?)
	} else {
		None
	};
	let mut receipt = json!({
		"status": "admitted",
		"request_id": request_id,
		"delivery_ref": delivery_ref,
		"deadline": deadline,
	});
	ToolOutcome::TeamAction(TeamActionOutcome::DeliveryFollowUp { remaining })
		.write_receipt(&mut receipt);
	Ok(receipt)
}

fn refusal_receipt(delivery_ref: Uuid, cause: CallRefusal, notified_conductor: bool) -> Value {
	let explained = serde_json::to_value(aidash_domain::agent_result::Explain::explain(&cause))
		.unwrap_or_default();
	let code = explained["code"].as_str().unwrap_or("refused");
	let reason = explained["message"]
		.as_str()
		.unwrap_or("Delivery follow-up refused.");
	json!({
		"status": "refused",
		"code": code,
		"reason": reason,
		"delivery_ref": delivery_ref,
		"notified_conductor": notified_conductor,
		"refusal": cause.refused(),
	})
}

fn parse_ask_input(input: &Value) -> Result<(Uuid, String)> {
	let delivery_ref = input["delivery_ref"]
		.as_str()
		.and_then(|s| Uuid::parse_str(s).ok())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::DeliveryRefMissing.refused()))?;
	let raw_question = input["question"].as_str().map(str::trim).unwrap_or("");
	if raw_question.is_empty() {
		return Err(Error::ToolRefused(
			CallRefusal::FieldEmpty {
				words: "question".into(),
			}
			.refused(),
		));
	}
	if raw_question.chars().count() > MAX_QUESTION_CHARS {
		return Err(Error::ToolRefused(
			CallRefusal::NodeQuestionInvalid {
				words: "Provide a follow-up question of 1 to 4000 characters.".into(),
			}
			.refused(),
		));
	}
	let question = raw_question.to_owned();
	Ok((delivery_ref, question))
}

async fn caller_authorized_for_delivery(
	access: &mut Access,
	state: &Saved,
	run: &Run,
	who: &str,
	delivery_ref: Uuid,
) -> Result<bool> {
	let Some((_, _, d)) = deliveries::locate(&state.runtime, delivery_ref) else {
		return Ok(false);
	};
	if d.recipient != who || !d.delivered() || d.lost_message.is_some() {
		return Ok(false);
	}
	match &d.destination {
		Destination::Member { task, message } => {
			if *task != run.task_id {
				return Ok(false);
			}
			let seat_matches = state
				.runtime
				.members
				.get(who)
				.into_iter()
				.chain(state.runtime.draining_members.get(who))
				.any(|m| m.task == *task && m.run == Some(run.id));
			if !seat_matches {
				return Ok(false);
			}
			outbox::ledger_has_member_delivery(&mut **access.tx, *task, *message).await
		}
		Destination::Queue { queue, item } => Ok(state
			.runtime
			.queues
			.get(queue)
			.and_then(|q| q.executions.get(item))
			.and_then(|e| e.participants.get(who))
			.is_some_and(|p| p.task == run.task_id && p.run == Some(run.id))),
		Destination::Node { .. } | Destination::Waiting => Ok(false),
	}
}

fn requester_wait_node(state: &Saved, run: &Run, who: &str) -> WaitNode {
	if let Some((queue, item, participant)) = participant_location(&state.runtime, run.task_id) {
		WaitNode::item_participant(queue, item, participant)
	} else {
		WaitNode::team(who)
	}
}

fn build_live_wait_graph(state: &Saved) -> aidash_domain::topology::team::deadlock::WaitGraph {
	let mut graph = deadlock::build_wait_graph(state);
	for open in state.state.follow_ups.open_requests() {
		let requester = WaitNode::team(&open.question.origin.participant);
		open.add_waits(&mut graph, requester, None);
	}
	graph
}

/// Checks whether a live shell/tool process held by `requester_task` blocks a
/// scarce 1-Pod or concurrency-1 resource that cannot be released safely under ADR 0209.
async fn blocking_resource_holder(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
	queue_name: &str,
	requester_task: Uuid,
	requester_node: &WaitNode,
) -> Result<Option<WaitNode>> {
	let tight_concurrency = state
		.runtime
		.queues
		.get(queue_name)
		.is_some_and(|q| q.state.scaler.max_concurrency == Some(1));
	if !tight_concurrency {
		return Ok(None);
	}
	let Some(tenant) = state.stream.as_ref().map(|s| s.tenant.as_str()) else {
		return Ok(None);
	};
	// orm-query-exception: aggregates active core_operations across a task's runs via join
	let live_ops: i64 = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from_as(Alias::new("core_operations"), Alias::new("o"))
			.inner_join(
				reinhardt::query::TableRef::table_alias(
					Alias::new("task_executions"),
					Alias::new("r"),
				),
				reinhardt::query::Condition::all()
					.add(Expr::col(("o", "run_id")).equals(("r", "id")))
					.add(Expr::col(("o", "tenant")).equals(("r", "tenant"))),
			)
			.and_where(Expr::col(("o", "tenant")).eq(tenant))
			.and_where(Expr::col(("r", "task_id")).eq(Expr::value(requester_task)))
			.and_where(
				Expr::col(("o", "state")).is_in(
					[
						aidash_domain::capabilities::operations::OperationState::Prepared,
						aidash_domain::capabilities::operations::OperationState::Submitted,
						aidash_domain::capabilities::operations::OperationState::Running,
						aidash_domain::capabilities::operations::OperationState::Cancelling,
					]
					.map(aidash_domain::capabilities::operations::OperationState::as_str),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await?;
	if live_ops > 0 {
		return Ok(Some(requester_node.clone()));
	}
	Ok(None)
}

/// Request system cancellation for a closed Delivery Follow-up Task's open Runs
/// so expired, revoked, or orphaned work cannot continue consuming resources (ADR 0274).
async fn stop_follow_up_worker_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
	task_id: Uuid,
) -> Result<()> {
	let Some(tenant) = state.stream.as_ref().map(|s| s.tenant.as_str()) else {
		return Ok(());
	};
	// orm-query-exception: passed as a `SelectStatement` subquery to `run_stops::stop_runs`
	let tasks = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(Expr::value(task_id)))
		.to_owned();
	crate::apps::execution::repositories::run_stops::stop_runs(tx, tenant, tasks).await
}

async fn ensure_evidence_cutover(
	access: &mut Access,
	f: &Federation,
	root: Uuid,
	state: &mut Saved,
) -> Result<()> {
	if state.stream.is_some() && state.state.evidence_cutover.is_none() {
		let subnode = state.stream.as_ref().map(|s| s.subnode).unwrap_or(root);
		state
			.change_in(
				&f.store,
				&mut **access.tx,
				JournalChange::EvidenceGatesRetired,
				format!("evidence-gates-retired:{subnode}"),
			)
			.await?;
		let names: Vec<String> = state.runtime.queues.keys().cloned().collect();
		for name in names {
			sync_queue(state, &name)?;
		}
	}
	Ok(())
}

/// Handle `queue_delivery_ask` from an authorized recipient on the same Node (ADR 0274).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	root: Uuid,
	who: &str,
	input: &Value,
	key: &str,
) -> Result<Value> {
	let (delivery_ref, question_text) = parse_ask_input(input)?;
	if !run.is_local(f.store.deployment.as_str()) {
		return Err(Error::ToolRefused(
			CallRefusal::CrossNodeUnsupported.refused(),
		));
	}
	ensure_evidence_cutover(access, f, root, state).await?;

	let now = Utc::now();
	let authorized = caller_authorized_for_delivery(access, state, run, who, delivery_ref).await?;
	let located = deliveries::locate(&state.runtime, delivery_ref)
		.map(|(q, i, d)| (q.to_owned(), i.to_owned(), d.clone()));
	let (queue_name, item_id, delivery) = match located {
		Some((q, i, d)) => (q, i, Some(d)),
		None => (String::new(), String::new(), None),
	};

	let producer_binding = delivery.as_ref().and_then(|d| {
		let producer = d.producer.as_ref()?;
		// Require the live Topology binding for the Exit seat to still match the
		// immutable binding that produced this Delivery (never substitute a replacement).
		state
			.state
			.topology
			.as_ref()
			.and_then(|t| t.bindings.get(&producer.participant))
			.map(|b| b.agent.clone())
			.or_else(|| {
				state
					.runtime
					.queues
					.get(&queue_name)
					.and_then(|q| q.executions.get(&item_id))
					.and_then(|e| e.pinned())
					.and_then(|pin| pin.bindings.get(&producer.participant))
					.map(|b| b.agent.clone())
			})
	});

	let requester = requester_wait_node(state, run, who);
	let graph = build_live_wait_graph(state);
	let resource_holder = if authorized && !queue_name.is_empty() {
		blocking_resource_holder(
			&mut **access.tx,
			state,
			&queue_name,
			run.task_id,
			&requester,
		)
		.await?
	} else {
		None
	};
	let subnode_live =
		state.runtime.stopped.is_none() && state.state.stopped.is_none() && !state.state.finished();

	let question = Question {
		origin: Origin {
			participant: who.to_owned(),
			task_id: run.task_id,
			run_id: run.id,
		},
		operation: key.to_owned(),
		delivery_ref,
		question: question_text,
	};
	let decision = state.state.follow_ups.decide(
		question,
		Admission {
			authorized,
			same_node: run.is_local(f.store.deployment.as_str()),
			subnode_live,
			producer_binding: producer_binding.as_ref(),
			queue: &queue_name,
			item: &item_id,
			delivery: delivery.as_ref(),
			graph: &graph,
			requester,
			resource_holder: resource_holder.clone(),
		},
		now,
	);

	match decision {
		Decision::Replay(Ok(request_id)) => {
			let deadline = state
				.state
				.follow_ups
				.get(&request_id)
				.map(|r| r.deadline)
				.unwrap_or(now);
			let open = state.state.follow_ups.is_open(&request_id);
			admitted_receipt(request_id, delivery_ref, deadline, now, open)
		}
		Decision::Replay(Err(cause)) => Ok(refusal_receipt(delivery_ref, cause, false)),
		Decision::Record(event) => {
			let journal_key = format!("delivery-follow-up:{}:{key}", run.id);
			let (recorded, _) = state
				.append(
					&mut **access.tx,
					JournalChange::DeliveryFollowUp(event.clone()),
					journal_key,
					None,
					now,
				)
				.await?;
			if let JournalChange::Refused(reason) = recorded.change {
				return Ok(teams::send_refusal(&reason));
			}
			match event {
				Event::Refused {
					cause,
					notified_conductor,
					..
				} => {
					if notified_conductor && let Some(conductor) = state.runtime.conductor {
						let detail = if resource_holder.is_some() {
							format!(
								"Delivery Follow-up for {delivery_ref} refused ({cause:?}) because requester {who} holds a live scarce resource that cannot be safely released."
							)
						} else {
							format!("Delivery Follow-up for {delivery_ref} refused: {cause:?}.")
						};
						let notice = [NoticeText::unrecorded(detail)];
						let notice_key = format!(
							"{}follow-up-refused:{delivery_ref}:{:?}",
							aidash_domain::run_input::TEAM_NOTICE_PREFIX,
							cause
						);
						notify_run_caused(
							&f.store,
							access.tx.native_mut(),
							conductor,
							&notice,
							notice_key,
							state.cause(),
						)
						.await?;
					}
					// Return a refusal receipt through the committing path so
					// `teams.rs` persists both `Event::Refused` and the
					// Conductor notice instead of rolling them back.
					Ok(refusal_receipt(delivery_ref, cause, notified_conductor))
				}
				Event::Admitted(request) => {
					// Spawn the fresh short-lived follow-up Task immediately when possible;
					// if deferred, `reconcile` drains `pending_wakes` on the next pass.
					let _ = spawn_follow_up_task_in(access, f, root, state, &request, now).await;
					admitted_receipt(
						request.request_id,
						delivery_ref,
						request.deadline,
						now,
						true,
					)
				}
				_ => Err(Error::Internal(
					"unexpected DeliveryFollowUp decision event".into(),
				)),
			}
		}
	}
}

fn follow_up_prompt(request: &Request) -> String {
	format!(
		"Delivery Follow-up Request (request_id: {request_id})\n\
Queue: {queue}\n\
Item: {item}\n\
Original DeliverableId: {deliverable}\n\
Delivery Reference: {delivery_ref}\n\
Requester: {requester}\n\n\
The recipient of your previous delivery asked a follow-up question:\n\
{question}\n\n\
Instructions:\n\
- Answer the question clearly and concisely in your final reply.\n\
- Only use information you are currently authorized to read.\n\
- If files are missing or need correction, produce new/amended files in your own output or Drive without overwriting the original item's settled Task Layer.\n\
- Do not invoke queue_delivery_ask or team routing tools.",
		request_id = request.request_id,
		queue = request.queue,
		item = request.item,
		deliverable = request.producer.deliverable_id.as_uuid(),
		delivery_ref = request.question.delivery_ref,
		requester = request.question.origin.participant,
		question = request.question.question,
	)
}

async fn spawn_follow_up_task_in(
	access: &mut Access,
	f: &Federation,
	root: Uuid,
	state: &mut Saved,
	request: &Request,
	now: DateTime<Utc>,
) -> Result<bool> {
	let Some(stream) = state.stream.as_ref() else {
		return Ok(false);
	};
	let subnode_id = stream.subnode;
	let subnode = lock_for_queue(
		&mut **access.tx,
		&access.identity.tenant,
		aidash_domain::subnodes::SubnodeId(subnode_id),
	)
	.await?;
	// orm-query-exception: executes on `&mut dyn TransactionExecutor` via `scalar_optional`
	let creator_run_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("creator_run_id"))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("id").eq(Expr::value(subnode_id)))
			.and_where(Expr::col("state").eq("active"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let Some(creator_run_id) = creator_run_id else {
		return Ok(false);
	};
	let creator_run = RunInput::read_run(&mut **access.tx, creator_run_id).await?;
	let creator_meta = creator_run.metadata();
	let exec_ref = state
		.runtime
		.queues
		.get(&request.queue)
		.and_then(|q| q.executions.get(&request.item));
	let pinned_ref = exec_ref.and_then(|e| e.pinned());
	let saved_external_seat = exec_ref
		.and_then(|e| e.participants.get(&request.producer.participant))
		.and_then(|p| p.external_agent.clone());
	let external_seat = if let Some(seat) = saved_external_seat {
		Some(seat)
	} else {
		let doc_and_rev = pinned_ref
			.map(|pin| (&pin.document, pin.revision))
			.or_else(|| {
				state
					.state
					.topology
					.as_ref()
					.map(|t| (&t.document, state.state.revision))
			});
		match doc_and_rev.and_then(|(doc, rev)| {
			doc.participants
				.iter()
				.find(|p| p.id() == request.producer.participant)
				.map(|p| (p, rev))
		}) {
			Some((
				aidash_domain::topology::Participant::ExternalAgent { external_agent, .. },
				topology_revision,
			)) => {
				let reference = aidash_domain::registry::EntityRef::parse_short(external_agent)
					.filter(|r| !r.is_latest())
					.ok_or_else(|| {
						Error::Internal("a pinned Participant reference does not parse".into())
					})?;
				let entry = crate::authorization::catalog::resolve(
					access,
					&reference,
					"external_agent",
					"agent.execute",
				)
				.await?;
				let harness: aidash_domain::external_agent::Harness =
					serde_json::from_value(entry.config.get("harness").cloned().ok_or_else(
						|| Error::Internal("a pinned external Agent declares no harness".into()),
					)?)?;
				let model = entry
					.config
					.get("model")
					.and_then(Value::as_str)
					.map(str::to_owned);
				let guidance = entry
					.config
					.get("guidance")
					.and_then(Value::as_str)
					.map(str::to_owned);
				Some(aidash_domain::external_agent::ExternalAgentSnapshot {
					entry: EntityRef::from(&entry),
					harness,
					model,
					guidance,
					auth_mode:
						aidash_domain::external_agent::ExternalAgentAuthMode::for_harness_and_offering(
							harness,
							f.store.offering,
						),
					authorization:
						aidash_domain::external_agent::ExternalAgentAuthorizationBasis::DirectSeat {
							seat_id: request.producer.participant.clone(),
							topology_revision,
						},
				})
			}
			_ => None,
		}
	};
	let pinned_model = if external_seat.is_some() {
		None
	} else {
		pinned_ref
			.and_then(|pin| pin.bindings.get(&request.producer.participant))
			.and_then(|b| b.model.clone())
	};

	let title = format!(
		"Follow-up: {}/{}/{}",
		request.queue, request.item, request.producer.participant
	);
	let prompt = follow_up_prompt(request);
	let creation_key = format!(
		"{}{}",
		aidash_domain::topology::work_queue::follow_up::FOLLOW_UP_TASK_KEY_PREFIX,
		request.request_id
	);

	let mut management = Management {
		access,
		federation: f,
		creator_authority: Allowance::default(),
		candidate_authority: Some(Allowance::default()),
		message_limit: 0,
	};
	let original = (
		management.access.subjects.clone(),
		management.access.delegated_subject.clone(),
		management.access.context.clone(),
	);
	let delegated = management
		.task_for_follow_up(
			&subnode,
			&request.producer.agent_binding,
			&creator_meta,
			&creation_key,
			&title,
			&prompt,
			pinned_model,
			external_seat.as_ref(),
			request.task_id,
		)
		.await;
	(
		management.access.subjects,
		management.access.delegated_subject,
		management.access.context,
	) = original;
	let (task_id, _) = delegated?;

	let run_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let Some(run_id) = run_id else {
		return Ok(false);
	};
	let _ = state
		.append(
			&mut **access.tx,
			JournalChange::DeliveryFollowUp(Event::Started {
				request_id: request.request_id.clone(),
				task_id,
				run_id,
			}),
			format!("delivery-follow-up-started:{}", request.request_id),
			None,
			now,
		)
		.await?;
	let _ = root;
	Ok(true)
}

async fn deliver_private_reply_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	request: &Request,
	reply: &Reply,
	now: DateTime<Utc>,
) -> Result<bool> {
	let origin_run = match RunInput::read_run(&mut **tx, request.question.origin.run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(false),
		Err(err) => return Err(err),
	};
	let still_live = !origin_run.phase().is_terminal()
		&& origin_run.control != aidash_domain::RunControl::Cancelled;
	let authorized = still_live
		&& deliveries::locate(&state.runtime, request.question.delivery_ref).is_some_and(
			|(_, _, d)| {
				d.recipient == request.question.origin.participant
					&& d.delivered()
					&& d.lost_message.is_none()
			},
		);
	if state
		.state
		.follow_ups
		.reply(
			&request.request_id,
			&request.question.origin,
			authorized,
			now,
		)
		.is_none()
	{
		return Ok(false);
	}
	let mut text = format!(
		"Delivery follow-up reply from {} for delivery {} (request_id: {}):\n{}",
		request.producer.participant,
		request.question.delivery_ref,
		request.request_id,
		reply.answer
	);
	if !reply.additions.is_empty() {
		let ids: Vec<String> = reply
			.additions
			.iter()
			.map(|id| id.as_uuid().to_string())
			.collect();
		text.push_str(&format!("\nAmended Deliverables: {}", ids.join(", ")));
	}
	let notice = [NoticeText::unrecorded(text)];
	let key = format!(
		"{}follow-up-reply:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		request.request_id
	);
	notify_run_caused(
		store,
		tx,
		request.question.origin.run_id,
		&notice,
		key,
		state.cause(),
	)
	.await?;
	// Delivery and recipient observation are separate ADR 0240 / ADR 0274 events:
	// `reconcile` records `Event::Observed` once `origin_run.observed_input_seq`
	// advances past this RunInput's sequence.
	let _ = state
		.append(
			&mut **tx,
			JournalChange::DeliveryFollowUp(Event::Delivered {
				request_id: request.request_id.clone(),
				run_id: request.question.origin.run_id,
			}),
			format!("delivery-follow-up-delivered:{}", request.request_id),
			None,
			now,
		)
		.await?;
	Ok(true)
}

async fn notify_other_recipients_of_additions_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	request: &Request,
	additions: &BTreeSet<DeliverableId>,
) -> Result<()> {
	if additions.is_empty() {
		return Ok(());
	}
	let Some(exec) = state
		.runtime
		.queues
		.get(&request.queue)
		.and_then(|q| q.executions.get(&request.item))
	else {
		return Ok(());
	};
	let ids: Vec<String> = additions
		.iter()
		.map(|id| id.as_uuid().to_string())
		.collect();
	let ids_text = ids.join(", ");
	for (did, d) in &exec.deliveries {
		if *did == request.question.delivery_ref
			|| d.recipient == request.question.origin.participant
			|| !d.delivered()
			|| d.lost_message.is_some()
		{
			continue;
		}
		if d.producer
			.as_ref()
			.is_some_and(|p| p.deliverable_id != request.producer.deliverable_id)
		{
			continue;
		}
		let Some(run_id) = deliveries::current_run(&state.runtime, d) else {
			continue;
		};
		// Never overwrite their Delivery, never change their DeliverableId,
		// never revoke historical Accepted decisions, and never disclose the
		// requester's private clarification text (ADR 0274).
		let notice = [NoticeText::unrecorded(format!(
			"An amended Deliverable ({ids_text}) is available for {}/{} (original Deliverable {}, delivery_ref {did}). Your original delivery and historical decision remain unchanged.",
			request.queue,
			request.item,
			request.producer.deliverable_id.as_uuid()
		))];
		let key = format!(
			"{}follow-up-amendment:{}:{did}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			request.request_id
		);
		notify_run_caused(store, tx, run_id, &notice, key, state.cause()).await?;
	}
	Ok(())
}

/// Settle a completed, failed, or cancelled Delivery Follow-up Task inside
/// `work_queues::settle_in_tx_inner` (ADR 0274).
pub(super) async fn on_task_settled(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	task: &Task,
	completion: Option<&Completion>,
) -> Result<bool> {
	let Some(request) = state.state.follow_ups.find_by_task(task.id).cloned() else {
		return Ok(false);
	};
	let now = Utc::now();
	let run_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;

	if task.status != TaskStatus::Completed {
		let _ = state
			.append(
				&mut **tx,
				JournalChange::DeliveryFollowUp(Event::Closed {
					request_id: request.request_id.clone(),
					reason: Closure::Cancelled,
				}),
				format!("delivery-follow-up-closed:{}", request.request_id),
				None,
				now,
			)
			.await?;
		stop_follow_up_worker_in(&mut **tx, state, request.task_id).await?;
		persist_state_in_tx(&mut **tx, root_thread_id, state).await?;
		return Ok(true);
	}

	let Some(run_id) = run_id else {
		return Ok(true);
	};
	let origin_live = match RunInput::read_run(&mut **tx, request.question.origin.run_id).await {
		Ok(run) => {
			!run.phase().is_terminal() && run.control != aidash_domain::RunControl::Cancelled
		}
		Err(Error::NotFound(_)) => false,
		Err(err) => return Err(err),
	};
	let authorized = origin_live
		&& deliveries::locate(&state.runtime, request.question.delivery_ref).is_some_and(
			|(_, _, d)| {
				d.recipient == request.question.origin.participant
					&& d.delivered()
					&& d.lost_message.is_none()
			},
		);
	let answer = completion
		.map(|c| c.text.trim().to_owned())
		.unwrap_or_default();
	// Check whether completion is still admissible BEFORE linking any amended
	// Deliverables so a late reply after revocation, cancellation, or deadline
	// expiry leaves both the text answer and files completely undisclosed (ADR 0274).
	let preview_reply = Reply {
		answer: if answer.is_empty() {
			"amended".into()
		} else {
			answer.clone()
		},
		additions: BTreeSet::new(),
	};
	if let Err(err) =
		state
			.state
			.follow_ups
			.complete(&request.request_id, run_id, preview_reply, authorized, now)
	{
		let closure = if !origin_live {
			Some(Closure::OriginEnded)
		} else if matches!(err, CallRefusal::AuthorityRevoked) {
			Some(Closure::AuthorityRevoked)
		} else if matches!(err, CallRefusal::FollowUpDeadlineExceeded) {
			Some(Closure::Expired)
		} else {
			None
		};
		if let Some(reason) = closure {
			let _ = state
				.append(
					&mut **tx,
					JournalChange::DeliveryFollowUp(Event::Closed {
						request_id: request.request_id.clone(),
						reason,
					}),
					format!(
						"delivery-follow-up-closed:{}:{:?}",
						request.request_id, reason
					),
					None,
					now,
				)
				.await?;
			stop_follow_up_worker_in(&mut **tx, state, request.task_id).await?;
		}
		persist_state_in_tx(&mut **tx, root_thread_id, state).await?;
		return Ok(true);
	}
	let tenant = state
		.stream
		.as_ref()
		.map(|s| s.tenant.clone())
		.unwrap_or_default();
	let defect = format!(
		"Delivery follow-up amendment for {}/{} ({})",
		request.queue, request.item, request.request_id
	);
	let additions = if !tenant.is_empty() {
		lineage::outputs::record_follow_up_additions_in(
			tx,
			&tenant,
			task,
			run_id,
			request.producer.deliverable_id,
			&defect,
		)
		.await?
	} else {
		BTreeSet::new()
	};
	let reply = Reply {
		answer,
		additions: additions.clone(),
	};
	if let Ok(completed) =
		state
			.state
			.follow_ups
			.complete(&request.request_id, run_id, reply.clone(), authorized, now)
	{
		let _ = state
			.append(
				&mut **tx,
				JournalChange::DeliveryFollowUp(completed),
				format!("delivery-follow-up-completed:{}", request.request_id),
				None,
				now,
			)
			.await?;
		if deliver_private_reply_in(store, tx, state, &request, &reply, now).await? {
			notify_other_recipients_of_additions_in(store, tx, state, &request, &additions).await?;
		}
	}
	persist_state_in_tx(&mut **tx, root_thread_id, state).await?;
	Ok(true)
}

/// Periodic Card Writer reconciliation for Delivery Follow-ups:
/// expires overdue requests, closes requests whose origin ended or lost authority,
/// wakes pending admitted follow-ups, and delivers completed replies under live authority.
pub(super) async fn reconcile(
	access: &mut Access,
	f: &Federation,
	root_thread_id: Uuid,
	state: &mut Saved,
	now: DateTime<Utc>,
) -> Result<bool> {
	if state.state.follow_ups.is_empty() {
		return Ok(false);
	}
	let mut changed = false;

	// 1. Expire overdue requests and notify waiting requesters / Conductor.
	let expired: Vec<Event> = state.state.follow_ups.expired(now).collect();
	for event in expired {
		let request_id = match &event {
			Event::Closed { request_id, .. } => request_id.clone(),
			_ => continue,
		};
		let req = state.state.follow_ups.get(&request_id).cloned();
		let _ = state
			.append(
				&mut **access.tx,
				JournalChange::DeliveryFollowUp(event),
				format!("delivery-follow-up-expired:{request_id}"),
				None,
				now,
			)
			.await?;
		changed = true;
		if let Some(req) = req {
			stop_follow_up_worker_in(&mut **access.tx, state, req.task_id).await?;
			let notice = [NoticeText::unrecorded(format!(
				"Delivery follow-up {request_id} for delivery {} expired at {}.",
				req.question.delivery_ref, req.deadline
			))];
			let key = format!(
				"{}follow-up-expired:{request_id}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX
			);
			let _ = notify_run_caused(
				&f.store,
				access.tx.native_mut(),
				req.question.origin.run_id,
				&notice,
				key.clone(),
				state.cause(),
			)
			.await;
			if let Some(conductor) = state.runtime.conductor {
				let _ = notify_run_caused(
					&f.store,
					access.tx.native_mut(),
					conductor,
					&notice,
					format!("{key}:conductor"),
					state.cause(),
				)
				.await;
			}
		}
	}

	// 2. Close open requests whose origin Run ended or whose recipient authority was revoked.
	let open_list: Vec<Request> = state.state.follow_ups.open_requests().cloned().collect();
	for req in open_list {
		let origin_run =
			match RunInput::read_run(&mut **access.tx, req.question.origin.run_id).await {
				Ok(run) => Some(run),
				Err(Error::NotFound(_)) => None,
				Err(err) => return Err(err),
			};
		let closure = match origin_run {
			None => Some(Closure::OriginEnded),
			Some(ref run)
				if run.phase().is_terminal()
					|| run.control == aidash_domain::RunControl::Cancelled =>
			{
				Some(Closure::OriginEnded)
			}
			Some(ref run) => {
				if !caller_authorized_for_delivery(
					access,
					state,
					run,
					&req.question.origin.participant,
					req.question.delivery_ref,
				)
				.await?
				{
					Some(Closure::AuthorityRevoked)
				} else {
					None
				}
			}
		};
		if let Some(reason) = closure {
			let _ = state
				.append(
					&mut **access.tx,
					JournalChange::DeliveryFollowUp(Event::Closed {
						request_id: req.request_id.clone(),
						reason,
					}),
					format!("delivery-follow-up-closed:{}:{:?}", req.request_id, reason),
					None,
					now,
				)
				.await?;
			stop_follow_up_worker_in(&mut **access.tx, state, req.task_id).await?;
			changed = true;
		}
	}

	// 3. Drain any admitted follow-ups whose Task has not started yet.
	let pending_wakes: Vec<Request> = state.state.follow_ups.pending_wakes(now).cloned().collect();
	for req in pending_wakes {
		if spawn_follow_up_task_in(access, f, root_thread_id, state, &req, now).await? {
			changed = true;
		}
	}

	// 4. Deliver any completed private replies that have not yet reached the requester.
	let pending_replies: Vec<(Request, Reply)> = state
		.state
		.follow_ups
		.pending_deliveries(now)
		.map(|(req, reply)| (req.clone(), reply.clone()))
		.collect();
	for (req, reply) in pending_replies {
		if deliver_private_reply_in(&f.store, access.tx.native_mut(), state, &req, &reply, now)
			.await?
		{
			notify_other_recipients_of_additions_in(
				&f.store,
				access.tx.native_mut(),
				state,
				&req,
				&reply.additions,
			)
			.await?;
			changed = true;
		}
	}

	// 5. Record `Event::Observed` strictly after the recipient Run actually
	// consumes the delivered reply RunInput (ADR 0240 / ADR 0274).
	let pending_obs: Vec<Request> = state
		.state
		.follow_ups
		.pending_observations(now)
		.cloned()
		.collect();
	for req in pending_obs {
		let key = format!(
			"{}follow-up-reply:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			req.request_id
		);
		let Some(seq) =
			RunInput::sequence(&mut **access.tx, req.question.origin.run_id, &key).await?
		else {
			continue;
		};
		let Ok(origin_run) = RunInput::read_run(&mut **access.tx, req.question.origin.run_id).await
		else {
			continue;
		};
		if origin_run.observed_input_seq >= seq {
			let _ = state
				.append(
					&mut **access.tx,
					JournalChange::DeliveryFollowUp(Event::Observed {
						request_id: req.request_id.clone(),
						run_id: req.question.origin.run_id,
					}),
					format!("delivery-follow-up-observed:{}", req.request_id),
					None,
					now,
				)
				.await?;
			changed = true;
		}
	}

	Ok(changed)
}
