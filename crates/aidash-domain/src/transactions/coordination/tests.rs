use super::*;
use crate::transactions::{Isolation, Manifest, Participant};
use rstest::{fixture, rstest};

#[fixture]
pub(super) fn manifest() -> Manifest {
	Manifest {
		id: Uuid::from_u128(1),
		coordinator: "aidash://home".into(),
		isolation: Isolation::Serializable,
		deadline: "2030-01-01T00:00:00Z".parse().unwrap(),
		participants: vec![Participant {
			node_id: "aidash://home".into(),
			mutations: vec![],
		}],
	}
}

const SEED: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

pub(super) fn share(manifest: &Manifest) -> Share {
	manifest.share(SEED, "aidash://home").unwrap()
}

pub(super) fn state(manifest: &Manifest, decision: Option<&str>, visible: bool) -> Status {
	Status {
		id: manifest.id,
		digest: manifest.sealed_digest(SEED).unwrap(),
		manifest: json!(manifest),
		seed: SEED.into(),
		decision: decision.map(str::to_owned),
		visible,
		complete: false,
		last_error: None,
		created_at: "2030-01-01T00:00:00Z".parse().unwrap(),
	}
}

fn votes(phases: &[&str]) -> Vec<Vote> {
	phases
		.iter()
		.enumerate()
		.map(|(index, phase)| Vote {
			node_id: format!("aidash://node-{index}"),
			phase: serde_json::from_value(json!((*phase))).unwrap(),
		})
		.collect()
}

#[rstest]
#[case::reserve_before_prepare(None, false, & ["RESERVED", "PENDING"], Some((1, ParticipantOperation::Reserve)))]
#[case::prepare_after_reservation(None, false, & ["PREPARED", "RESERVED"], Some((1, ParticipantOperation::Prepare)))]
#[case::prepared(None, false, & ["PREPARED", "PREPARED"], None)]
#[case::abort(Some("ABORT"), false, & ["ABORTED", "PREPARED"], Some((1, ParticipantOperation::Finish)))]
#[case::applied_barrier(Some("COMMIT"), false, & ["APPLIED", "COMMITTED", "PREPARED"], Some((2, ParticipantOperation::Finish)))]
#[case::ready_to_publish(Some("COMMIT"), false, & ["APPLIED", "COMMITTED"], None)]
#[case::finalize_after_visibility(Some("COMMIT"), true, & ["COMMITTED", "APPLIED"], Some((1, ParticipantOperation::Finish)))]
#[case::finalized(Some("COMMIT"), true, & ["COMMITTED", "COMMITTED"], None)]
fn vote_order_preserves_reservation_and_visibility_barriers(
	manifest: Manifest,
	#[case] decision: Option<&str>,
	#[case] visible: bool,
	#[case] phases: &[&str],
	#[case] expected: Option<(usize, ParticipantOperation)>,
) {
	let state = state(&manifest, decision, visible);
	let votes = votes(phases);
	let selected = next_participant(&state, &votes).unwrap();
	assert_eq!(
		selected.map(|(vote, operation)| (vote.node_id.as_str(), operation)),
		expected.map(|(index, operation)| (votes[index].node_id.as_str(), operation)),
	);
}

#[rstest]
#[case::reserve(ParticipantOperation::Reserve, None, false, "RESERVED")]
#[case::prepare(ParticipantOperation::Prepare, None, false, "PREPARED")]
#[case::abort(ParticipantOperation::Finish, Some("ABORT"), false, "ABORTED")]
#[case::apply(ParticipantOperation::Finish, Some("COMMIT"), false, "APPLIED")]
#[case::finalize(ParticipantOperation::Finish, Some("COMMIT"), true, "COMMITTED")]
fn acknowledgements_require_the_exact_protocol_phase(
	manifest: Manifest,
	#[case] operation: ParticipantOperation,
	#[case] decision: Option<&str>,
	#[case] visible: bool,
	#[case] expected: &str,
) {
	let state = state(&manifest, decision, visible);
	let mut response = LocalStatus {
		id: manifest.id,
		coordinator: manifest.coordinator.clone(),
		digest: state.digest.clone(),
		manifest: json!(share(&manifest)),
		phase: serde_json::from_value(json!(expected)).unwrap(),
		updated_at: state.created_at,
	};
	validate_acknowledgement(&share(&manifest), &state, operation, &response).unwrap();
	response.phase = if response.phase == ParticipantPhase::Reserved {
		ParticipantPhase::Aborted
	} else {
		ParticipantPhase::Reserved
	};
	assert!(matches!(
		validate_acknowledgement(&share(&manifest), &state, operation, &response),
		Err(Error::Conflict(message)) if message == "participant returned an unexpected phase"
	));
}

