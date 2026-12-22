//! Participant intake of Conductor Requests (ADR 0240 §1, §2).
//!
//! A team member's or Work Queue item Participant's `topology_request`,
//! `conductor_ask` and Task Plan proposal take one path: the Subnode Journal
//! records the route under the sender's seat (and item attempt), then the
//! Card Writer admits the request in the same transaction and wakes the
//! Conductor. Nothing notifies the Conductor around these two writers.
use super::*;
use crate::apps::workspaces::models::{Message, NewMessage, Publisher};
use aidash_domain::{
	conductor_request::{ItemScope, JournalLink, OpenRequest},
	topology::{journal::Route, work_queue::execution::ItemSource},
	wait::{TeamActionOutcome, ToolOutcome},
};

/// The Work Queue item attempt an item Participant writes under.
pub(crate) struct ItemSeat {
	pub(crate) scope: ItemScope,
	pub(crate) source: ItemSource,
}

/// One Participant request call, after the caller authorized the seat.
pub(crate) struct Intake<'a> {
	pub(crate) run: &'a Run,
	/// The Card: the Root Task Plan's Thread, or the team's own for a
	/// Task-Plan-less team.
	pub(crate) card: Uuid,
	/// The Task Plan's Thread, when the team runs under one.
	pub(crate) plan_root: Option<Uuid>,
	pub(crate) who: &'a str,
	pub(crate) item: Option<ItemSeat>,
	pub(crate) op: &'a str,
	pub(crate) input: &'a Value,
	/// The Run-scoped call key; it determines the request ID.
	pub(crate) key: &'a str,
}

/// Why a request call is refused before the Card runs the contract.
pub(crate) const INACTIVE: &str = "Conductor Requests are not active on this Card: its Conductor does not answer with request_reply, so conductor_ask and Topology Requests from inside a Work Queue item are unavailable.";

fn text<'a>(input: &'a Value, field: &str) -> Result<&'a str> {
	input
		.get(field)
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|text| !text.is_empty())
		.ok_or_else(|| Error::Invalid(format!("{field} must be a non-empty string.")))
}

