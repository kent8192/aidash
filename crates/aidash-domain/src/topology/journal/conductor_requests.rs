//! Conductor Request references (ADR 0240 §1). The Card ledger owns each
//! request's lifecycle; a Subnode Journal keeps a rebuildable reference to the
//! requests it routed so `finished()`, Run ends and item settlement read
//! them without the ledger. References are scoped to this Subnode, and to one
//! item attempt for an item-internal sender, so another Subnode's request
//! never holds this one open.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConductorRequestRef {
	pub kind: ConductorRequestKind,
	pub participant: String,
	/// The seat's current Task. A person participant has none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub item: Option<ItemScope>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proposal: Option<Uuid>,
	/// The Journal event that routed the request.
	pub sequence: u64,
	pub stage: RequestStage,
}

impl ConductorRequestRef {
	fn awaited(&self) -> bool {
		self.stage.is_outstanding()
	}
}

/// Admission gate of the two-phase rollout (ADR 0240 §8). Before activation
/// the old shapes are written; afterwards every Topology Request and
/// Proposal must carry the request the host admitted. Replay never calls it.
pub(super) fn admit(change: &mut Change, policy: AdmissionPolicy) -> Result<(), Refusal> {
	let inactive =
		|| Refusal::Invalid("Conductor Requests are not active for this Subnode yet".into());
	let unadmitted = || Refusal::Invalid("Admit the Conductor Request before routing it".into());
	match change {
		Change::Routed(Route::TopologyRequested {
			request_id, item, ..
		}) => {
			if policy.conductor_requests {
				if request_id.is_none() {
					return Err(unadmitted());
				}
			} else {
				if item.is_some() {
					return Err(inactive());
				}
				*request_id = None;
			}
		}
		Change::Routed(Route::PlanProposed { request_id, .. }) => {
			if policy.conductor_requests {
				if request_id.is_none() {
					return Err(unadmitted());
				}
			} else {
				*request_id = None;
			}
		}
		Change::Routed(Route::ConductorAsked { .. })
		| Change::ConductorRequestStaged { .. }
		| Change::ItemMigrated { .. }
			if !policy.conductor_requests =>
		{
			return Err(inactive());
		}
		_ => {}
	}
	Ok(())
}

/// Seats of one item attempt with an outstanding request, as `(name, Task)`.
pub(super) fn item_seats_awaiting(
	requests: &BTreeMap<ConductorRequestId, ConductorRequestRef>,
	queue: &str,
	item: &str,
	attempt: u32,
) -> BTreeSet<(String, Uuid)> {
	requests
		.values()
		.filter(|r| {
			r.awaited()
				&& r.item
					.as_ref()
					.is_some_and(|s| s.queue == queue && s.item == item && s.attempt == attempt)
		})
		.filter_map(|r| Some((r.participant.clone(), r.task?)))
		.collect()
}

impl State {
	/// A decision or its delivery is still owed for a request this Subnode routed.
	pub fn has_outstanding_conductor_requests(&self) -> bool {
		self.conductor_requests
			.values()
			.any(ConductorRequestRef::awaited)
	}

	/// Whether a Participant inside this item (any attempt) still waits on a request.
	pub fn item_awaits_conductor(&self, queue: &str, item: &str) -> bool {
		self.conductor_requests.values().any(|r| {
			r.awaited()
				&& r.item
					.as_ref()
					.is_some_and(|s| s.queue == queue && s.item == item)
		})
	}

	/// Whether one seat of an item attempt still waits on a request it sent.
	pub fn item_seat_awaits_conductor(
		&self,
		queue: &str,
		item: &str,
		attempt: u32,
		participant: &str,
	) -> bool {
		item_seats_awaiting(&self.conductor_requests, queue, item, attempt)
			.iter()
			.any(|(seat, _)| seat == participant)
	}

