//! Participant intake of Conductor Requests (ADR 0240 §1, §2).
//!
//! A team member's or Work Queue item Participant's `topology_request`,
//! `conductor_ask` and Task Plan proposal take one path: the Subnode Journal
//! records the route under the sender's seat (and item attempt), then the
//! Card Writer admits the request in the same transaction and wakes the
//! Conductor. Nothing notifies the Conductor around these two writers.
use super::*;
use crate::apps::workspaces::models::{Message, NewMessage, Publisher};
use aidash_domain::agent_result::{NoticeText, TeamNotice};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::request::RequestRefusal;
use aidash_domain::{
	conductor_request::{ConductorRequestKind, ItemScope, JournalLink, OpenRequest},
	topology::{journal::Route, work_queue::execution::ItemSource},
	wait::{TeamActionOutcome, ToolOutcome},
};

/// The Work Queue item attempt an item Participant writes under.
pub(crate) struct ItemSeat {
	pub(crate) scope: ItemScope,
	pub(crate) source: ItemSource,
	/// The Item Task: what the item's Participants write is visible to this
	/// item only (ADR 0209).
	pub(crate) item_task: Uuid,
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
pub(crate) const INACTIVE: &str = "Conductor Requests are not active on this Card: its Conductor does not answer with request_reply, so conductor_ask is unavailable. Send a topology_request with the reason instead.";

fn text<'a>(input: &'a Value, field: &str) -> Result<&'a str> {
	input
		.get(field)
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|text| !text.is_empty())
		.ok_or_else(|| {
			Error::ToolRefused(
				CallRefusal::FieldEmpty {
					words: field.to_string(),
				}
				.refused(),
			)
		})
}

/// Who may read the recorded text of a request: the requester's own item, or
/// its team's Thread.
fn request_audience(thread: Uuid, item: Option<&ItemSeat>) -> aidash_domain::provenance::Audience {
	use aidash_domain::provenance::Audience;
	match item {
		Some(seat) => Audience::Item(seat.item_task),
		None => Audience::Thread(thread),
	}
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
		_ => {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CapabilityUnapproved,
			));
		}
	};
	if kind == ConductorRequestKind::TopologyRequest
		&& let Some(seat) = &item
		&& contract(&f.store, &mut **access.tx, card).await?.is_none()
	{
		return relay_item_request(
			access,
			f,
			state,
			run,
			who,
			seat,
			text(input, "reason")?,
			key,
		)
		.await;
	}
	let change = (kind == ConductorRequestKind::TopologyRequest)
		.then(|| input.get("task_plan").filter(|change| !change.is_null()))
		.flatten();
	if change.is_some() && item.is_some() {
		// Only a holder of Task Plan proposal authority proposes (ADR 0240 §1).
		return Err(Error::ToolRefused(
			RequestRefusal::ItemParticipantCannotPropose.refused(),
		));
	}
	let text = text(
		input,
		match kind {
			ConductorRequestKind::ConductorQuestion => "question",
			ConductorRequestKind::TopologyRequest => "reason",
		},
	)?;
	let subnode = state
		.subnode
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
		))?
		.0;
	// Lock the Card's head before reading the Conductor or its ending state
	// (ADR 0240 §6, invariants 1 & 4). The caller already locked the Card
	// before any Subnode head.
	let mut ledger = lock(&mut **access.tx, card)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed.".into()))?;
	let Some(conductor) = contract(&f.store, &mut **access.tx, card).await? else {
		// Before activation only the plain Topology Request exists: an
		// item's was relayed above, a member's never reaches this intake
		// (ADR 0240 §8).
		return Err(Error::ToolRefused(
			RequestRefusal::CardInactive {
				words: INACTIVE.into(),
			}
			.refused(),
		));
	};
	refuse_if_ending(&mut **access.tx, &conductor).await?;
	let id = ConductorRequestId::mint(card, key);
	let held = state
		.state
		.send_held(who, item.as_ref().map(|seat| &seat.scope));
	let mut proposal = None;
	let mut review = None;
	if let Some(change) = change {
		let plan_root = plan_root.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
		))?;
		let proposed = Uuid::new_v5(&run.id, format!("plan-proposal:{key}").as_bytes());
		if !held {
			let sender = run.executor_subject(f.config.deployment.as_str());
			let reviewer = state.runtime.conductor.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
			))?;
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
				conductor_requests: true,
				image_hold_recovery: false,
				journal_outer_edges: false,
			},
		)
		.await?;
	if let JournalChange::Refused(reason) = &event.change {
		if let (Some((plan_root, proposed)), Some(_)) = (proposal, &review) {
			super::super::plan::withdraw_for_request(&mut **access.tx, plan_root, proposed).await?;
		}
		return Ok(super::super::teams::send_refusal(reason));
	}
	let from_item = item.is_some();
	let topology_message = kind == ConductorRequestKind::TopologyRequest && proposal.is_none();
	// The requester's Subnode Thread records what it asked; the Conductor's
	// own wake is separate. Text from inside a Work Queue item stays with
	// that item: other items share the Thread but not the audience.
	if proposal.is_none() {
		let audience = request_audience(run.thread_id, item.as_ref());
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
		None,
		Some(HeldTeam {
			subnode,
			team: state,
		}),
	)
	.await?;
	if topology_message {
		let mut data = json!({
			"message_id": message,
			"request_id": id.to_string(),
			"summary": format!("Request from {who}"),
			"run_id": run.id,
		});
		// Every Run of the Subnode Thread can read the event, so it carries no
		// text from inside an item.
		if !from_item {
			data["reason"] = json!(text);
		}
		f.store
			.event(
				&mut access.tx,
				Some(run.thread_id),
				"topology.requested",
				data,
			)
			.await?;
	}
	let mut output = review.unwrap_or_else(|| json!({"status": "requested"}));
	output["request_id"] = json!(id.to_string());
	ToolOutcome::TeamAction(TeamActionOutcome::ConductorRequestOpened { request: id })
		.write_receipt(&mut output);
	Ok(output)
}