/// Route and admit one Participant request. Returns the tool result; the
/// caller saves the receipt and persists the team.
pub(crate) async fn participant_request(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	call: Intake<'_>,
) -> Result<Value> {
	let Intake {
		run,
		card,
		plan_root,
		who,
		item,
		op,
		input,
		key,
	} = call;
	let kind = match op {
		"conductor_ask" => ConductorRequestKind::ConductorQuestion,
		"topology_request" => ConductorRequestKind::TopologyRequest,
		_ => return Err(Error::Forbidden),
	};
	let change = (kind == ConductorRequestKind::TopologyRequest)
		.then(|| input.get("task_plan").filter(|change| !change.is_null()))
		.flatten();
	if change.is_some() && item.is_some() {
		// Only a holder of Task Plan proposal authority proposes (ADR 0240 §1).
		return Err(Error::Refused(
			"A Work Queue item Participant cannot propose a Task Plan. Send a topology_request with the reason instead.".into(),
		));
	}
	let text = text(
		input,
		match kind {
			ConductorRequestKind::ConductorQuestion => "question",
			ConductorRequestKind::TopologyRequest => "reason",
		},
	)?;
	let subnode = state.subnode.ok_or(Error::Forbidden)?.0;
	// Lock the Card's head before reading the Conductor or its ending state
	// (ADR 0240 §6, invariants 1 & 4). The caller already locked the Card
	// before any Subnode head.
	let mut ledger = lock(&mut **access.tx, card)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed.".into()))?;
	let Some(conductor) = contract(&f.store, &mut **access.tx, card).await? else {
		// Before activation only a team member's legacy Topology Request
		// exists, and it never reaches this intake (ADR 0240 §8).
		return Err(Error::Refused(INACTIVE.into()));
	};
	refuse_if_ending(&mut **access.tx, &conductor).await?;
	let id = ConductorRequestId::mint(card, key);
	let held = state.state.send_holds.contains_key(who);
	let mut proposal = None;
	let mut review = None;
	if let Some(change) = change {
		let plan_root = plan_root.ok_or(Error::Forbidden)?;
		let proposed = Uuid::new_v5(&run.id, format!("plan-proposal:{key}").as_bytes());
		if !held {
			let sender = run.executor_subject(f.config.deployment.as_str());
			let reviewer = state.runtime.conductor.ok_or(Error::Forbidden)?;
			let result = super::super::plan::propose(
				access,
				plan_root,
				proposed,
				&sender,
				reviewer,
				change.clone(),
				text,
				Some(id),
				super::super::plan::ProposalConflict::Refuse,
			)
			.await?;
			if result["status"] != "reviewing" {
				// Invalid, or another Proposal is under review: refused at once.
				return Ok(result);
			}
			review = Some(result);
		}
		proposal = Some((plan_root, proposed));
	}
	let request_key = format!("team-request:{key}");
	let message = Message::keyed_id(run.thread_id, &request_key);
	let scope = item.as_ref().map(|seat| seat.scope.clone());
	let route = match (kind, proposal) {
		(_, Some((_, proposed))) => Route::PlanProposed {
			from: who.into(),
			proposal: proposed,
			reason: text.into(),
			request_id: Some(id),
		},
		(ConductorRequestKind::TopologyRequest, None) => Route::TopologyRequested {
			from: who.into(),
			message,
			reason: text.into(),
			request_id: Some(id),
			item: scope,
		},
		(ConductorRequestKind::ConductorQuestion, None) => Route::ConductorAsked {
			from: who.into(),
			request_id: id,
			text: text.into(),
			item: scope,
		},
	};
	// The route's own notice to the Conductor is not delivered: the Card
	// Writer's wake below is the Conductor's only wake for the request.
	let (event, _) = state
		.append_with_policy(
			&mut **access.tx,
			JournalChange::Routed(route),
			key.to_owned(),
			Some(run.task_id),
			chrono::Utc::now(),
			AdmissionPolicy {
				keyed_asks: f.store.keyed_asks_enabled(),
				conductor_requests: true,
			},
		)
		.await?;
	if let JournalChange::Refused(reason) = &event.change {
		if let (Some((plan_root, proposed)), Some(_)) = (proposal, &review) {
			super::super::plan::withdraw_for_request(&mut **access.tx, plan_root, proposed).await?;
		}
		return Ok(super::super::teams::send_refusal(reason));
	}
	let topology_message = kind == ConductorRequestKind::TopologyRequest && proposal.is_none();
	if topology_message {
		let audience = aidash_domain::provenance::Audience::Thread(run.thread_id);
		let sender = run.executor_subject(f.config.deployment.as_str());
		let published = Message::publish_message(
			&mut **access.tx,
			NewMessage {
				thread: run.thread_id,
				sender: &sender,
				content: text,
				key: Some(&request_key),
				publisher: Publisher::Run(run.id),
				cause: state.cause(),
			},
			audience,
		)
		.await?;
		f.store
			.record_output_in_to(
				&mut access.tx,
				Some(run.id),
				run.thread_id,
				"message",
				published.id,
				audience,
			)
			.await?;
	}
	super::super::teams::notify_send_hold(access, f, state, &event).await?;
	let origin = match item {
		None => RequestOrigin::TeamMember {
			subnode,
			participant: who.into(),
			task: run.task_id,
			run: run.id,
		},
		Some(seat) => RequestOrigin::WorkQueueParticipant {
			subnode,
			queue: seat.scope.queue,
			item_id: seat.scope.item,
			attempt: seat.scope.attempt,
			source: seat.source,
			participant: who.into(),
			task: run.task_id,
			run: run.id,
		},
	};
	decide(
		&f.store,
		&mut **access.tx,
		&mut ledger,
		LedgerCommand::Open(OpenRequest {
			admission_key: key.into(),
			kind,
			origin,
			proposal: proposal.map(|(_, proposed)| proposed),
			text: text.into(),
			journal: Some(JournalLink {
				subnode,
				sequence: event.sequence,
			}),
		}),
		Some(HeldTeam {
			subnode,
			team: state,
		}),
	)
	.await?;
	if topology_message {
		f.store
			.event(
				&mut access.tx,
				Some(run.thread_id),
				"topology.requested",
				json!({
					"message_id": message,
					"request_id": id.to_string(),
					"summary": format!("Request from {who}"),
					"reason": text,
					"run_id": run.id,
				}),
			)
			.await?;
	}
	let mut output = review.unwrap_or_else(|| json!({"status": "requested"}));
	output["request_id"] = json!(id.to_string());
	ToolOutcome::TeamAction(TeamActionOutcome::ConductorRequestOpened { request: id })
		.write_receipt(&mut output);
	Ok(output)
}