	/// References whose stage differs from `before`: newly routed requests,
	/// and requests closed because their origin ended. The Card Writer
	/// mirrors each into the Card ledger in the same transaction.
	pub fn conductor_request_changes(
		&self,
		before: &State,
	) -> Vec<(ConductorRequestId, Option<RequestStage>, RequestStage)> {
		self.conductor_requests
			.iter()
			.filter_map(|(id, r)| {
				let prior = before.conductor_requests.get(id).map(|p| p.stage.clone());
				(prior.as_ref() != Some(&r.stage)).then(|| (*id, prior, r.stage.clone()))
			})
			.collect()
	}

	pub(super) fn member_awaits_conductor(&self, participant: &str) -> bool {
		self.conductor_requests
			.values()
			.any(|r| r.awaited() && r.item.is_none() && r.participant == participant)
	}

	/// Members with an outstanding request, as `(name, Task)`.
	pub(super) fn members_awaiting_conductor(&self) -> BTreeSet<(String, Uuid)> {
		self.conductor_requests
			.values()
			.filter(|r| r.awaited() && r.item.is_none())
			.filter_map(|r| Some((r.participant.clone(), r.task?)))
			.collect()
	}

	/// Record the request a route admitted. Legacy routes without an ID open nothing.
	pub(super) fn open_conductor_request(&mut self, event: &Event) -> Result<(), Refusal> {
		let (id, kind, from, item, proposal) = match &event.change {
			Change::Routed(Route::TopologyRequested {
				request_id: Some(id),
				from,
				item,
				..
			}) => (
				*id,
				ConductorRequestKind::TopologyRequest,
				from,
				item.clone(),
				None,
			),
			Change::Routed(Route::PlanProposed {
				request_id: Some(id),
				from,
				proposal,
				..
			}) => (
				*id,
				ConductorRequestKind::TopologyRequest,
				from,
				None,
				Some(*proposal),
			),
			Change::Routed(Route::ConductorAsked {
				request_id,
				from,
				item,
				..
			}) => (
				*request_id,
				ConductorRequestKind::ConductorQuestion,
				from,
				item.clone(),
				None,
			),
			_ => return Ok(()),
		};
		if self.conductor_requests.contains_key(&id) {
			return Err(Refusal::Invalid(
				"This Conductor Request was already routed".into(),
			));
		}
		self.conductor_requests.insert(
			id,
			ConductorRequestRef {
				kind,
				participant: from.clone(),
				task: event.sender_task,
				item,
				proposal,
				sequence: event.sequence,
				stage: RequestStage::Open,
			},
		);
		Ok(())
	}

	/// Mirror the Card ledger's stage. A closed request never changes and a
	/// decided one never reopens.
	pub(super) fn stage_conductor_request(
		&mut self,
		id: ConductorRequestId,
		stage: &RequestStage,
	) -> Result<(), Refusal> {
		let reference = self
			.conductor_requests
			.get_mut(&id)
			.ok_or(Refusal::UnknownConductorRequest)?;
		if !reference.stage.may_become(stage) {
			return Err(Refusal::Ended);
		}
		reference.stage = stage.clone();
		self.refresh_waiting_for_reply();
		Ok(())
	}

	/// `MemberRestarted`: the same seat continues the same work under `task`.
	pub(super) fn reassign_conductor_requests(
		&mut self,
		participant: &str,
		previous: Uuid,
		task: Uuid,
	) {
		for reference in self.conductor_requests.values_mut() {
			if reference.item.is_none()
				&& reference.participant == participant
				&& reference.task == Some(previous)
			{
				reference.task = Some(task);
			}
		}
	}

	/// `ItemParticipantBound`: the same seat of the same item attempt
	/// continues under `task`, so its requests follow it (ADR 0209).
	pub(super) fn reassign_item_conductor_requests(
		requests: &mut BTreeMap<ConductorRequestId, ConductorRequestRef>,
		scope: &ItemScope,
		participant: &str,
		previous: Uuid,
		task: Uuid,
	) {
		for reference in requests.values_mut() {
			if reference.stage != RequestStage::Closed
				&& reference.item.as_ref() == Some(scope)
				&& reference.participant == participant
				&& reference.task == Some(previous)
			{
				reference.task = Some(task);
			}
		}
	}

