use super::*;
use crate::topology::{
	team::deadlock::{WaitGraph, WaitNode},
	work_queue::{
		AcpProfileKey,
		execution::{OpenRequest, OpenRequestKind, PendingCrossQueue, PendingItemNotice},
	},
};
use ItemActivity::{Runnable, Suspended, Terminal};
use ItemWaitResolver as Wait;
use ParticipantWaitResolver as ParticipantWait;
use serde_json::{from_value, json, to_value};

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn record() -> QueueItemRecord {
	from_value(json!({
		"item_id":"i", "spec":{"item_id":"i","instruction":"read"},
		"wave":"w","output_dir":"/work/queues/q/i/","status":"pending","attempts":0
	}))
	.unwrap()
}

fn execution() -> ItemExecution {
	from_value(json!({
		"item_id":"i","revision":1,"phase":"running","participants":{
			"a":{"name":"a","kind":"agent","task":Uuid::nil(),"status":"working"}
		}
	}))
	.unwrap()
}

fn activity(
	q: &WorkQueueState,
	item: &QueueItemRecord,
	exec: Option<&ItemExecution>,
) -> ItemActivity {
	q.item_activity(item, exec, &BTreeMap::new(), NOW)
}

#[test]
fn old_journal_records_round_trip_without_persisting_derived_waits() {
	let item = record();
	let exec = execution();
	assert!(!item.judgment_hold && !item.awaiting_correction);
	assert_eq!(exec.judge_generation, 0);
	assert_eq!(exec.participants["a"].run, None);
	fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) {
		let wire = to_value(value).unwrap();
		assert!(wire.get("resolver").is_none());
		let restored: T = from_value(wire.clone()).unwrap();
		assert_eq!(to_value(restored).unwrap(), wire);
	}
	round_trip(&item);
	round_trip(&exec);
	round_trip(&exec.participants["a"]);
}

#[test]
fn releasing_overlapping_gates_exposes_the_next_dispatch_condition() {
	use QueueAdmissionWait as Gate;
	let mut q = WorkQueueState::new("q", Some(1));
	let item = record();
	let mut other = record();
	other.item_id = "other".into();
	other.status = QueueItemStatus::Running;
	q.items.insert(other.item_id.clone(), other);
	let profile = AcpProfileKey {
		requester: "r".into(),
		harness: "h".into(),
	};
	q.record_acp_sign_in_required("other", profile.clone(), "request".into());
	q.record_acp_allowance_exhausted("other", &profile, Some("unknown".into()), "limit".into());
	q.stopped = true;
	q.circuit_breaker.tripped = true;
	let until = NOW + chrono::Duration::seconds(1);
	q.scaler.dispatch_hold_until = Some(until);
	let mut input = DispatchAdmission {
		budget_refused: true,
		capacity_waiting: true,
		now: NOW,
	};
	let check = |q: &WorkQueueState, input, gate| {
		assert!(!q.can_start(input));
		assert_eq!(
			q.item_activity_with_admission(&item, None, &BTreeMap::new(), input),
			Suspended(Wait::QueueAdmission(gate))
		);
	};
	check(&q, input, Gate::QueueClosed);
	q.stopped = false;
	check(&q, input, Gate::CircuitBreakerOpen);
	q.circuit_breaker.tripped = false;
	check(
		&q,
		input,
		Gate::SignInHold(SignInHold {
			profile,
			request_id: "request".into(),
		}),
	);
	q.resume_after_sign_in();
	check(
		&q,
		input,
		Gate::OutageHold(SharedOutageHold {
			dependency_scope: "acp:r:h".into(),
			reset_at: Some("unknown".into()),
			reason: "limit".into(),
			metered_fallback_forbidden: true,
		}),
	);
	q.resume_after_outage();
	check(&q, input, Gate::BudgetRefused);
	input.budget_refused = false;
	check(&q, input, Gate::CapacityWaiting);
	input.capacity_waiting = false;
	check(&q, input, Gate::DispatchHoldUntil { until });
	input.now = until;
	assert_eq!(q.next_dispatch_item(input).as_deref(), Some("other"));
	check(
		&q,
		input,
		Gate::ConcurrencyWindowFull {
			running: 1,
			limit: 1,
		},
	);
	q.record_success("other", None, None);
	assert_eq!(q.admission_wait_at(until), None);
	q.items.insert("i".into(), item);
	assert_eq!(q.next_dispatch_item(input).as_deref(), Some("i"));
}