/// An item Participant's Topology Request on a Card without the request
/// contract (a pinned older binding, or the capability is off). Nobody could
/// answer a Conductor Request there, so the item keeps the plain message it
/// always had: the Conductor reads it as the Run's own, and nothing stays open
/// (ADR 0240 §8).
#[allow(clippy::too_many_arguments)]
async fn relay_item_request(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	run: &Run,
	who: &str,
	seat: &ItemSeat,
	reason: &str,
	key: &str,
) -> Result<Value> {
	if let Some(conductor) = state.runtime.conductor {
		super::super::work_queues::relay_run_text(
			&f.store,
			access.tx.native_mut(),
			conductor,
			&[
				TeamNotice::TopologyRequested {
					message: key.to_owned(),
					from: who.to_owned(),
					item: Some(seat.scope.clone()),
				}
				.into(),
				NoticeText::agent(reason.to_owned()),
			],
			format!(
				"{}wq-topo-req:{key}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX
			),
			run.id,
			state.cause(),
		)
		.await?;
	}
	let mut output = json!({"status": "requested"});
	ToolOutcome::TeamAction(TeamActionOutcome::TopologyRequested).write_receipt(&mut output);
	Ok(output)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::provenance::Audience;

	fn seat(item: &str, item_task: Uuid) -> ItemSeat {
		ItemSeat {
			scope: ItemScope {
				queue: "pages".into(),
				item: item.into(),
				attempt: 1,
			},
			source: ItemSource {
				task: Uuid::from_u128(0x7a),
				run: Uuid::from_u128(0x9a),
				attempt: 1,
			},
			item_task,
		}
	}

	#[test]
	fn an_item_request_is_readable_inside_its_own_item_only() {
		let thread = Uuid::from_u128(0x51);
		let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
		assert_eq!(
			request_audience(thread, Some(&seat("page-1", first))),
			Audience::Item(first)
		);
		assert_ne!(
			request_audience(thread, Some(&seat("page-1", first))),
			request_audience(thread, Some(&seat("page-2", second)))
		);
		assert_eq!(request_audience(thread, None), Audience::Thread(thread));
	}
}
