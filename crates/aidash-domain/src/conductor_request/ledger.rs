use super::{
	ConductorRequest, ConductorRequestId, ConductorRequestKind, ConductorWake, DeliveryState,
	ItemScope, JournalLink, RecipientSeat, RequestLifecycle, RequestOrigin, RequestRecipient,
	RequestResolutionOutcome, TerminalClosure, origin::MigratedAttempt,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Where the Card's Conductor can take a wake right now.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorSeat {
	/// No Conductor Run is bound.
	Absent,
	/// This Run accepts new inputs, whether it is working or waiting.
	Accepting { run: Uuid },
	/// This Run is live but cannot take a new input now (for example while it
	/// settles). Inputs already in its inbox stay there.
	Busy { run: Uuid },
	/// The Conductor is being replaced.
	HandingOver { previous: Option<Uuid> },
}

impl ConductorSeat {
	fn accepting(&self) -> Option<Uuid> {
		match self {
			Self::Accepting { run } => Some(*run),
			_ => None,
		}
	}

	/// Whether an input already delivered to `run` still reaches the Conductor.
	fn holds(&self, run: Uuid) -> bool {
		matches!(self, Self::Accepting { run: current } | Self::Busy { run: current } if *current == run)
	}
}

/// What the Card Writer must commit in the same transaction as the ledger
/// change (ADR 0218, ADR 0240 §2). None of them is optional.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorRequestEffect {
	/// Insert an active wake RunInput for the Conductor Run.
	WakeConductor {
		request: ConductorRequestId,
		run: Uuid,
		input: Uuid,
	},
	/// Keep a durable pending wake: the host wakes the next Conductor Run.
	RecordPendingConductorWake { request: ConductorRequestId },
	/// Insert an active wake RunInput carrying the resolution to the
	/// authorized Run. Never a passive team-context notice.
	DeliverResolution {
		request: ConductorRequestId,
		task: Uuid,
		run: Uuid,
		input: Uuid,
	},
	/// Keep a durable `PendingDelivery` record. It is also the Participant's
	/// wait resolver until the reply is delivered.
	RecordPendingDelivery { request: ConductorRequestId },
	/// Record a formal end of delivery. A person's outcome is published to
	/// the parent Thread. `notify` names a live Run waiting on the request,
	/// which receives an active wake RunInput telling it the request closed.
	CloseTerminally {
		request: ConductorRequestId,
		closure: TerminalClosure,
		notify: Option<NotifyRun>,
	},
	/// The linked Proposal leaves review with its request, so ADR 0177's
	/// single review slot is never left in `Reviewing`.
	WithdrawProposal {
		request: ConductorRequestId,
		proposal: Uuid,
	},
}

/// A live Run told that its request closed, through the request's resolution input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NotifyRun {
	pub task: Uuid,
	pub run: Uuid,
	pub input: Uuid,
}

/// Host admission of a new request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenRequest {
	/// The host command key; it determines the request ID.
	pub admission_key: String,
	pub kind: ConductorRequestKind,
	pub origin: RequestOrigin,
	pub proposal: Option<Uuid>,
	pub text: String,
	/// Required for Participant origins: the opening Subnode Journal event.
	pub journal: Option<JournalLink>,
}

/// `request_reply` without a structural change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
	/// Answer a Conductor Question.
	Answer(String),
	/// Decline a Topology Request, with the reason.
	Decline(String),
}

