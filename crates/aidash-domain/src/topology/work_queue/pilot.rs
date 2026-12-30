//! What the rows of a Work Queue mean to its Pilot Gate (ADR 0253 Section 4).
//!
//! The host observes the queue after every journaled change instead of naming
//! each fact at the place that causes it, so no dispatch, settlement or stop can
//! forget the gate, and a restart observes the same rows again.

use super::{DateTime, QueueItemStatus, Utc, WorkQueueState};
use crate::settlement::{
	AttemptEnd, AttemptId, GateRefusal, NonEmptyReason, PilotEndpoints, PilotGate, PilotGateConfig,
	PilotGateEvent, PilotGateInput, QueueId, SampleProgress,
};
use std::collections::BTreeMap;

/// What the change that was journaled last did to the queue as a whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PilotOccasion {
	/// It accepted items. Only this activates a gate, so a queue from before the
	/// gate goes on under the rules it started with.
	pub enqueued: bool,
	/// It ended a Breaker Hold and reopened the failed items.
	pub reopened: bool,
}

/// One observation in progress: the gate its events so far lead to.
struct Observation<'a> {
	gate: PilotGate,
	waiting: &'a [String],
	now: DateTime<Utc>,
	events: Vec<PilotGateEvent>,
}

impl Observation<'_> {
	fn tell(&mut self, input: &PilotGateInput) -> Result<(), GateRefusal> {
		let events = self.gate.decide(input, self.waiting, self.now)?;
		for event in &events {
			self.gate.apply(event).map_err(|_| GateRefusal::Conflict)?;
		}
		self.events.extend(events);
		Ok(())
	}
}

impl WorkQueueState {
	/// The gate events the current rows lead to. An unchanged queue leads to
	/// none. `config` counts for the activation only; an active gate keeps the
	/// one it was journaled with.
	pub fn observe_pilot(
		&self,
		queue: &QueueId,
		config: PilotGateConfig,
		endpoints: &PilotEndpoints,
		occasion: PilotOccasion,
		ready: impl Fn(&str) -> bool,
		now: DateTime<Utc>,
	) -> Result<Vec<PilotGateEvent>, GateRefusal> {
		let gate = match &self.pilot_gate {
			Some(gate) if gate.queue() != queue => return Err(GateRefusal::Conflict),
			Some(gate) => gate.clone(),
			None => PilotGate::new(queue.clone()),
		};
		if self.stopped || gate.is_closed() {
			return Ok(Vec::new());
		}
		if !(gate.is_active() || occasion.enqueued && self.items.len() > config.threshold()) {
			return Ok(Vec::new());
		}
		let waiting: Vec<String> = self
			.waiting_in_order(ready)
			.into_iter()
			.map(|item| item.item_id.clone())
			.collect();
		let mut seen = Observation {
			gate,
			waiting: &waiting,
			now,
			events: Vec::new(),
		};
		// The sample first: what follows may name another one from the items
		// that wait now.
		self.observe_sample(&mut seen)?;
		match seen.gate.config().zip(seen.gate.config_generation()) {
			None => seen.tell(&PilotGateInput::Activate {
				config,
				endpoints: endpoints.clone(),
			})?,
			// Decides nothing while the endpoints are the known ones.
			Some((config, expected_generation)) => seen.tell(&PilotGateInput::Reconfigure {
				expected_generation,
				config,
				endpoints: endpoints.clone(),
			})?,
		}
		let mut waves: BTreeMap<&str, u32> = BTreeMap::new();
		for item in self.items.values() {
			*waves.entry(item.wave.as_str()).or_default() += 1;
		}
		for (wave, items) in waves {
			if !seen.gate.knows_wave(wave) {
				seen.tell(&PilotGateInput::WaveAccepted {
					wave: wave.to_owned(),
					items,
				})?;
			}
		}
		if occasion.reopened {
			seen.tell(&PilotGateInput::AttemptsReopened)?;
		}
		// Settles a deadline that passed and a sample that can no longer start.
		seen.tell(&PilotGateInput::QueueChanged)?;
		Ok(seen.events)
	}