	/// Close every reference whose origin seat no longer exists: a stopped or
	/// ended member, an ended item seat, a finished or retried item attempt,
	/// or a stopped Subnode for a person participant. It runs after every
	/// accepted transition, so no stop, cancellation or settlement path can
	/// leave a request open for an origin that is gone.
	pub(super) fn close_ended_conductor_requests(&mut self) {
		let ended: Vec<ConductorRequestId> = self
			.conductor_requests
			.iter()
			.filter(|(_, r)| r.stage != RequestStage::Closed && !self.origin_live(r))
			.map(|(id, _)| *id)
			.collect();
		if ended.is_empty() {
			return;
		}
		for id in ended {
			if let Some(reference) = self.conductor_requests.get_mut(&id) {
				reference.stage = RequestStage::Closed;
			}
		}
		self.refresh_waiting_for_reply();
	}

	fn origin_live(&self, reference: &ConductorRequestRef) -> bool {
		// A Subnode stop ends every origin in it, including a member whose
		// own stop is still deferred behind a busy Run.
		if self.stopped.is_some() {
			return false;
		}
		let Some(scope) = &reference.item else {
			return match reference.task {
				Some(task) => self
					.members
					.get(&reference.participant)
					.is_some_and(|m| !m.stopped && m.task == task),
				None => self.topology.as_ref().is_some_and(|applied| {
					applied
						.document
						.participants
						.iter()
						.any(|p| p.id() == reference.participant)
				}),
			};
		};
		let Some(task) = reference.task else {
			return false;
		};
		let Some(queue) = self.queues.get(&scope.queue) else {
			return false;
		};
		let Some(row) = queue.state.items.get(&scope.item) else {
			return false;
		};
		if row.status.is_terminal() || row.attempts != scope.attempt {
			return false;
		}
		if row.entry == reference.participant && row.child_task_id == Some(task) {
			return row.status == QueueItemStatus::Running
				&& queue.item_task_live(&scope.item, scope.attempt, task);
		}
		match queue
			.attempts
			.get(&scope.item)
			.and_then(|attempts| attempts.get(&scope.attempt))
			.and_then(|attempt| attempt.participants.get(&reference.participant))
		{
			Some(seat) => seat.task == task && !seat.ended && !seat.status.is_terminal(),
			None => queue
				.executions
				.get(&scope.item)
				.and_then(|exec| exec.participants.get(&reference.participant))
				.is_some_and(|seat| seat.task == task && !seat.status.is_terminal()),
		}
	}

	/// A seat whose Run ended waiting stops waiting once no Ask and no
	/// Conductor Request of its own is outstanding.
	fn refresh_waiting_for_reply(&mut self) {
		let members = self.members_awaiting_conductor();
		for (id, member) in &mut self.members {
			if member.waiting_for_reply
				&& self.work.waiting_for(id).is_empty()
				&& !members.contains(&(id.clone(), member.task))
			{
				member.waiting_for_reply = false;
			}
		}
		for (name, queue) in &mut self.queues {
			for (item, attempts) in &mut queue.attempts {
				let asks = queue
					.executions
					.get(item)
					.map(|exec| exec.open_requests.as_slice())
					.unwrap_or_default();
				for (number, attempt) in attempts.iter_mut() {
					let seats = item_seats_awaiting(&self.conductor_requests, name, item, *number);
					for (seat, part) in &mut attempt.participants {
						let asking = asks
							.iter()
							.any(|ask| ask.asker == *seat && ask.asker_task == part.task);
						if part.waiting_for_reply
							&& !asking && !seats.contains(&(seat.clone(), part.task))
						{
							part.waiting_for_reply = false;
						}
					}
				}
			}
		}
	}
}