#[rstest]
#[case::id("id")]
#[case::coordinator("coordinator")]
#[case::digest("digest")]
#[case::manifest("manifest")]
fn acknowledgements_are_bound_to_all_immutable_manifest_facts(
	manifest: Manifest,
	#[case] changed: &str,
) {
	let state = state(&manifest, None, false);
	let mut response = LocalStatus {
		id: manifest.id,
		coordinator: manifest.coordinator.clone(),
		digest: state.digest.clone(),
		manifest: json!(share(&manifest)),
		phase: ParticipantPhase::Reserved,
		updated_at: state.created_at,
	};
	match changed {
		"id" => response.id = Uuid::from_u128(2),
		"coordinator" => response.coordinator = "aidash://other".into(),
		"digest" => response.digest = "other".into(),
		"manifest" => response.manifest["part"]["nonce"] = json!("0".repeat(64)),
		_ => unreachable!(),
	}
	assert!(matches!(
		validate_acknowledgement(&share(&manifest), &state, ParticipantOperation::Reserve, &response),
		Err(Error::Conflict(message)) if message == "participant acknowledged another manifest"
	));
}

#[rstest]
#[case::undecided(None, false, true)]
#[case::commit(Some("COMMIT"), false, true)]
#[case::visible_commit(Some("COMMIT"), true, true)]
#[case::abort(Some("ABORT"), false, true)]
#[case::unknown(Some("OTHER"), false, false)]
#[case::visible_undecided(None, true, false)]
#[case::visible_abort(Some("ABORT"), true, false)]
fn decision_proofs_preserve_monotonic_visibility(
	manifest: Manifest,
	#[case] decision: Option<&str>,
	#[case] visible: bool,
	#[case] expected: bool,
) {
	let proof = state(&manifest, decision, visible).decision();
	assert_eq!(
		decision_matches(&share(&manifest), &proof.digest, &proof),
		expected
	);
}

#[rstest]
#[case::id("id")]
#[case::digest("digest")]
fn decision_proofs_cannot_substitute_another_manifest(manifest: Manifest, #[case] changed: &str) {
	let mut proof = state(&manifest, Some("COMMIT"), true).decision();
	let digest = proof.digest.clone();
	match changed {
		"id" => proof.id = Uuid::from_u128(2),
		"digest" => proof.digest = "other".into(),
		_ => unreachable!(),
	}
	assert!(!decision_matches(&share(&manifest), &digest, &proof));
}

#[rstest]
#[case::decide(None, false, & ["PREPARED"], "COMMIT", "")]
#[case::publish(Some("COMMIT"), false, & ["APPLIED"], "VISIBLE", "every participant durably applied commit")]
#[case::complete_commit(Some("COMMIT"), true, & ["COMMITTED"], "COMPLETE", "every participant finalized")]
#[case::complete_abort(Some("ABORT"), false, & ["ABORTED"], "COMPLETE", "every participant finalized")]
fn durable_transition_keeps_the_original_audit_detail(
	manifest: Manifest,
	#[case] decision: Option<&str>,
	#[case] visible: bool,
	#[case] phases: &[&str],
	#[case] expected_phase: &str,
	#[case] expected_detail: &str,
) {
	let state = state(&manifest, decision, visible);
	let (change, detail) = next_transition(&state, &votes(phases)).unwrap();
	assert_eq!(
		(change.phase().as_str(), detail),
		(expected_phase, expected_detail)
	);
}

#[rstest]
fn commit_requires_every_prepared_vote(manifest: Manifest) {
	let state = state(&manifest, None, false);
	assert!(matches!(
		next_transition(&state, &votes(&["PREPARED", "ABORTED"])),
		Err(Error::Conflict(message)) if message == "commit requires every prepared vote"
	));
}