/// The coupled Proposal transitions; only these close a Proposal-linked request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalTransition {
	/// `task_plan_apply(proposal=...)` applied the stored content.
	Adopt {
		change: String,
	},
	/// `task_plan_reject(proposal, reason)`; the reason must not be empty.
	Reject {
		reason: String,
	},
	Withdraw {
		reason: String,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerCommand {
	Open(OpenRequest),
	/// The Conductor Run was bound, became busy, or is being handed over.
	ConductorSeatChanged(ConductorSeat),
	Reply {
		request: ConductorRequestId,
		reply: Reply,
	},
	/// `resolves: [...]` of `topology_apply` / `task_plan_apply`. Validated as
	/// a whole and applied all-or-nothing. `operation` identifies the command,
	/// so only its exact repetition counts as a retry; `change` is what the
	/// requesters read and may repeat.
	ResolveByChange {
		operation: String,
		resolves: Vec<ConductorRequestId>,
		change: String,
	},
	Proposal {
		proposal: Uuid,
		transition: ProposalTransition,
	},
	/// ADR 0213 `migrate_item`: every request of the item attempt moves to the
	/// successor attempt at once, so no request of the item is continued while
	/// another is migrated. Commit it before the Journal replaces the attempt:
	/// the Journal then closes the attempt's references as ended origins, and
	/// an `OriginEnded` for requests already transferred changes nothing.
	MigrateItem {
		subnode: Uuid,
		item: ItemScope,
		successor_attempt: u32,
		migration: String,
	},
	/// The request's Task or Card was cancelled.
	Cancel {
		request: ConductorRequestId,
		reason: String,
	},
	/// The host retries a `PendingDelivery` (for example from the sweep).
	DeliverPending {
		request: ConductorRequestId,
	},
	/// The recipient Run read the resolution input.
	ReplyObserved {
		request: ConductorRequestId,
		run: Uuid,
		input: Uuid,
	},
	/// The seat's Run ended. A reply it had not read is owed again.
	/// `generation` is the one in which the seat was seen held by `run`.
	RecipientRunEnded {
		seat: RecipientSeat,
		task: Uuid,
		run: Uuid,
		generation: u64,
	},
	/// The same seat continues in a new Run (`RunBound`), or its Task was
	/// restarted for the same work (`MemberRestarted`). Only a successor of
	/// the current authorized Task and holder qualifies: `previous_generation`
	/// is the one the ledger held, vacant or not, so a delayed or replayed
	/// succession never hands the seat back to a replaced Run.
	RecipientSucceeded {
		seat: RecipientSeat,
		previous_task: Uuid,
		previous_generation: u64,
		task: Uuid,
		run: Uuid,
	},
	/// The seat's Task ended (stop, item end, or departure).
	OriginEnded {
		seat: RecipientSeat,
		task: Uuid,
		reason: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerRefusal {
	#[error("an admission needs a nonempty command key")]
	EmptyAdmissionKey,
	#[error("Conductor Request {0} is not on this Card")]
	UnknownRequest(ConductorRequestId),
	#[error("Conductor Request {0} is named more than once")]
	Duplicate(ConductorRequestId),
	#[error("Conductor Request {0} is already resolved")]
	AlreadyResolved(ConductorRequestId),
	#[error(
		"Conductor Request {0} belongs to a Proposal; adopt, reject or withdraw the Proposal instead"
	)]
	ProposalLinked(ConductorRequestId),
	#[error("no Conductor Request belongs to Proposal {0}")]
	UnknownProposal(Uuid),
	#[error("name at least one Conductor Request to resolve")]
	EmptyResolves,
	#[error("admission {0} was retried with different content")]
	Conflict(ConductorRequestId),
	#[error("operation {0} already resolved another set of Conductor Requests")]
	OperationConflict(String),
	#[error("the reply of Conductor Request {0} was not delivered to that Run")]
	NotDelivered(ConductorRequestId),
	#[error("the seat of {participant} already moved on from that Run")]
	StaleSuccession { participant: String },
	#[error("{0}")]
	Invalid(String),
}

/// The Card-wide Conductor Request ledger. The Card Writer is its only
/// writer; every change goes through [`ConductorRequestLedger::decide`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConductorRequestLedger {
	card: Uuid,
	conductor: ConductorSeat,
	#[serde(default)]
	requests: BTreeMap<ConductorRequestId, ConductorRequest>,
	/// Item attempts a Migration replaced.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	migrated: BTreeSet<MigratedAttempt>,
	/// The requests each applied change resolved, by its operation. A retry is
	/// the same operation with exactly the same set.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	changes: BTreeMap<String, BTreeSet<ConductorRequestId>>,
}

/// An input a ledger change says it committed for a Run: the proof of a
/// delivery (ADR 0240 §2). The persistence adapter checks each one before it
/// stores the ledger, so a decision whose reply was never written cannot be
/// committed and then replayed as done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaimedInput {
	/// The Conductor's wake for an open request.
	ConductorWake { run: Uuid, input: Uuid },
	/// The decided reply for the recipient's Run.
	Reply { run: Uuid, input: Uuid },
}