	/// Bring the sample's progress in line with its row.
	fn observe_sample(&self, seen: &mut Observation<'_>) -> Result<(), GateRefusal> {
		let Some(item_id) = seen.gate.sample_item().map(str::to_owned) else {
			return Ok(());
		};
		let Some(row) = self.items.get(&item_id) else {
			return Ok(());
		};
		let end = match row.status {
			QueueItemStatus::Running => None,
			// The item waits for an external account or for the end of an outage, and
			// the same attempt goes on after it.
			QueueItemStatus::WaitingSignIn
			| QueueItemStatus::WaitingApiKey
			| QueueItemStatus::WaitingOutage => return Ok(()),
			QueueItemStatus::Pending | QueueItemStatus::NeedsReconciliation => {
				if let Some(SampleProgress::Running(attempt_id)) = seen.gate.sample_progress() {
					seen.tell(&PilotGateInput::AttemptEnded {
						item_id,
						attempt_id,
						end: AttemptEnd::Returned,
					})?;
				}
				return Ok(());
			}
			QueueItemStatus::Completed => Some(AttemptEnd::Succeeded),
			QueueItemStatus::Failed
			| QueueItemStatus::FoldConflict
			| QueueItemStatus::Cancelled => {
				let reason = row
					.error
					.as_deref()
					.and_then(|error| NonEmptyReason::parse(error).ok());
				let unnamed = || NonEmptyReason::parse("The pilot sample did not complete.");
				Some(AttemptEnd::Failed {
					reason: match reason {
						Some(reason) => reason,
						None => unnamed().map_err(|_| GateRefusal::Invalid)?,
					},
				})
			}
		};
		// A row without a Task never started; the gate releases the sample.
		let Some(attempt_id) = row.child_task_id.map(AttemptId::for_queue_item) else {
			return Ok(());
		};
		if seen.gate.sample_progress() == Some(SampleProgress::Finished(attempt_id)) {
			return Ok(());
		}
		seen.tell(&PilotGateInput::AttemptStarted {
			item_id: item_id.clone(),
			attempt_id,
		})?;
		match end {
			Some(end) => seen.tell(&PilotGateInput::AttemptEnded {
				item_id,
				attempt_id,
				end,
			}),
			None => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settlement::{
		CheckFinding, DeliverableId, PilotDelivery, PilotGateStatus, QueueAdmissionDecision,
		Sha256Digest, UnverifiableReason, VerificationAuthority,
	};
	use crate::topology::QueueItemSpec;
	use chrono::TimeZone as _;
	use rstest::rstest;
	use uuid::Uuid;

	fn t(seconds: i64) -> DateTime<Utc> {
		Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
	}

	fn queue_id() -> QueueId {
		QueueId::new("acme", Uuid::from_u128(7), "ocr").unwrap()
	}

	fn endpoints(consumer: &str) -> PilotEndpoints {
		PilotEndpoints::new("worker", consumer, "tools", "queues/ocr").unwrap()
	}

	fn id(n: usize) -> String {
		format!("item-{n:04}")
	}

	fn task(n: usize) -> Uuid {
		Uuid::from_u128(0x1000 + n as u128)
	}

	fn enqueue(queue: &mut WorkQueueState, wave: &str, items: std::ops::RangeInclusive<usize>) {
		let specs = items
			.map(|n| QueueItemSpec {
				item_id: id(n),
				instruction: "Read the page".into(),
				inputs: vec![],
				completion_criteria: None,
				evidence_requirements: vec![],
			})
			.collect();
		queue
			.enqueue_wave("worker", Some(wave.into()), specs)
			.unwrap();
	}

	/// Observe as the host does after a journaled change: decide, then record.
	fn observe(
		queue: &mut WorkQueueState,
		occasion: PilotOccasion,
		consumer: &str,
		now: DateTime<Utc>,
	) -> Vec<PilotGateEvent> {
		let events = queue
			.observe_pilot(
				&queue_id(),
				PilotGateConfig::default(),
				&endpoints(consumer),
				occasion,
				|_| true,
				now,
			)
			.unwrap();
		if !events.is_empty() {
			queue.record_pilot(&queue_id(), &events).unwrap();
		}
		events
	}

	fn tell(queue: &mut WorkQueueState, input: &PilotGateInput, now: DateTime<Utc>) {
		let events = queue
			.decide_pilot_with_corrections(&queue_id(), input, |_| true, now)
			.unwrap();
		queue.record_pilot(&queue_id(), &events).unwrap();
	}

	const ENQUEUED: PilotOccasion = PilotOccasion {
		enqueued: true,
		reopened: false,
	};
	const MOVED: PilotOccasion = PilotOccasion {
		enqueued: false,
		reopened: false,
	};

	fn set(queue: &mut WorkQueueState, n: usize, status: QueueItemStatus) {
		let row = queue.items.get_mut(&id(n)).unwrap();
		row.status = status;
		row.child_task_id = Some(task(n));
	}

	fn bulk() -> WorkQueueState {
		let mut queue = WorkQueueState::new("ocr", Some(1));
		enqueue(&mut queue, "one", 1..=11);
		observe(&mut queue, ENQUEUED, "collector", t(0));
		queue
	}

	fn gate(queue: &WorkQueueState) -> &PilotGate {
		queue.pilot_gate.as_ref().unwrap()
	}

	#[test]
	fn the_eleventh_accepted_item_starts_the_gate_whatever_wave_it_comes_in() {
		let mut queue = WorkQueueState::new("ocr", Some(1));
		enqueue(&mut queue, "one", 1..=10);
		assert!(observe(&mut queue, ENQUEUED, "collector", t(0)).is_empty());
		assert!(queue.pilot_gate.is_none(), "ten items need no pilot");
		enqueue(&mut queue, "two", 11..=11);
		// Only accepting items starts a gate. A queue from before the gate is
		// not caught by a dispatch or a tick.
		assert!(observe(&mut queue, MOVED, "collector", t(1)).is_empty());
		let events = observe(&mut queue, ENQUEUED, "collector", t(1));
		assert!(matches!(
			events[0],
			PilotGateEvent::PilotGateActivated { .. }
		));
		// The gate counts waves by identity. "two" is only the name people see.
		assert!(gate(&queue).knows_wave(&queue.items[&id(11)].wave));
		assert_eq!(gate(&queue).sample_item(), Some(id(1).as_str()));
		assert!(
			observe(&mut queue, MOVED, "collector", t(2)).is_empty(),
			"an unchanged queue journals nothing"
		);
	}

	#[test]
	fn a_file_contract_needs_a_live_read_of_every_destination_and_digest() {
		use crate::settlement::{ProofSource, ReadPlaces};
		let mut queue = WorkQueueState::new("ocr", Some(1));
		enqueue(&mut queue, "one", 1..=11);
		let endpoints = endpoints("collector").requiring_files();
		for second in 0..3 {
			match second {
				1 => set(&mut queue, 1, QueueItemStatus::Running),
				2 => set(&mut queue, 1, QueueItemStatus::Completed),
				_ => {}
			}
			let events = queue
				.observe_pilot(
					&queue_id(),
					PilotGateConfig::default(),
					&endpoints,
					if second == 0 { ENQUEUED } else { MOVED },
					|_| true,
					t(second),
				)
				.unwrap();
			queue.record_pilot(&queue_id(), &events).unwrap();
		}
		let digest = Sha256Digest::parse(&"a".repeat(64)).unwrap();
		tell(
			&mut queue,
			&PilotGateInput::DeliveryRecorded(PilotDelivery {
				item_id: id(1),
				attempt_id: AttemptId::for_queue_item(task(1)),
				deliverable_id: DeliverableId::new(),
				delivery_version: 1,
				digest: digest.clone(),
			}),
			t(3),
		);
		tell(&mut queue, &PilotGateInput::StartCheck, t(3));
		let check = gate(&queue).pending_check().unwrap();
		let verify = |source, places| {
			let input = PilotGateInput::ConcludeCheck {
				check: Box::new(check.clone()),
				finding: CheckFinding::Read {
					observed: digest.clone(),
					authority: VerificationAuthority::IntendedConsumerRole {
						role: "collector".into(),
					},
					source,
					places,
				},
			};
			gate(&queue)
				.decide(&input, &[], t(4))
				.unwrap()
				.iter()
				.any(|e| matches!(e, PilotGateEvent::ClearanceGranted(_)))
		};
		assert!(!verify(
			ProofSource::Accepted {
				delivery: Uuid::new_v4()
			},
			None
		));
		let source = ProofSource::Run {
			run: Uuid::new_v4(),
			delivery: None,
		};
		let mut places = ReadPlaces {
			files: digest.clone(),
			space_base: None,
			expected: BTreeMap::new(),
			observed: BTreeMap::new(),
		};
		assert!(!verify(source, Some(places.clone())));
		places.expected.insert("page.txt".into(), digest.clone());
		places.observed.insert(
			"page.txt".into(),
			Sha256Digest::parse(&"b".repeat(64)).unwrap(),
		);
		assert!(!verify(source, Some(places.clone())));
		places.observed = places.expected.clone();
		assert!(verify(source, Some(places)));
	}

	#[test]
	fn only_the_sample_starts_until_its_result_is_verified() {
		let mut queue = bulk();
		assert!(queue.item_admitted(&id(1), t(1)));
		assert!(!queue.item_admitted(&id(2), t(1)));

		set(&mut queue, 1, QueueItemStatus::Running);
		observe(&mut queue, MOVED, "collector", t(1));
		let attempt = AttemptId::for_queue_item(task(1));
		assert_eq!(
			gate(&queue).sample_progress(),
			Some(SampleProgress::Running(attempt))
		);
		set(&mut queue, 1, QueueItemStatus::Completed);
		observe(&mut queue, MOVED, "collector", t(2));
		assert_eq!(
			gate(&queue).sample_progress(),
			Some(SampleProgress::Finished(attempt))
		);
		assert!(!queue.item_admitted(&id(2), t(2)));

		let digest = Sha256Digest::parse(&"a".repeat(64)).unwrap();
		let delivered = PilotGateInput::DeliveryRecorded(PilotDelivery {
			item_id: id(1),
			attempt_id: attempt,
			deliverable_id: DeliverableId::new(),
			delivery_version: 1,
			digest: digest.clone(),
		});
		tell(&mut queue, &delivered, t(3));
		tell(&mut queue, &PilotGateInput::StartCheck, t(3));
		let conclude = PilotGateInput::ConcludeCheck {
			check: Box::new(gate(&queue).pending_check().unwrap().clone()),
			finding: CheckFinding::Read {
				observed: digest,
				authority: VerificationAuthority::IntendedConsumerRole {
					role: "collector".into(),
				},
				source: crate::settlement::ProofSource::Accepted {
					delivery: uuid::Uuid::nil(),
				},
				places: None,
			},
		};
		tell(&mut queue, &conclude, t(3));
		assert!(matches!(
			queue.pilot_admission(&id(2), t(4)),
			Some(QueueAdmissionDecision::Admit(_))
		));

		// Another recipient has proved nothing yet, so the next item is sampled.
		observe(&mut queue, MOVED, "archivist", t(5));
		assert!(!queue.item_admitted(&id(3), t(5)));
		assert_eq!(gate(&queue).sample_item(), Some(id(2).as_str()));
	}

	#[rstest]
	#[case(QueueItemStatus::Failed)]
	#[case(QueueItemStatus::FoldConflict)]
	#[case(QueueItemStatus::Cancelled)]
	fn failed_samples_rotate_until_the_budget_ends(#[case] status: QueueItemStatus) {
		let mut queue = bulk();
		for n in 1..=3 {
			assert_eq!(gate(&queue).sample_item(), Some(id(n).as_str()));
			set(&mut queue, n, QueueItemStatus::Running);
			observe(&mut queue, MOVED, "collector", t(n as i64));
			set(&mut queue, n, status);
			observe(&mut queue, MOVED, "collector", t(n as i64));
			assert_eq!(gate(&queue).repair_attempts_used(), Some(n as u32));
		}
		assert_eq!(
			gate(&queue).view().unwrap().status,
			PilotGateStatus::Intervention
		);
		assert!((4..=11).all(|n| !queue.item_admitted(&id(n), t(9))));
	}

	#[rstest]
	#[case(QueueItemStatus::WaitingOutage)]
	#[case(QueueItemStatus::WaitingSignIn)]
	#[case(QueueItemStatus::WaitingApiKey)]
	fn a_returned_sample_uses_no_repair_and_stays_the_sample(#[case] waiting: QueueItemStatus) {
		let mut queue = bulk();
		set(&mut queue, 1, QueueItemStatus::Running);
		observe(&mut queue, MOVED, "collector", t(1));
		set(&mut queue, 1, waiting);
		assert!(observe(&mut queue, MOVED, "collector", t(2)).is_empty());
		queue.items.get_mut(&id(1)).unwrap().status = QueueItemStatus::Pending;
		observe(&mut queue, MOVED, "collector", t(3));
		assert_eq!(gate(&queue).repair_attempts_used(), Some(0));
		assert_eq!(gate(&queue).sample_item(), Some(id(1).as_str()));
		assert!(queue.item_admitted(&id(1), t(3)));
	}

	#[test]
	fn the_deadline_passes_without_any_change_of_the_queue() {
		let mut queue = bulk();
		set(&mut queue, 1, QueueItemStatus::Completed);
		observe(&mut queue, MOVED, "collector", t(0));
		for input in [
			PilotGateInput::DeliveryRecorded(PilotDelivery {
				item_id: id(1),
				attempt_id: AttemptId::for_queue_item(task(1)),
				deliverable_id: DeliverableId::new(),
				delivery_version: 0,
				digest: Sha256Digest::parse(&"b".repeat(64)).unwrap(),
			}),
			PilotGateInput::StartCheck,
		] {
			tell(&mut queue, &input, t(0));
		}
		let conclude = PilotGateInput::ConcludeCheck {
			check: Box::new(gate(&queue).pending_check().unwrap().clone()),
			finding: CheckFinding::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
			},
		};
		tell(&mut queue, &conclude, t(0));

		assert!(observe(&mut queue, MOVED, "collector", t(899)).is_empty());
		// A host that restarts long after the deadline settles it on its first pass.
		let mut restarted: WorkQueueState =
			serde_json::from_value(serde_json::to_value(&queue).unwrap()).unwrap();
		assert!(!observe(&mut restarted, MOVED, "collector", t(5_000)).is_empty());
		assert!(observe(&mut restarted, MOVED, "collector", t(5001)).is_empty());
		assert_eq!(
			gate(&restarted).view().unwrap().status,
			PilotGateStatus::Intervention
		);
	}

	#[test]
	fn another_queue_or_a_stopped_one_is_not_observed() {
		let mut queue = bulk();
		let other = QueueId::new("acme", Uuid::from_u128(8), "ocr").unwrap();
		let look = |queue: &WorkQueueState, id: &QueueId| {
			queue.observe_pilot(
				id,
				PilotGateConfig::default(),
				&endpoints("collector"),
				MOVED,
				|_| true,
				t(1),
			)
		};
		assert_eq!(look(&queue, &other), Err(GateRefusal::Conflict));
		queue.stopped = true;
		assert_eq!(look(&queue, &queue_id()), Ok(Vec::new()));
	}
}

#[test]
fn pilot_legacy_unverifiable_reason_and_cumulative_retry_limit_survive_replay() {
	use crate::settlement::{
		GateOperator, GateOperatorKind, PilotExit, PilotInterventionReason,
		UnverifiableReason as Why,
	};
	use serde_json::json;
	assert_eq!(
		serde_json::from_value::<Why>(json!("publication_pending")).unwrap(),
		Why::PublicationInProgress
	);
	for reason in [
		Why::Undelivered,
		Why::PublicationInProgress,
		Why::ConsumerAbsent,
		Why::PendingDecision,
		Why::DestinationChanged,
	] {
		assert_eq!(
			serde_json::from_value::<Why>(json!(reason)).unwrap(),
			reason
		);
	}
	let mut journal = vec![PilotGateEvent::PilotGateActivated {
		config: PilotGateConfig::default(),
		endpoints: PilotEndpoints::new("exit", "reader", "tools", "destination").unwrap(),
	}];
	let id = QueueId::new("tenant", uuid::Uuid::new_v4(), "pages").unwrap();
	for round in 0..=2 {
		journal.push(PilotGateEvent::InterventionRaised {
			reason: PilotInterventionReason::RepairBudgetExhausted,
		});
		let gate = PilotGate::replay(id.clone(), &journal).unwrap();
		assert_eq!(gate.conductor_retries(), round);
		let decide = |kind| {
			gate.decide(
				&PilotGateInput::Operator {
					epoch: gate.epoch().unwrap(),
					operator: GateOperator {
						kind,
						subject: format!("agent-{round}"),
						authority_current: true,
					},
					exit: PilotExit::Retry,
				},
				&[],
				Utc::now(),
			)
		};
		if round < 2 {
			journal.extend(decide(GateOperatorKind::Conductor).unwrap());
		} else {
			assert_eq!(
				decide(GateOperatorKind::Conductor),
				Err(GateRefusal::Unauthorized)
			);
			assert!(decide(GateOperatorKind::Person).is_ok());
		}
	}
}
