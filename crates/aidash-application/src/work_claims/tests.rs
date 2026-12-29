use super::*;
use crate::test_support::participants;
use aidash_domain::task::Leave;
use chrono::Duration;

fn claim(state: &mut WorkspaceState, auth: RunAuthority, now: DateTime<Utc>) -> Option<ClaimHold> {
	let resource = ClaimedResource::new(auth.task_id, "book", "invoice", "input-v1").unwrap();
	let (claim_id, grant) = state.claim_work(auth, resource, now).unwrap();
	match grant {
		Acquisition::Granted(claim_generation) | Acquisition::Held(claim_generation) => {
			Some(ClaimHold {
				claim_id,
				claim_generation,
			})
		}
		Acquisition::Waiting => None,
	}
}

fn pages(from: u64, through: u64) -> CompletedRange {
	CompletedRange::new("page", from, through).unwrap()
}

fn draft(name: &str) -> NewArtifact {
	NewArtifact {
		id: Uuid::new_v4().into(),
		name: name.into(),
		sha256: "a".repeat(64),
		size_bytes: 20,
		storage_key: "published/chapter".into(),
		media_type: "text/plain".into(),
		input_version: None,
		completed_range: Some(pages(1, 25)),
		files_manifest: None,
	}
}

#[test]
fn a_restart_keeps_the_deadline_and_a_peer_continues_only_unpublished_units() {
	let start = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(2, start);
	let (original, peer) = (runs[0], runs[1]);
	let hold = claim(&mut state, original, start).unwrap();
	let at = |minutes| start + Duration::minutes(minutes);
	let mut auth = original;
	for minute in [4, 8, 12, 16, 20, 24] {
		state
			.renew_claim(
				auth,
				hold,
				ClaimProgress::Count {
					observed_at: at(minute),
					unit: "page",
					through: minute as u64,
				},
				at(minute),
			)
			.unwrap();
		if minute == 12 {
			state.leave(auth, Leave::Yield, at(minute)).unwrap();
			auth = state
				.acquire(
					auth.task_id,
					auth.run_id,
					"new-worker",
					Duration::hours(1),
					at(minute),
				)
				.unwrap();
			assert_eq!(claim(&mut state, auth, at(minute)), Some(hold));
			assert!(
				state
					.publish(original, draft("stale"), Some(hold), at(minute))
					.is_err()
			);
		}
	}
	let published = state
		.publish(auth, draft("part"), Some(hold), at(25))
		.unwrap();
	let renewal = state
		.renew_claim(
			auth,
			hold,
			ClaimProgress::Published(published.reference()),
			at(28),
		)
		.unwrap();
	assert_eq!(renewal.expires_at, at(30));
	assert_eq!(claim(&mut state, peer, at(29)), None);
	assert_eq!(claim(&mut state, auth, at(30)), None);
	let next = claim(&mut state, peer, at(30)).unwrap();
	assert_eq!(next.claim_id, hold.claim_id);
	assert_eq!(next.claim_generation.get(), 2);
	assert!(
		state
			.publish(auth, draft("late"), Some(hold), at(30))
			.is_err()
	);
	assert_eq!(
		state.handover(peer, next, &pages(1, 45), at(30)).unwrap(),
		Handover {
			published: vec![published.reference()],
			remaining: vec![pages(26, 45)],
		}
	);
}

#[test]
fn a_renamed_result_and_a_repeated_test_or_counter_cannot_buy_time() {
	let start = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(2, start);
	let auth = runs[0];
	let held = claim(&mut state, auth, start).unwrap();
	let at = |seconds| start + Duration::seconds(seconds);
	let result = state
		.publish(auth, draft("first"), Some(held), at(1))
		.unwrap();
	state
		.renew_claim(
			auth,
			held,
			ClaimProgress::Published(result.reference()),
			at(2),
		)
		.unwrap();
	let duplicate = state
		.publish(auth, draft("copy"), Some(held), at(3))
		.unwrap();
	assert!(
		state
			.renew_claim(
				auth,
				held,
				ClaimProgress::Published(duplicate.reference()),
				at(4)
			)
			.is_err()
	);
	let test = |time| ClaimProgress::Test {
		observed_at: at(time),
		command: "test",
		exit_code: 0,
		output: b"passed",
	};
	state.renew_claim(auth, held, test(5), at(5)).unwrap();
	assert!(state.renew_claim(auth, held, test(6), at(6)).is_err());
	let count = |n| ClaimProgress::Count {
		observed_at: at(7),
		unit: "page",
		through: n,
	};
	assert!(state.renew_claim(auth, held, count(20), at(7)).is_err());
	state.renew_claim(auth, held, count(29), at(7)).unwrap();
	let smaller = ClaimProgress::Count {
		observed_at: at(9),
		unit: "page",
		through: 28,
	};
	assert!(state.renew_claim(auth, held, smaller, at(9)).is_err());
	let expired = ClaimProgress::Count {
		observed_at: at(307),
		unit: "page",
		through: 30,
	};
	assert!(state.renew_claim(auth, held, expired, at(307)).is_err());
	let successor = claim(&mut state, runs[1], at(307)).unwrap();
	assert_eq!(successor.claim_generation.get(), 2);
	let late = NewArtifact {
		id: result.id,
		input_version: result.input_version,
		..draft("late")
	};
	assert!(state.publish(auth, late, None, at(307)).is_err());
	state.release_claim(runs[1], successor, at(308)).unwrap();
	assert_eq!(
		claim(&mut state, auth, at(308))
			.unwrap()
			.claim_generation
			.get(),
		3
	);
}