impl ConductorRequestLedger {
	pub fn new(card: Uuid, conductor: ConductorSeat) -> Self {
		Self {
			card,
			conductor,
			requests: BTreeMap::new(),
			migrated: BTreeSet::new(),
			changes: BTreeMap::new(),
		}
	}

	pub fn card(&self) -> Uuid {
		self.card
	}

	pub fn conductor(&self) -> &ConductorSeat {
		&self.conductor
	}

	pub fn request(&self, id: ConductorRequestId) -> Option<&ConductorRequest> {
		self.requests.get(&id)
	}

	pub fn requests(&self) -> impl Iterator<Item = &ConductorRequest> {
		self.requests.values()
	}

	/// Undecided requests across the whole Card (a request from Task A may be
	/// resolved by a change to Task B).
	pub fn open_requests(&self) -> impl Iterator<Item = &ConductorRequest> {
		self.requests.values().filter(|request| request.is_open())
	}

	/// The inputs this ledger claims and `before` did not: each must be in the
	/// inbox of its Run when the ledger is stored.
	pub fn claimed_inputs_since(&self, before: Option<&Self>) -> BTreeSet<ClaimedInput> {
		fn claims(ledger: &ConductorRequestLedger) -> BTreeSet<ClaimedInput> {
			ledger
				.requests
				.values()
				.flat_map(|request| {
					let wake = match &request.conductor_wake {
						ConductorWake::Delivered { run, input } if request.is_open() => {
							Some(ClaimedInput::ConductorWake {
								run: *run,
								input: *input,
							})
						}
						_ => None,
					};
					let reply = match request.delivery() {
						Some(DeliveryState::Delivered { run, input, .. }) => {
							Some(ClaimedInput::Reply {
								run: *run,
								input: *input,
							})
						}
						_ => None,
					};
					wake.into_iter().chain(reply)
				})
				.collect()
		}
		let mut new = claims(self);
		if let Some(before) = before {
			let known = claims(before);
			new.retain(|claim| !known.contains(claim));
		}
		new
	}

	/// The attempt that replaced `item` of `subnode`, if a Migration moved it.
	pub fn successor_of(&self, subnode: Uuid, item: &ItemScope) -> Option<u32> {
		self.migrated
			.iter()
			.find(|moved| moved.subnode == subnode && moved.item == *item)
			.map(|moved| moved.successor_attempt)
	}

