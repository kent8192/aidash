use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SendHold {
	pub id: u64,
	pub participant: String,
	/// The item attempt of an item-internal sender. The same name in another
	/// item or attempt is another sender (ADR 0209, ADR 0240 §5).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub item: Option<ItemScope>,
	pub reason: HoldReason,
}

/// Who a send is counted under: a team member by its name, an item-internal
/// Participant by its item attempt as well. A Participant ID never starts
/// with `[`, so the two forms cannot meet.
fn sender_key(participant: &str, item: Option<&ItemScope>) -> String {
	match item {
		None => participant.to_owned(),
		Some(scope) => {
			serde_json::json!([scope.queue, scope.item, scope.attempt, participant]).to_string()
		}
	}
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum HoldReason {
	IdenticalSends {
		recipient: String,
		kind: String,
		count: u8,
	},
	BudgetBurn {
		spend: u64,
		median_low: u64,
		median_high: u64,
		spending_participants: usize,
	},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiftBy {
	Person { subject: String },
	Agent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SendCount {
	recipient: String,
	kind: String,
	content: String,
	count: u8,
}

impl std::fmt::Display for HoldReason {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			HoldReason::IdenticalSends {
				recipient,
				kind,
				count,
			} => {
				write!(formatter, "{count} identical {kind} sends to {recipient}")
			}
			HoldReason::BudgetBurn {
				spend,
				median_low,
				median_high,
				spending_participants,
			} => {
				let twice_median = u128::from(*median_low) + u128::from(*median_high);
				let median = twice_median / 2;
				let fraction = if twice_median.is_multiple_of(2) {
					""
				} else {
					".5"
				};
				write!(
					formatter,
					"{spend} nanocredits spent, above five times the median of {median}{fraction} across {spending_participants} Participants"
				)
			}
		}
	}
}

impl SendHold {
	pub(super) fn key(&self) -> String {
		sender_key(&self.participant, self.item.as_ref())
	}

	pub fn notice(&self) -> Notice {
		Notice {
			recipient: None,
			messages: vec![TeamNotice::SendHold(self.clone()).into()],
			pieces: Vec::new(),
		}
	}
}

/// The item attempt an item-internal send was made under.
fn send_scope(change: &Change) -> Option<&ItemScope> {
	match change {
		Change::Routed(
			Route::TopologyRequested { item, .. } | Route::ConductorAsked { item, .. },
		) => item.as_ref(),
		_ => None,
	}
}

/// The message identity excludes generated IDs and decoration added by delivery.
fn send(change: &Change) -> Option<(&str, &'static str, &str, Option<String>)> {
	Some(match change {
		Change::Routed(Route::Asked { from, text, .. }) => (from, "ask", text, None),
		Change::Routed(Route::Passed { from, text, .. }) => (from, "pass", text, None),
		Change::Routed(Route::Answered { from, text, .. }) => (from, "answer", text, None),
		Change::Routed(Route::NoteRead {
			participant,
			result: Some(text),
		}) => (participant, "answer", text, Some("Conductor".into())),
		Change::Routed(Route::PersonNote {
			from: Some(from),
			thread,
			text,
			..
		}) => (from, "note", text, Some(format!("Thread {thread}"))),
		Change::Routed(Route::Note {
			from, thread, text, ..
		}) => (from, "note", text, Some(format!("Thread {thread}"))),
		Change::Routed(Route::Progress { from, text, .. }) => {
			(from, "progress", text, Some("Conductor".into()))
		}
		Change::Routed(Route::PlanProposed { from, reason, .. }) => {
			(from, "plan_proposal", reason, None)
		}
		Change::Routed(Route::TopologyRequested { from, reason, .. }) => {
			(from, "topology_request", reason, None)
		}
		Change::Routed(Route::ConductorAsked { from, text, .. }) => {
			(from, "conductor_question", text, None)
		}
		Change::NodeQuestionAnswered {
			from,
			question,
			text,
		} => (from, "node_answer", text, Some(question.to_string())),
		_ => return None,
	})
}

pub(super) type TransitionOutcome = (Vec<Notice>, Vec<SendHold>, Vec<Effect>);

impl State {
	/// Whether a Send Hold blocks the next send of `participant`, or of its
	/// seat in the item attempt `item`. Identical sends are counted per
	/// sender; spending is recorded per name, so that hold covers every seat.
	pub fn send_held(&self, participant: &str, item: Option<&ItemScope>) -> bool {
		self.send_holds.contains_key(&sender_key(participant, item))
			|| (item.is_some()
				&& self
					.send_holds
					.get(participant)
					.is_some_and(|hold| matches!(hold.reason, HoldReason::BudgetBurn { .. })))
	}

	pub(super) fn clear_send_history(&mut self, participant: &str) {
		self.send_holds.remove(participant);
		self.send_counts.remove(participant);
		self.spend.remove(participant);
		self.lifted.remove(participant);
	}

	pub(super) fn apply_transition(&mut self, event: &Event) -> Result<TransitionOutcome, Refusal> {
		self.authorize_sender(event)?;
		if matches!(
			event.change,
			Change::EvidenceGatesRetired
				| Change::DeliveryFollowUp(_)
				| Change::AcceptanceWaitStarted { .. }
				| Change::AcceptanceWaitSpent { .. }
				| Change::WorkMigrated { .. }
				| Change::MemberRestarted { .. }
				| Change::NodeMigration(_)
				| Change::ConductorRequestStaged { .. }
				| Change::ItemMigrated { .. }
		) && event.sender_task.is_some()
		{
			return Err(Refusal::StaleHolder);
		}
		if matches!(event.change, Change::SendHoldLifted { .. }) && event.sender_task.is_some() {
			return Err(Refusal::PersonRequired);
		}
		let send = send(&event.change);
		let from = match &event.change {
			Change::Reenqueued { waiter, .. } | Change::Enqueued { waiter, .. } => {
				waiter.as_deref()
			}
			Change::QueuePassRecorded { queue, item, .. } => {
				Some(self.queue_item(queue, item)?.entry.as_str())
			}
			_ => send.as_ref().map(|(participant, ..)| *participant),
		};
		let scope = send_scope(&event.change);
		if from.is_some_and(|id| self.send_held(id, scope)) {
			return Err(Refusal::SendHeld);
		}
		let (notices, effects) = self.transition(&event.change, event.at)?;
		// A held send was refused above, so it never opens a request.
		self.open_conductor_request(event)?;
		self.close_ended_conductor_requests();
		self.follow_ups.reconcile(
			event.at,
			self.stopped.is_some() || self.parent_cancelled,
			|origin| match &event.change {
				Change::RunEnded { run, .. } => *run == origin.run_id,
				Change::MemberTaskEnded { task, .. } | Change::ItemTaskEnded { task, .. } => {
					*task == origin.task_id
				}
				Change::MemberRestarted { previous, .. } => *previous == origin.task_id,
				_ => false,
			},
		);
		// A queued pass reaches its recipients only after a successful verdict.
		// Compare the submitted text, excluding the generated manifest.
		let delivered = if let Change::QueueDelivered { queue, item, .. } = &event.change {
			let row = self.queue_item(queue, item)?;
			row.pass
				.as_ref()
				.filter(|_| row.status == QueueItemStatus::Completed)
				.map(|pass| (row.entry.clone(), pass.content.clone()))
		} else {
			None
		};
		let send = delivered
			.as_ref()
			.map(|(entry, text)| (entry.as_str(), "pass", text.as_str(), None))
			.or(send);
		let reasons = if let Some((participant, kind, text, target)) = send {
			let recipients = if notices.is_empty() {
				target.into_iter().collect()
			} else {
				notices
					.iter()
					.map(|notice| {
						notice
							.recipient
							.clone()
							.unwrap_or_else(|| "Conductor".into())
					})
					.collect()
			};
			self.count_send(
				sender_key(participant, scope),
				kind,
				text.trim(),
				recipients,
			)
			.map(|reason| (participant.to_owned(), scope.cloned(), reason))
			.into_iter()
			.collect()
		} else if let Change::CostRecorded {
			participant,
			nanocredits,
		} = &event.change
		{
			self.record_spend(participant, *nanocredits)?
				.into_iter()
				.map(|(participant, reason)| (participant, None, reason))
				.collect()
		} else {
			Vec::new()
		};
		let mut holds = Vec::with_capacity(reasons.len());
		let mut id = self.last_hold;
		for (participant, item, reason) in reasons {
			id = id
				.checked_add(1)
				.ok_or_else(|| Refusal::Invalid("Send Hold identifiers exhausted".into()))?
				.max(event.sequence);
			holds.push(SendHold {
				id,
				participant,
				item,
				reason,
			});
		}
		Ok((notices, holds, effects))
	}

	fn count_send(
		&mut self,
		sender: String,
		kind: &str,
		content: &str,
		recipients: BTreeSet<String>,
	) -> Option<HoldReason> {
		let counts = self.send_counts.entry(sender).or_default();
		let mut reason = None;
		for recipient in recipients {
			if let Some(send) = counts.iter_mut().find(|send| {
				send.kind == kind && send.recipient == recipient && send.content == content
			}) {
				send.count = send.count.saturating_add(1).min(3);
				if send.count == 3 && reason.is_none() {
					reason = Some(HoldReason::IdenticalSends {
						recipient,
						kind: kind.into(),
						count: 3,
					});
				}
			} else {
				counts.push(SendCount {
					recipient,
					kind: kind.into(),
					content: content.into(),
					count: 1,
				});
			}
		}
		reason
	}

	fn record_spend(
		&mut self,
		participant: &str,
		nanocredits: u64,
	) -> Result<Vec<(String, HoldReason)>, Refusal> {
		if !self
			.document()?
			.participants
			.iter()
			.any(|member| member.id() == participant)
		{
			return Err(Refusal::UnknownParticipant);
		}
		let total = self.spend.entry(participant.into()).or_default();
		*total = total.checked_add(nanocredits).ok_or_else(|| {
			Refusal::Invalid("Participant spend exceeds the Journal range".into())
		})?;
		if nanocredits > 0 {
			self.lifted.remove(participant);
		}
		let n = self.spend.len();
		if n < 3 {
			return Ok(Vec::new());
		}
		let mut ordered = self.spend.values().copied().collect::<Vec<_>>();
		ordered.sort_unstable();
		let median_low = ordered[(n - 1) / 2];
		let median_high = ordered[n / 2];
		let threshold = 5 * (u128::from(median_low) + u128::from(median_high));
		let mut reasons = Vec::new();
		for (id, &spend) in &self.spend {
			if 2 * u128::from(spend) > threshold
				&& !self.send_holds.contains_key(id)
				&& !self.lifted.contains(id)
			{
				reasons.push((
					id.clone(),
					HoldReason::BudgetBurn {
						spend,
						median_low,
						median_high,
						spending_participants: n,
					},
				));
			}
		}
		Ok(reasons)
	}
}