#[rstest]
#[case::reserved("RESERVED", true, false)]
#[case::prepared("PREPARED", true, true)]
#[case::applied("APPLIED", false, true)]
#[case::committed("COMMITTED", false, false)]
#[case::aborted("ABORTED", true, false)]
fn participant_phase_preserves_abort_and_commit_preconditions(
	manifest: Manifest,
	#[case] phase: &str,
	#[case] can_abort: bool,
	#[case] can_commit: bool,
) {
	let state = state(&manifest, None, false);
	let existing = LocalStatus {
		id: manifest.id,
		coordinator: manifest.coordinator.clone(),
		digest: state.digest,
		manifest: json!(share(&manifest)),
		phase: serde_json::from_value(json!(phase)).unwrap(),
		updated_at: state.created_at,
	};
	assert_eq!(
		(abortable(&existing), commit_ready(&existing)),
		(can_abort, can_commit)
	);
	assert!(participant_matches(
		&share(&manifest),
		&share(&manifest).digest().unwrap(),
		&existing
	));
}

/// A crash can discard any reply after a participant's durable write. The
/// coordinator rebuilds its next action from votes, never from a sent request.
#[rstest]
fn recover_commit_barriers(manifest: Manifest) {
	use crate::transactions::CoordinatorState;
	use stateright::{Checker, Model, Property};
	struct Recovery(Status);
	#[derive(Clone, Debug, Hash, PartialEq, Eq)]
	struct Journal {
		coordinator: CoordinatorState,
		votes: [VotePhase; 2],
		participants: [ParticipantPhase; 2],
		lost: bool,
	}
	impl Model for Recovery {
		type State = Journal;
		type Action = bool;
		fn init_states(&self) -> Vec<Journal> {
			vec![Journal {
				coordinator: CoordinatorState {
					decision: None,
					visible: false,
					complete: false,
				},
				votes: [VotePhase::Prepared; 2],
				participants: [ParticipantPhase::Prepared; 2],
				lost: false,
			}]
		}
		fn actions(&self, j: &Journal, out: &mut Vec<bool>) {
			if !j.coordinator.complete {
				out.extend([false, true]);
			}
		}
		fn next_state(&self, old: &Journal, lose_reply: bool) -> Option<Journal> {
			let mut j = old.clone();
			let mut status = self.0.clone();
			status.decision = j.coordinator.decision.map(|_| "COMMIT".into());
			status.visible = j.coordinator.visible;
			let votes: Vec<_> = j
				.votes
				.iter()
				.enumerate()
				.map(|(i, &phase)| Vote {
					node_id: i.to_string(),
					phase,
				})
				.collect();
			if let Some((vote, operation)) = next_participant(&status, &votes).unwrap() {
				assert!(next_transition(&status, &votes).is_err());
				assert_eq!(operation, ParticipantOperation::Finish);
				let i = vote.node_id.parse::<usize>().unwrap();
				let phase = operation.expected_phase(&status);
				assert!(
					matches!(
						(j.participants[i], phase),
						(ParticipantPhase::Prepared, ParticipantPhase::Applied)
							| (ParticipantPhase::Applied, ParticipantPhase::Committed)
					) || j.participants[i] == phase
				);
				j.participants[i] = phase;
				if lose_reply {
					j.lost = true;
				} else {
					j.votes[i] = phase.into();
				}
			} else {
				let (change, _) = next_transition(&status, &votes).unwrap();
				assert!(change.apply(&mut j.coordinator).unwrap());
				if lose_reply {
					assert!(!change.apply(&mut j.coordinator).unwrap());
				}
			}
			Some(j)
		}
		fn properties(&self) -> Vec<Property<Self>> {
			vec![
				Property::<Self>::always("no early visibility", |_, j| {
					!j.coordinator.visible
						|| j.participants.iter().all(|p| {
							matches!(p, ParticipantPhase::Applied | ParticipantPhase::Committed)
						})
				}),
				Property::<Self>::always("complete only after all final replies", |_, j| {
					!j.coordinator.complete
						|| (j.coordinator.visible
							&& j.votes == [VotePhase::Committed; 2]
							&& j.participants == [ParticipantPhase::Committed; 2])
				}),
				Property::<Self>::sometimes("recovery after a lost reply", |_, j| {
					j.lost && j.coordinator.complete
				}),
			]
		}
	}
	Recovery(state(&manifest, None, false))
		.checker()
		.spawn_bfs()
		.join()
		.assert_properties();
}