	/// Requests of one item attempt that a Migration must settle or carry:
	/// undecided ones, and decided ones whose reply nobody read yet.
	pub fn unsettled_in_item<'a>(
		&'a self,
		subnode: Uuid,
		item: &'a ItemScope,
	) -> impl Iterator<Item = &'a ConductorRequest> {
		self.requests.values().filter(move |request| {
			request.stage().is_outstanding()
				&& request
					.origin
					.seat()
					.is_some_and(|seat| seat.subnode == subnode && seat.item.as_ref() == Some(item))
		})
	}

	/// The Conductor may enter a responsibility-abandoning wait only with no
	/// undecided request on the Card. A delivery still in transit is the
	/// host's responsibility and does not block it.
	pub fn conductor_may_wait(&self) -> Result<(), Vec<ConductorRequestId>> {
		let open: Vec<_> = self.open_requests().map(ConductorRequest::id).collect();
		if open.is_empty() { Ok(()) } else { Err(open) }
	}

	/// Decide `command` without changing `self`. On success the returned
	/// ledger and every returned effect must be committed together.
	pub fn decide(
		&self,
		command: LedgerCommand,
	) -> Result<(Self, Vec<ConductorRequestEffect>), LedgerRefusal> {
		let mut next = self.clone();
		let mut effects = Vec::new();
		match command {
			LedgerCommand::Open(open) => next.open(open, &mut effects)?,
			LedgerCommand::ConductorSeatChanged(seat) => next.seat_changed(seat, &mut effects),
			LedgerCommand::Reply { request, reply } => {
				let entry = next.get(request)?;
				if entry.proposal.is_some() {
					return Err(LedgerRefusal::ProposalLinked(request));
				}
				let outcome = match (reply, entry.kind) {
					(Reply::Answer(message), ConductorRequestKind::ConductorQuestion) => {
						RequestResolutionOutcome::Answered {
							message: nonempty(message, "Write the answer")?,
						}
					}
					(Reply::Decline(reason), ConductorRequestKind::TopologyRequest) => {
						RequestResolutionOutcome::Declined {
							reason: nonempty(reason, "Say why the Topology Request is declined")?,
						}
					}
					(Reply::Answer(_), ConductorRequestKind::TopologyRequest) => {
						return Err(LedgerRefusal::Invalid(
							"Decline a Topology Request with a reason, or resolve it with a change"
								.into(),
						));
					}
					(Reply::Decline(_), ConductorRequestKind::ConductorQuestion) => {
						return Err(LedgerRefusal::Invalid(
							"Answer a Conductor Question, or resolve it with a change".into(),
						));
					}
				};
				next.resolve_or_replay(request, outcome, &mut effects)?;
			}
			LedgerCommand::ResolveByChange {
				operation,
				resolves,
				change,
			} => next.resolve_by_change(operation, resolves, change, &mut effects)?,
			LedgerCommand::Proposal {
				proposal,
				transition,
			} => {
				let request = next
					.requests
					.values()
					.find(|request| request.proposal == Some(proposal))
					.map(ConductorRequest::id)
					.ok_or(LedgerRefusal::UnknownProposal(proposal))?;
				let outcome = match transition {
					ProposalTransition::Adopt { change } => {
						RequestResolutionOutcome::ResolvedByChange {
							change: nonempty(change, "Name the adopted change")?,
						}
					}
					ProposalTransition::Reject { reason } => RequestResolutionOutcome::Declined {
						reason: nonempty(reason, "Say why the Proposal is rejected")?,
					},
					ProposalTransition::Withdraw { reason } => {
						RequestResolutionOutcome::Cancelled {
							reason: nonempty(reason, "Say why the Proposal is withdrawn")?,
						}
					}
				};
				next.resolve_or_replay(request, outcome, &mut effects)?;
			}
			LedgerCommand::MigrateItem {
				subnode,
				item,
				successor_attempt,
				migration,
			} => next.migrate_item(subnode, item, successor_attempt, migration, &mut effects)?,
			LedgerCommand::Cancel { request, reason } => {
				if next.get(request)?.proposal.is_some() {
					return Err(LedgerRefusal::ProposalLinked(request));
				}
				let reason = nonempty(reason, "Say why the request is cancelled")?;
				next.resolve_or_replay(
					request,
					RequestResolutionOutcome::Cancelled { reason },
					&mut effects,
				)?;
			}
			LedgerCommand::DeliverPending { request } => {
				let entry = next.get_mut(request)?;
				match &entry.lifecycle {
					RequestLifecycle::Open => {
						return Err(LedgerRefusal::Invalid(format!(
							"Conductor Request {request} is not decided yet"
						)));
					}
					RequestLifecycle::Resolved {
						delivery: DeliveryState::PendingDelivery,
						..
					} => deliver(entry, &mut effects),
					RequestLifecycle::Resolved { .. } => {}
				}
			}
			LedgerCommand::ReplyObserved {
				request,
				run,
				input,
			} => {
				let entry = next.get_mut(request)?;
				match &mut entry.lifecycle {
					RequestLifecycle::Resolved {
						delivery:
							DeliveryState::Delivered {
								run: delivered,
								input: sent,
								observed,
								..
							},
						..
					} if *delivered == run && *sent == input => *observed = true,
					_ => return Err(LedgerRefusal::NotDelivered(request)),
				}
			}
			LedgerCommand::RecipientRunEnded {
				seat,
				task,
				run,
				generation,
			} => {
				for entry in next.requests.values_mut() {
					let RequestRecipient::Participant {
						seat: current,
						task: authorized,
						holder,
					} = &mut entry.recipient
					else {
						continue;
					};
					if *current != seat
						|| *authorized != task
						|| holder.live() != Some(run)
						|| holder.generation != generation
					{
						continue;
					}
					holder.vacate();
					if let RequestLifecycle::Resolved { delivery, .. } = &mut entry.lifecycle
						&& matches!(delivery, DeliveryState::Delivered { run: sent, observed: false, .. } if *sent == run)
					{
						*delivery = DeliveryState::PendingDelivery;
						effects.push(ConductorRequestEffect::RecordPendingDelivery {
							request: entry.id,
						});
					}
				}
			}
			LedgerCommand::RecipientSucceeded {
				seat,
				previous_task,
				previous_generation,
				task,
				run,
			} => {
				// Every request of the seat either already follows this Run or
				// must still be in the generation the Run succeeds.
				let (mut follows, mut moved_on) = (false, false);
				for entry in next.requests.values_mut() {
					let RequestRecipient::Participant {
						seat: current,
						task: authorized,
						holder,
					} = &mut entry.recipient
					else {
						continue;
					};
					if *current != seat {
						continue;
					}
					if *authorized == task && holder.live() == Some(run) {
						follows = true;
						continue;
					}
					if *authorized != previous_task {
						continue;
					}
					if holder.generation != previous_generation {
						moved_on = true;
						continue;
					}
					follows = true;
					*authorized = task;
					holder.succeed(run);
					let redeliver = match &entry.lifecycle {
						RequestLifecycle::Resolved { delivery, .. } => match delivery {
							DeliveryState::PendingDelivery => true,
							DeliveryState::Delivered {
								run: sent,
								observed,
								..
							} => !observed && *sent != run,
							DeliveryState::TerminalClosure(_) => false,
						},
						RequestLifecycle::Open => false,
					};
					if redeliver {
						deliver(entry, &mut effects);
					}
				}
				if moved_on && !follows {
					return Err(LedgerRefusal::StaleSuccession {
						participant: seat.participant,
					});
				}
			}
			LedgerCommand::OriginEnded { seat, task, reason } => {
				let reason = nonempty(reason, "Say why the origin ended")?;
				for entry in next.requests.values_mut() {
					if !entry.recipient.held_by(&seat, task) {
						continue;
					}
					match &entry.lifecycle {
						RequestLifecycle::Open => {
							if let Some(proposal) = entry.proposal {
								effects.push(ConductorRequestEffect::WithdrawProposal {
									request: entry.id,
									proposal,
								});
							}
							let outcome = RequestResolutionOutcome::OriginEnded {
								reason: reason.clone(),
							};
							settle(entry, outcome, &mut effects);
						}
						RequestLifecycle::Resolved { delivery, outcome } => {
							let undelivered = matches!(
								delivery,
								DeliveryState::PendingDelivery
									| DeliveryState::Delivered {
										observed: false,
										..
									}
							);
							if undelivered {
								entry.lifecycle = RequestLifecycle::Resolved {
									outcome: outcome.clone(),
									delivery: DeliveryState::TerminalClosure(
										TerminalClosure::OriginEnded,
									),
								};
								effects.push(ConductorRequestEffect::CloseTerminally {
									request: entry.id,
									closure: TerminalClosure::OriginEnded,
									notify: None,
								});
							}
						}
					}
				}
			}
		}
		Ok((next, effects))
	}

	/// [`Self::decide`] on behalf of the Run `by`, which becomes the decider of
	/// every request the command resolves.
	pub fn decide_as(
		&self,
		command: LedgerCommand,
		by: Option<Uuid>,
	) -> Result<(Self, Vec<ConductorRequestEffect>), LedgerRefusal> {
		let (mut next, effects) = self.decide(command)?;
		for (id, request) in &mut next.requests {
			let was_open = self.requests.get(id).is_none_or(ConductorRequest::is_open);
			if was_open && !request.is_open() {
				request.decided_by = by;
			}
		}
		Ok((next, effects))
	}

	/// Apply `command` in place and return its effects. On refusal nothing changes.
	pub fn apply(
		&mut self,
		command: LedgerCommand,
	) -> Result<Vec<ConductorRequestEffect>, LedgerRefusal> {
		let (next, effects) = self.decide(command)?;
		*self = next;
		Ok(effects)
	}

	fn get(&self, id: ConductorRequestId) -> Result<&ConductorRequest, LedgerRefusal> {
		self.requests
			.get(&id)
			.ok_or(LedgerRefusal::UnknownRequest(id))
	}

	fn get_mut(&mut self, id: ConductorRequestId) -> Result<&mut ConductorRequest, LedgerRefusal> {
		self.requests
			.get_mut(&id)
			.ok_or(LedgerRefusal::UnknownRequest(id))
	}

	fn open(
		&mut self,
		open: OpenRequest,
		effects: &mut Vec<ConductorRequestEffect>,
	) -> Result<(), LedgerRefusal> {
		if open.admission_key.trim().is_empty() {
			return Err(LedgerRefusal::EmptyAdmissionKey);
		}
		let id = ConductorRequestId::mint(self.card, &open.admission_key);
		let text = nonempty(open.text, "Say what the request asks for")?;
		if let Some(existing) = self.requests.get(&id) {
			// An idempotent retry of the same admission: nothing reopens, nothing is woken twice.
			return if existing.kind == open.kind
				&& existing.origin == open.origin
				&& existing.proposal == open.proposal
				&& existing.text == text
				&& existing.journal == open.journal
			{
				Ok(())
			} else {
				Err(LedgerRefusal::Conflict(id))
			};
		}
		open.origin.check().map_err(LedgerRefusal::Invalid)?;
		match (&open.origin, open.kind) {
			(RequestOrigin::Person { .. }, ConductorRequestKind::ConductorQuestion) => {
				return Err(LedgerRefusal::Invalid(
					"Only a Participant asks a Conductor Question".into(),
				));
			}
			(RequestOrigin::Person { .. }, _) if open.journal.is_some() => {
				return Err(LedgerRefusal::Invalid(
					"A person's request has no Subnode Journal event".into(),
				));
			}
			(RequestOrigin::TeamMember { subnode, .. }, _)
			| (RequestOrigin::WorkQueueParticipant { subnode, .. }, _) => {
				if open
					.journal
					.as_ref()
					.is_none_or(|link| link.subnode != *subnode)
				{
					return Err(LedgerRefusal::Invalid(
						"Link a Participant's request to its Subnode Journal event".into(),
					));
				}
			}
			_ => {}
		}
		if open.kind == ConductorRequestKind::ConductorQuestion && open.proposal.is_some() {
			return Err(LedgerRefusal::Invalid(
				"A Conductor Question has no Proposal".into(),
			));
		}
		if let Some(proposal) = open.proposal
			&& self
				.requests
				.values()
				.any(|request| request.proposal == Some(proposal))
		{
			return Err(LedgerRefusal::Invalid(format!(
				"Proposal {proposal} already has a Conductor Request"
			)));
		}
		// A migrated attempt stays replaced: none of its Participants can open
		// another request in it.
		if let Some(seat) = open.origin.seat()
			&& let Some(item) = &seat.item
			&& self.successor_of(seat.subnode, item).is_some()
		{
			return Err(LedgerRefusal::Invalid(
				"This item attempt was migrated to its successor".into(),
			));
		}
		let conductor_wake = match self.conductor.accepting() {
			Some(run) => {
				let input = id.conductor_wake_input(run);
				effects.push(ConductorRequestEffect::WakeConductor {
					request: id,
					run,
					input,
				});
				ConductorWake::Delivered { run, input }
			}
			None => {
				effects.push(ConductorRequestEffect::RecordPendingConductorWake { request: id });
				ConductorWake::Pending
			}
		};
		let generation = self.seat_generation(&open.origin);
		self.requests.insert(
			id,
			ConductorRequest {
				id,
				admission_key: open.admission_key,
				kind: open.kind,
				recipient: open.origin.initial_recipient(generation),
				origin: open.origin,
				proposal: open.proposal,
				text,
				journal: open.journal,
				conductor_wake,
				lifecycle: RequestLifecycle::Open,
				decided_by: None,
			},
		);
		Ok(())
	}

	/// The generation of the seat that `origin` holds now. All requests of one
	/// seat share it, so one command moves them together.
	fn seat_generation(&self, origin: &RequestOrigin) -> u64 {
		let Some(seat) = origin.seat() else { return 0 };
		let (RequestOrigin::TeamMember { task, run, .. }
		| RequestOrigin::WorkQueueParticipant { task, run, .. }) = origin
		else {
			return 0;
		};
		self.requests
			.values()
			.filter_map(|request| match &request.recipient {
				RequestRecipient::Participant {
					seat: current,
					task: authorized,
					holder,
				} if *current == seat => {
					let same = *authorized == *task && holder.live() == Some(*run);
					Some(holder.generation + u64::from(!same))
				}
				_ => None,
			})
			.max()
			.unwrap_or(0)
	}

	/// Every undecided request keeps a wake in the current Conductor's inbox or
	/// a durable pending wake, across busy periods and handovers.
	fn seat_changed(&mut self, seat: ConductorSeat, effects: &mut Vec<ConductorRequestEffect>) {
		if self.conductor == seat {
			return;
		}
		for request in self.requests.values_mut().filter(|r| r.is_open()) {
			match (seat.accepting(), &request.conductor_wake) {
				(Some(run), ConductorWake::Delivered { run: woken, .. }) if *woken == run => {}
				(Some(run), _) => {
					let input = request.id.conductor_wake_input(run);
					effects.push(ConductorRequestEffect::WakeConductor {
						request: request.id,
						run,
						input,
					});
					request.conductor_wake = ConductorWake::Delivered { run, input };
				}
				(None, ConductorWake::Delivered { run, .. }) if seat.holds(*run) => {}
				(None, ConductorWake::Delivered { .. }) => {
					effects.push(ConductorRequestEffect::RecordPendingConductorWake {
						request: request.id,
					});
					request.conductor_wake = ConductorWake::Pending;
				}
				(None, ConductorWake::Pending) => {}
			}
		}
		self.conductor = seat;
	}

	fn resolve_by_change(
		&mut self,
		operation: String,
		resolves: Vec<ConductorRequestId>,
		change: String,
		effects: &mut Vec<ConductorRequestEffect>,
	) -> Result<(), LedgerRefusal> {
		if resolves.is_empty() {
			return Err(LedgerRefusal::EmptyResolves);
		}
		let operation = nonempty(operation, "Identify the operation that applies the change")?;
		let change = nonempty(change, "Name the change that resolves the requests")?;
		let mut named = BTreeSet::new();
		for id in &resolves {
			if !named.insert(*id) {
				return Err(LedgerRefusal::Duplicate(*id));
			}
			if self.get(*id)?.proposal.is_some() {
				return Err(LedgerRefusal::ProposalLinked(*id));
			}
		}
		// A retry after a lost commit response repeats the operation with
		// exactly the batch it resolved, and changes nothing. Another batch
		// under the same operation is not a retry of it.
		if let Some(resolved) = self.changes.get(&operation) {
			return if *resolved == named {
				Ok(())
			} else {
				Err(LedgerRefusal::OperationConflict(operation))
			};
		}
		let outcome = RequestResolutionOutcome::ResolvedByChange { change };
		if let Some(id) = resolves.iter().find(|id| !self.requests[*id].is_open()) {
			return Err(LedgerRefusal::AlreadyResolved(*id));
		}
		for id in resolves {
			let entry = self.requests.get_mut(&id).expect("validated above");
			settle(entry, outcome.clone(), effects);
		}
		self.changes.insert(operation, named);
		Ok(())
	}

	fn migrate_item(
		&mut self,
		subnode: Uuid,
		item: ItemScope,
		successor_attempt: u32,
		migration: String,
		effects: &mut Vec<ConductorRequestEffect>,
	) -> Result<(), LedgerRefusal> {
		if successor_attempt <= item.attempt {
			return Err(LedgerRefusal::Invalid(
				"A Migration moves the item to a later attempt".into(),
			));
		}
		let migration = nonempty(migration, "Name the Migration")?;
		let moved = MigratedAttempt {
			subnode,
			item: item.clone(),
			successor_attempt,
			migration: migration.clone(),
		};
		if self.migrated.contains(&moved) {
			// An exact retry of the same Migration.
			return Ok(());
		}
		if let Some(attempt) = self.successor_of(subnode, &item) {
			return Err(LedgerRefusal::Invalid(format!(
				"Attempt {} of this item already moved to attempt {attempt}",
				item.attempt
			)));
		}
		self.migrated.insert(moved);
		let successor = ItemScope {
			attempt: successor_attempt,
			..item.clone()
		};
		let outcome = RequestResolutionOutcome::MigratedToSuccessor {
			successor: successor.clone(),
			migration,
		};
		for entry in self.requests.values_mut() {
			let in_item = entry.origin.subnode() == Some(subnode)
				&& entry
					.origin
					.seat()
					.is_some_and(|seat| seat.item.as_ref() == Some(&item));
			if !in_item {
				continue;
			}
			match &entry.lifecycle {
				RequestLifecycle::Open => {
					if let Some(proposal) = entry.proposal {
						effects.push(ConductorRequestEffect::WithdrawProposal {
							request: entry.id,
							proposal,
						});
					}
					settle(entry, outcome.clone(), effects);
				}
				RequestLifecycle::Resolved {
					outcome: decided,
					delivery:
						DeliveryState::PendingDelivery
						| DeliveryState::Delivered {
							observed: false, ..
						},
				} => {
					let closure = TerminalClosure::Transferred {
						successor: successor.clone(),
					};
					entry.lifecycle = RequestLifecycle::Resolved {
						outcome: decided.clone(),
						delivery: DeliveryState::TerminalClosure(closure.clone()),
					};
					effects.push(ConductorRequestEffect::CloseTerminally {
						request: entry.id,
						closure,
						notify: None,
					});
				}
				RequestLifecycle::Resolved { .. } => {}
			}
		}
		Ok(())
	}

	/// Resolve one request, or accept an exact replay of the same resolution.
	fn resolve_or_replay(
		&mut self,
		id: ConductorRequestId,
		outcome: RequestResolutionOutcome,
		effects: &mut Vec<ConductorRequestEffect>,
	) -> Result<(), LedgerRefusal> {
		let entry = self.get_mut(id)?;
		match entry.outcome() {
			None => {
				settle(entry, outcome, effects);
				Ok(())
			}
			Some(decided) if *decided == outcome => Ok(()),
			Some(_) => Err(LedgerRefusal::AlreadyResolved(id)),
		}
	}
}

