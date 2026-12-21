use super::*;
use crate::transactions::coordination::{
	VotePhase, abortable, commit_ready, decision_matches,
	tests::{manifest, share, state},
	validate_acknowledgement,
};
use Coordinator2pcActivity::{Suspended, Terminal};
use Coordinator2pcWaitResolver::*;
use ParticipantOperation::*;
use ParticipantPhase::*;
use serde_json::json;

fn restart(status: &Status, vote: &Vote) -> Coordinator2pcActivity {
	// Reconstruct from durable facts alone, with no prior resolver or in-flight request.
	status.activity(std::slice::from_ref(vote)).unwrap()
}

fn acknowledge(
	status: &Status,
	vote: &mut Vote,
	operation: ParticipantOperation,
	phase: ParticipantPhase,
	can_abort: bool,
	can_commit: bool,
) {
	let expected = Suspended(AwaitingParticipantAck {
		node_id: vote.node_id.clone(),
		operation,
	});
	assert_eq!(restart(status, vote), expected);
	let (target, action) = next_participant(status, std::slice::from_ref(vote))
		.unwrap()
		.unwrap();
	assert_eq!((&target.node_id, action), (&vote.node_id, operation));
	let part = status.share(&target.node_id).unwrap();
	let proof = status.decision();
	assert!(decision_matches(&part, &part.digest().unwrap(), &proof));
	let row = LocalStatus {
		id: part.id,
		coordinator: part.coordinator.clone(),
		digest: proof.digest,
		manifest: json!(part),
		phase: phase.as_str().into(),
		updated_at: status.created_at,
	};
	assert_eq!(abortable(&row).unwrap(), can_abort);
	assert_eq!(commit_ready(&row).unwrap(), can_commit);
	let participant = match phase {
		Reserved | Prepared | Applied => {
			Participant2pcActivity::Suspended(Participant2pcWaitResolver::CoordinatorDecisionPoll {
				coordinator: part.coordinator.clone(),
				tx_id: part.id,
				phase,
			})
		}
		Committed | Aborted => Participant2pcActivity::Terminal,
	};
	assert_eq!(row.activity().unwrap(), participant);
	// Crash after the participant write but before recording the acknowledgement.
	assert_eq!(restart(status, vote), expected);
	validate_acknowledgement(&part, status, action, &row).unwrap();
	vote.phase = row.phase;
	assert_eq!(vote.vote_phase().unwrap().as_str(), phase.as_str());
}

fn pending() -> (Status, Vote) {
	let manifest = manifest();
	let vote = Vote {
		node_id: manifest.participants[0].node_id.clone(),
		phase: VotePhase::Pending.as_str().into(),
	};
	(state(&manifest, None, false), vote)
}

#[test]
fn commit_recovers_through_application_and_visibility() {
	let (mut status, mut vote) = pending();
	acknowledge(&status, &mut vote, Reserve, Reserved, true, false);
	acknowledge(&status, &mut vote, Prepare, Prepared, true, true);
	assert_eq!(restart(&status, &vote), Suspended(ReadyToDecide));
	status.decision = Some("COMMIT".into());
	acknowledge(&status, &mut vote, Finish, Applied, false, true);
	assert_eq!(restart(&status, &vote), Suspended(ReadyToPublishVisibility));
	status.visible = true;
	acknowledge(&status, &mut vote, Finish, Committed, false, false);
	// The final acknowledgement is durable, but Complete is not yet recorded.
	assert_eq!(restart(&status, &vote), Suspended(ReadyToComplete));
	let (step, _) = next_transition(&status, std::slice::from_ref(&vote)).unwrap();
	assert_eq!(step.phase(), "COMPLETE");
	status.complete = true;
	assert_eq!(restart(&status, &vote), Terminal);
}

#[test]
fn durable_abort_recovers_before_and_after_prepare() {
	for prepared in [false, true] {
		let (mut status, mut vote) = pending();
		acknowledge(&status, &mut vote, Reserve, Reserved, true, false);
		if prepared {
			acknowledge(&status, &mut vote, Prepare, Prepared, true, true);
			assert_eq!(restart(&status, &vote), Suspended(ReadyToDecide));
		}
		status.decision = Some("ABORT".into());
		acknowledge(&status, &mut vote, Finish, Aborted, true, false);
		assert_eq!(restart(&status, &vote), Suspended(ReadyToComplete));
		status.complete = true;
		assert_eq!(restart(&status, &vote), Terminal);
	}
}

#[test]
fn corrupt_snapshots_cannot_hide_behind_an_earlier_action_or_terminal_decision() {
	let (mut status, pending) = pending();
	let bad = Vote {
		node_id: "aidash://other".into(),
		phase: "BROKEN".into(),
	};
	assert!(status.activity(&[pending, bad.clone()]).is_err());
	status.decision = Some("COMMIT".into());
	status.visible = true;
	assert!(status.activity(&[bad]).is_err());
	let part = share(&manifest());
	for phase in ["PENDING", "BROKEN", "prepared", ""] {
		let row = LocalStatus {
			id: status.id,
			coordinator: part.coordinator.clone(),
			digest: status.digest.clone(),
			manifest: json!(part),
			phase: phase.into(),
			updated_at: status.created_at,
		};
		assert!(row.activity().is_err());
		assert!(abortable(&row).is_err());
		assert!(commit_ready(&row).is_err());
		assert!(validate_acknowledgement(&part, &status, Finish, &row).is_err());
	}
}