#[test]
fn acp_resume_and_reconciliation_change_the_item_witness() {
	let mut q = WorkQueueState::new("q", None);
	q.items.insert("i".into(), record());
	let profile = AcpProfileKey {
		requester: "r".into(),
		harness: "h".into(),
	};
	let observe = |q: &WorkQueueState| activity(q, &q.items["i"], None);
	q.record_acp_sign_in_required("i", profile.clone(), "id".into());
	assert!(matches!(
		observe(&q),
		Suspended(Wait::QueueAdmission(QueueAdmissionWait::SignInHold(_)))
	));
	q.resume_after_sign_in();
	assert_eq!(observe(&q), Runnable);
	for (raw, expected) in [
		(Some(NOW.to_rfc3339()), Some(NOW)),
		(Some("unknown".into()), None),
		(None, None),
	] {
		q.record_acp_allowance_exhausted("i", &profile, raw, "limit".into());
		assert_eq!(
			observe(&q),
			Suspended(Wait::OutageHold {
				profile: Some("acp:r:h".into()),
				resets_at: expected
			})
		);
		q.resume_after_outage();
		assert_eq!(observe(&q), Runnable);
	}
	q.record_acp_unknown_disconnect("i", "lost".into());
	assert_eq!(observe(&q), Suspended(Wait::ReconciliationRequired));
	q.record_success("i", None, None);
	assert_eq!(observe(&q), Terminal);
}

#[test]
fn record_holds_survive_absent_execution_and_terminal_status_wins() {
	let q = WorkQueueState::new("q", None);
	let mut item = record();
	item.awaiting_correction = true;
	assert_eq!(
		activity(&q, &item, None),
		Suspended(Wait::AwaitingCorrection)
	);
	item.awaiting_correction = false;
	assert_eq!(activity(&q, &item, None), Runnable);
	item.judgment_hold = true;
	assert_eq!(
		activity(&q, &item, None),
		Suspended(Wait::JudgmentHold {
			judge_until: None,
			generation: 0
		})
	);
	use QueueItemStatus::*;
	for status in [Completed, Failed, FoldConflict, Cancelled] {
		item.status = status;
		assert_eq!(activity(&q, &item, None), Terminal);
	}
}

#[test]
fn phase_witnesses_advance_through_judgment_routing_and_fold() {
	use ItemPhase::*;
	let q = WorkQueueState::new("q", None);
	let mut item = record();
	item.status = QueueItemStatus::Running;
	let mut exec = execution();
	exec.judge_generation = 7;
	exec.judge_until = Some(NOW);
	let observe = |e: &ItemExecution| activity(&q, &item, Some(e));
	for (phase, wait) in [
		(WaitingForCorrection, Wait::AwaitingCorrection),
		(WaitingForRecovery, Wait::AwaitingRecovery),
		(
			JudgmentHold,
			Wait::JudgmentHold {
				judge_until: Some(NOW),
				generation: 7,
			},
		),
		(ReadyToJudge, Wait::ReadyToJudge { generation: 7 }),
		(ReadyForCrossQueue, Wait::ReconciliationRequired),
		(AwaitingFold, Wait::AwaitingFold),
	] {
		exec.phase = phase;
		assert_eq!(observe(&exec), Suspended(wait));
		exec.phase = Running;
		assert_eq!(observe(&exec), Runnable);
	}
	exec.phase = Pending;
	assert_eq!(observe(&exec), Runnable);
	exec.phase = ReadyForCrossQueue;
	exec.pending_cross_queue = Some(PendingCrossQueue {
		from_queue: "q".into(),
		target_queue: "next".into(),
		entries: Default::default(),
		is_back: true,
		summary: String::new(),
		work: Default::default(),
		source_member: None,
	});
	assert_eq!(
		observe(&exec),
		Suspended(Wait::PendingCrossQueue {
			target_queue: "next".into(),
			is_back: true
		})
	);
	for phase in [Completed, Failed, Cancelled] {
		exec.phase = phase;
		assert_eq!(observe(&exec), Terminal);
	}
}