fn nonempty(text: String, message: &str) -> Result<String, LedgerRefusal> {
	if text.trim().is_empty() {
		Err(LedgerRefusal::Invalid(message.into()))
	} else {
		Ok(text)
	}
}

/// Record `outcome` on an open request together with exactly one delivery
/// commitment: an active delivery, durable `PendingDelivery`, or a formal
/// terminal closure.
fn settle(
	entry: &mut ConductorRequest,
	outcome: RequestResolutionOutcome,
	effects: &mut Vec<ConductorRequestEffect>,
) {
	debug_assert!(entry.is_open());
	let closure = match (&outcome, &entry.recipient) {
		(RequestResolutionOutcome::MigratedToSuccessor { successor, .. }, _) => Some((
			TerminalClosure::Transferred {
				successor: successor.clone(),
			},
			false,
		)),
		(RequestResolutionOutcome::OriginEnded { .. }, _) => {
			Some((TerminalClosure::OriginEnded, false))
		}
		(_, RequestRecipient::ParentThread { message }) => {
			Some((TerminalClosure::PersonOrigin { message: *message }, false))
		}
		(RequestResolutionOutcome::Cancelled { .. }, _) => Some((TerminalClosure::Cancelled, true)),
		_ => None,
	};
	match closure {
		Some((closure, wake_live_run)) => {
			let notify = entry
				.recipient
				.run()
				.filter(|_| wake_live_run)
				.map(|(task, run)| NotifyRun {
					task,
					run,
					input: entry.id.resolution_input(run),
				});
			effects.push(ConductorRequestEffect::CloseTerminally {
				request: entry.id,
				closure: closure.clone(),
				notify,
			});
			entry.lifecycle = RequestLifecycle::Resolved {
				outcome,
				delivery: DeliveryState::TerminalClosure(closure),
			};
		}
		None => {
			entry.lifecycle = RequestLifecycle::Resolved {
				outcome,
				delivery: DeliveryState::PendingDelivery,
			};
			deliver(entry, effects);
			if entry.delivery() == Some(&DeliveryState::PendingDelivery) {
				effects.push(ConductorRequestEffect::RecordPendingDelivery { request: entry.id });
			}
		}
	}
}

/// Deliver a decided reply to the recipient's live Run, if it has one.
fn deliver(entry: &mut ConductorRequest, effects: &mut Vec<ConductorRequestEffect>) {
	let Some((task, run)) = entry.recipient.run() else {
		return;
	};
	let RequestLifecycle::Resolved { delivery, .. } = &mut entry.lifecycle else {
		return;
	};
	let input = entry.id.resolution_input(run);
	*delivery = DeliveryState::Delivered {
		task,
		run,
		input,
		observed: false,
	};
	effects.push(ConductorRequestEffect::DeliverResolution {
		request: entry.id,
		task,
		run,
		input,
	});
}
