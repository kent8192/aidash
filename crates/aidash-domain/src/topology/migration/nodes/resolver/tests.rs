use super::super::{
	LocalGovernance, Outcome, PrepareRequest,
	tests::{allowed, node, three_node_start},
};
use super::*;

fn coordinator(now: DateTime<Utc>) -> CoordinatorRecord {
	let mut start = three_node_start();
	start
		.shares
		.get_mut(&node("n1"))
		.unwrap()
		.stop_tasks
		.insert(Uuid::from_u128(42));
	CoordinatorRecord::new(start, now).unwrap()
}

fn prepare(
	coord: &mut CoordinatorRecord,
	name: &str,
	governance: LocalGovernance,
) -> ParticipantRecord {
	let participant = node(name);
	let request = PrepareRequest {
		migration_id: coord.migration_id.clone(),
		coordinator: coord.coordinator.clone(),
		share: coord.shares[&participant].clone(),
		participant,
		plan_digest: coord.plan_digest.clone(),
		subnode: None,
		grant_id: None,
		task_id: None,
	};
	let (record, reply) = ParticipantRecord::prepare(
		None,
		&request.coordinator,
		&request,
		governance,
		coord.created_at,
	)
	.unwrap();
	coord
		.record_readiness(&request.participant, &request.plan_digest, reply)
		.unwrap();
	record
}

fn pending(names: &[&str]) -> CoordinatorActivity {
	CoordinatorActivity::Suspended(CoordinatorWaitResolver::ParticipantReadiness {
		pending_nodes: names.iter().map(|name| node(name)).collect(),
	})
}

fn polling(prepared_at: DateTime<Utc>) -> ParticipantActivity {
	ParticipantActivity::Suspended(ParticipantWaitResolver::CoordinatorOutcomePoll {
		coordinator: node("coord"),
		migration_id: "mig-1".into(),
		prepared_at,
		stop_tasks: BTreeSet::from([Uuid::from_u128(42)]),
	})
}

#[test]
fn pending_reread_keeps_work_paused_until_commit_and_preserves_local_stops() {
	let now = Utc::now();
	let later = now + chrono::Duration::days(1);
	let mut coord = coordinator(now);
	assert_eq!(coord.activity(), pending(&["n1", "n2", "n3"]));
	let first = prepare(&mut coord, "n1", allowed());
	assert_eq!(coord.activity(), pending(&["n2", "n3"]));
	assert_eq!(first.activity(), polling(now));
	assert!(!coord.needs_outcome_delivery(&first));

	let second = prepare(&mut coord, "n2", allowed());
	assert_eq!(coord.activity(), pending(&["n3"]));
	let third = prepare(&mut coord, "n3", allowed());
	// All ready and undecided: the local coordinator owns the next step.
	assert_eq!(coord.activity(), CoordinatorActivity::Runnable);
	let mut participants = [(first, true), (second, false), (third, false)];
	for (part, _) in &mut participants {
		let before = part.activity();
		assert!(matches!(
			before,
			ParticipantActivity::Suspended(ParticipantWaitResolver::CoordinatorOutcomePoll { .. })
		));
		let outcome = coord.reread(&part.participant, &part.plan_digest).unwrap();
		assert_eq!(outcome, Outcome::Pending);
		assert!(
			!part
				.apply_outcome(&coord.coordinator, &outcome, false, later)
				.unwrap()
		);
		assert_eq!(part.activity(), before);
		assert!(!part.can_resume_unilaterally());
	}
	assert!(participants[0].0.is_piece_paused("p1"));
	coord.commit(true, later).unwrap();
	assert_eq!(coord.activity(), CoordinatorActivity::Terminal);

	for (mut part, stopped) in participants {
		assert!(coord.needs_outcome_delivery(&part));
		let outcome = coord.reread(&part.participant, &part.plan_digest).unwrap();
		assert!(matches!(outcome, Outcome::Committed { .. }));
		assert!(
			part.apply_outcome(&coord.coordinator, &outcome, stopped, later)
				.unwrap()
		);
		assert_eq!(
			part.activity(),
			ParticipantActivity::Terminal {
				local_stop_preserved: stopped
			}
		);
		assert_eq!(part.can_execute_committed_work(false), !stopped);
		assert!(!coord.needs_outcome_delivery(&part));
	}
}

#[test]
fn refusal_aborts_with_an_outstanding_reply_and_releases_prepared_work_on_reread() {
	let now = Utc::now();
	let mut coord = coordinator(now);
	let mut first = prepare(&mut coord, "n1", allowed());
	assert_eq!(coord.activity(), pending(&["n2", "n3"]));
	let refused = prepare(
		&mut coord,
		"n2",
		LocalGovernance {
			authorized: false,
			..allowed()
		},
	);
	let terminal = ParticipantActivity::Terminal {
		local_stop_preserved: false,
	};
	assert_eq!(refused.activity(), terminal);
	assert!(!coord.needs_outcome_delivery(&refused));
	assert_eq!(coord.activity(), CoordinatorActivity::Terminal);
	assert!(coord.needs_outcome_delivery(&first));
	let outcome = coord
		.reread(&first.participant, &first.plan_digest)
		.unwrap();
	assert!(matches!(outcome, Outcome::Aborted { .. }));
	assert!(
		first
			.apply_outcome(&node("impostor"), &outcome, false, now)
			.is_err()
	);
	assert_eq!(first.activity(), polling(now));
	assert!(
		first
			.apply_outcome(&coord.coordinator, &outcome, false, now)
			.unwrap()
	);
	assert_eq!(first.activity(), terminal);
	assert!(first.can_resume_unilaterally());
	assert!(!coord.needs_outcome_delivery(&first));
}