#[test]
fn participant_witnesses_and_run_owners_feed_the_graph() {
	use ItemParticipantStatus::*;
	let mut exec = execution();
	let run = Uuid::from_u128(1);
	let mut p = exec.participants.remove("a").unwrap();
	p.run = Some(run);
	let runs = BTreeMap::from([(run, WaitResolverSummary::CapabilityApproval)]);
	let empty = BTreeMap::new();
	for status in [Working, Waiting] {
		p.status = status;
		let observed = p.activity(&exec, &runs);
		assert_eq!(
			observed,
			ParticipantActivity::Suspended(ParticipantWait::Run(
				WaitResolverSummary::CapabilityApproval
			))
		);
		assert_eq!(
			ProgressOwner::from(&observed),
			ProgressOwner::Resolver(WaitResolverSummary::CapabilityApproval)
		);
		assert_ne!(observed, p.activity(&exec, &empty));
	}
	for (status, wait) in [
		(
			Waiting,
			ParticipantWait::UpstreamExchange {
				task: Uuid::nil(),
				blockers: vec![],
			},
		),
		(Returned, ParticipantWait::Returned),
		(RetryPending, ParticipantWait::RetryPending),
	] {
		p.status = status;
		assert_eq!(
			p.activity(&exec, &empty),
			ParticipantActivity::Suspended(wait)
		);
		p.status = Working;
		assert_eq!(p.activity(&exec, &empty), ParticipantActivity::Runnable);
	}
	for status in [Completed, Failed, Cancelled] {
		p.status = status;
		assert_eq!(p.activity(&exec, &runs), ParticipantActivity::Terminal);
	}
}

#[test]
fn running_item_waits_only_when_no_participant_can_advance() {
	let q = WorkQueueState::new("q", None);
	let mut item = record();
	item.status = QueueItemStatus::Running;
	let mut exec = execution();
	let observe = |e: &ItemExecution| activity(&q, &item, Some(e));
	exec.open_requests.push(OpenRequest {
		request_id: "req".into(),
		asker: "a".into(),
		asker_task: Uuid::nil(),
		target: "b".into(),
		thread: "t".into(),
		kind: OpenRequestKind::Internal,
		child_task_id: None,
	});
	let mut b = exec.participants["a"].clone();
	b.name = "b".into();
	exec.participants.insert("b".into(), b);
	exec.participants.get_mut("a").unwrap().status = ItemParticipantStatus::Waiting;
	assert_eq!(
		exec.participants["a"].activity(&exec, &BTreeMap::new()),
		ParticipantActivity::Suspended(ParticipantWait::Ask {
			request_id: "req".into(),
			target: "b".into()
		})
	);
	assert_eq!(observe(&exec), Runnable);
	exec.participants.get_mut("b").unwrap().status = ItemParticipantStatus::Completed;
	assert_eq!(observe(&exec), Suspended(Wait::OpenRequests { count: 1 }));
	exec.open_requests.clear();
	let waiting = observe(&exec);
	assert_eq!(
		waiting,
		Suspended(Wait::ParticipantActivity(BTreeMap::from([(
			"a".into(),
			ParticipantWait::UpstreamExchange {
				task: Uuid::nil(),
				blockers: vec![]
			}
		)])))
	);
	let mut graph = WaitGraph::default();
	let node = WaitNode::QueueItem {
		queue: "q".into(),
		item_id: "i".into(),
	};
	graph.register_node(node.clone(), (&waiting).into());
	assert_eq!(graph.owner(&node), Some(&ProgressOwner::WorkQueueWait));
	assert!(graph.find_unresolvable_waits().is_empty());
	exec.participants.get_mut("a").unwrap().status = ItemParticipantStatus::Working;
	assert_eq!(observe(&exec), Runnable);
	exec.participants.clear();
	exec.deferred_notices.push(PendingItemNotice {
		recipient: None,
		messages: vec!["reply".into()],
	});
	assert_eq!(
		observe(&exec),
		Suspended(Wait::DeferredNotices { count: 1 })
	);
	exec.pending_notices.append(&mut exec.deferred_notices);
	assert_eq!(observe(&exec), Runnable);
}

#[test]
fn suspended_run_blocks_only_its_current_participant_and_item() {
	let q = WorkQueueState::new("q", None);
	let mut item = record();
	item.status = QueueItemStatus::Running;
	let mut exec = execution();
	let run = Uuid::from_u128(2);
	let runs = BTreeMap::from([(run, WaitResolverSummary::CardSettle)]);
	let observe = |e: &ItemExecution| q.item_activity(&item, Some(e), &runs, NOW);
	exec.participants.get_mut("a").unwrap().run = Some(run);
	assert_eq!(
		observe(&exec),
		Suspended(Wait::ParticipantActivity(BTreeMap::from([(
			"a".into(),
			ParticipantWait::Run(WaitResolverSummary::CardSettle)
		)])))
	);
	exec.participants.get_mut("a").unwrap().run = Some(Uuid::from_u128(3));
	assert_eq!(observe(&exec), Runnable);
}
