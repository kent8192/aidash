//! ADR 0286: Work Claims.
use crate::fixtures::*;
use aidash_domain::artifact::Artifact;
use aidash_domain::ids::{ClaimGeneration, RunId};
use aidash_domain::message::{BoardEntryKind, Message, NewMessage, board};
use aidash_domain::refusal::WorkRefusal;
use aidash_domain::task::{Actor, RunAuthority, RunKind, RunRefusal, TaskRun};
use aidash_domain::work_claims::{
	Acquisition, ClaimRefusal, ClaimState, ClaimedResource, Progress, WorkClaim, WorkClaimRenewal,
};
use aidash_domain::{Error, Result};

const HOLDER: u128 = 1;
const PEER: u128 = 2;

fn everyone(_: RunId) -> bool {
	true
}

fn page(key: &str) -> ClaimedResource {
	ClaimedResource::new(task().id, "page", key, "book@1").unwrap()
}

/// Run `n` as its Worker holds it at `minute`.
fn run_at(n: u128, minute: i64) -> (TaskRun, RunAuthority) {
	working(&task(), n, at(minute))
}

fn granted(key: &str) -> WorkClaim {
	let (holder, authority) = run_at(HOLDER, 0);
	WorkClaim::grant(id(0x60), page(key), &holder, &authority, at(0)).unwrap()
}

fn ask(claim: &mut WorkClaim, n: u128, minute: i64) -> Acquisition {
	let (run, authority) = run_at(n, minute);
	claim
		.acquire(&run, &authority, everyone, at(minute))
		.unwrap()
}

fn renew(
	claim: &mut WorkClaim,
	n: u128,
	generation: ClaimGeneration,
	progress: &Progress,
	earned: &[WorkClaimRenewal],
	minute: i64,
) -> Result<WorkClaimRenewal> {
	let (run, authority) = run_at(n, minute);
	claim.renew((&run, &authority), generation, progress, earned, at(minute))
}

fn count(claim: &WorkClaim, through: u64) -> Progress {
	Progress::from_count(claim, "page", through, &[])
		.unwrap()
		.unwrap()
}

/// Kill the holder before renewal, with no cleanup running: a peer takes over and the former
/// holder cannot commit.
#[test]
fn work_claim_crash_expiry_without_cleanup_and_stale_fence() {
	let mut claim = granted("123");
	let first = claim.claim_generation;
	assert_eq!(ask(&mut claim, PEER, 4), Acquisition::Waiting);
	assert!(claim.authorizes(id(HOLDER), first, at(4)).is_ok());

	// Nothing ran between here and there: the clock alone ends the grant.
	assert_eq!(
		claim.authorizes(id(HOLDER), first, at(5)),
		Err(ClaimRefusal::Expired)
	);
	let Acquisition::Granted(second) = ask(&mut claim, PEER, 5) else {
		panic!("an expired claim is free at once")
	};
	assert!(second > first);

	let task = task();
	let (former, authority) = working(&task, HOLDER, at(5));
	let late = Artifact::publish(
		pages(0x30, 123, 123),
		None,
		&task,
		&former,
		&authority,
		Some((&claim, first)),
		at(5),
	);
	assert!(
		late.is_err(),
		"a delayed result cannot replace a successor's"
	);
}

/// Renewals with progress never pass the original 30 minutes, whatever restarts, and a waiting
/// peer goes on from the published units of a 45-minute job.
#[test]
fn work_claim_30m_hard_cap_and_45m_artifact_unit_handoff() {
	let task = task();
	let mut claim = granted("1-45");
	let generation = claim.claim_generation;
	let (mut holder, authority) = working(&task, HOLDER, at(0));
	let mut earned = Vec::new();
	let mut published = Vec::new();
	// One page a minute, published every four and counted in between.
	for block in 0..6_u64 {
		let now = at(4 * (block as i64 + 1));
		kept_alive(&mut holder, &authority, now);
		let unit = Artifact::publish(
			pages(0x300 + u128::from(block), 4 * block + 1, 4 * block + 4),
			None,
			&task,
			&holder,
			&authority,
			Some((&claim, generation)),
			now,
		)
		.unwrap();
		let progress = Progress::from_artifact(&claim, &unit).unwrap();
		published.push(unit);
		earned.push(
			claim
				.renew((&holder, &authority), generation, &progress, &earned, now)
				.unwrap(),
		);
		// A restart reads the claim back from its row.
		claim = serde_json::from_value(serde_json::to_value(&claim).unwrap()).unwrap();
	}
	assert_eq!(ask(&mut claim, PEER, 28), Acquisition::Waiting);
	let counted = count(&claim, 28);
	earned.push(renew(&mut claim, HOLDER, generation, &counted, &earned, 28).unwrap());
	assert_eq!(claim.expires_at, at(30));
	let counted = count(&claim, 29);
	assert_eq!(
		refusal(renew(&mut claim, HOLDER, generation, &counted, &earned, 29).unwrap_err()),
		ClaimRefusal::AtHardCap.into()
	);

	assert_eq!(
		claim.authorizes(id(HOLDER), generation, at(30)),
		Err(ClaimRefusal::Expired)
	);
	// The former holder is first to ask, and still the peer that waited gets it.
	assert_eq!(ask(&mut claim, HOLDER, 30), Acquisition::Waiting);
	assert!(matches!(ask(&mut claim, PEER, 30), Acquisition::Granted(_)));

	// Pages 25 to 28 were counted and never published, so they are done again; 1 to 24 are not.
	let whole = pages(0x3FF, 1, 45).completed_range.unwrap();
	let open = whole.remaining("book@1", &published);
	assert_eq!(open.len(), 1);
	assert_eq!((open[0].from(), open[0].through()), (25, 45));
	assert!(
		whole.remaining("book@2", &published)[0].from() == 1,
		"another input is other work"
	);
	// A count starts over with the successor, from what was published.
	let successor = claim.claim_generation;
	assert!(
		Progress::from_count(&claim, "page", 24, &published)
			.unwrap()
			.is_none()
	);
	assert_eq!(
		refusal(renew(&mut claim, PEER, successor, &counted, &earned, 31).unwrap_err()),
		ClaimRefusal::NoNewProgress.into()
	);
	let counted = count(&claim, 25);
	assert!(renew(&mut claim, PEER, successor, &counted, &earned, 31).is_ok());
}

/// The same progress twice earns one renewal; a newly processed range earns another.
#[test]
fn work_claim_duplicate_vs_new_verifiable_progress_renewal() {
	let task = task();
	let mut claim = granted("123");
	let generation = claim.claim_generation;
	let (holder, authority) = working(&task, HOLDER, at(0));
	let mut earned = Vec::new();
	let mut renew = |claim: &mut WorkClaim, progress: Progress, minute| {
		let renewed = renew(claim, HOLDER, generation, &progress, &earned, minute);
		earned.push(renewed.map_err(refusal)?);
		Ok(claim.expires_at)
	};
	let nothing_new = Err(WorkRefusal::from(ClaimRefusal::NoNewProgress));

	let mut draft = new_artifact(0x30, "draft");
	draft.input_version = Some("book@1".into());
	let draft = publish(draft, None, &task, (&holder, &authority), at(1));
	let mut foreign = draft.clone();
	foreign.workspace_id = id(0xfe);
	assert_eq!(Progress::from_artifact(&claim, &foreign), None);
	let progress = Progress::from_artifact(&claim, &draft).unwrap();
	assert_eq!(renew(&mut claim, progress.clone(), 1).unwrap(), at(6));
	assert_eq!(renew(&mut claim, progress, 1), nothing_new);

	// The same bytes under another name are the same progress.
	let mut renamed = new_artifact(0x31, "draft");
	renamed.name = "final.md".into();
	renamed.sha256 = renamed.sha256.strip_prefix("sha256:").unwrap().to_owned();
	renamed.input_version = Some("book@1".into());
	let renamed = publish(renamed, None, &task, (&holder, &authority), at(1));
	let again = Progress::from_artifact(&claim, &renamed).unwrap();
	assert_eq!(renew(&mut claim, again, 1), nothing_new);

	let grant = claim.clone();
	let tests = |output: &str| Progress::from_test(&grant, "cargo test", 1, output.as_bytes());
	assert!(renew(&mut claim, tests("3 failed"), 2).is_ok());
	assert_eq!(renew(&mut claim, tests("3 failed"), 3), nothing_new);
	assert!(renew(&mut claim, tests("1 failed"), 3).is_ok());

	let ten = count(&claim, 10);
	assert!(renew(&mut claim, ten.clone(), 4).is_ok());
	assert_eq!(renew(&mut claim, ten, 5), nothing_new);
	let back = count(&claim, 9);
	assert_eq!(renew(&mut claim, back, 5), nothing_new);
	let eleven = count(&claim, 11);
	assert_eq!(renew(&mut claim, eleven, 5).unwrap(), at(10));

	// What a peer published, or what is about another input, is not this holder's progress.
	let (peer, peers) = working(&task, PEER, at(1));
	let mut other = new_artifact(0x32, "peer");
	other.input_version = Some("book@1".into());
	let other = publish(other, None, &task, (&peer, &peers), at(1));
	assert_eq!(Progress::from_artifact(&claim, &other), None);
	let unrelated = publish(
		new_artifact(0x33, "notes"),
		None,
		&task,
		(&holder, &authority),
		at(1),
	);
	assert_eq!(Progress::from_artifact(&claim, &unrelated), None);
}

#[test]
fn an_expired_grant_cannot_be_extended_even_with_fresh_progress() {
	let mut claim = granted("123");
	let progress = count(&claim, 1);
	let first = claim.claim_generation;
	assert_eq!(
		refusal(renew(&mut claim, HOLDER, first, &progress, &[], 5).unwrap_err()),
		ClaimRefusal::Expired.into()
	);
}

/// Exclusive work belongs to the participants of its Task. A Goal judge, a Run of another Task and
/// a Worker that lost its lease neither take a claim nor keep one alive.
#[test]
fn only_a_participant_at_work_takes_or_keeps_a_claim() {
	let task = task();
	let mut other = task.clone();
	other.id = id(0x21);
	let progress = count(&granted("123"), 1);
	let judge = working_as(&task, 0xF0, RunKind::GoalJudge, at(1));
	let stranger = working(&other, 3, at(1));
	let (mut holder, stale) = run_at(HOLDER, 0);
	holder.acquire("worker-2", LEASE, at(2)).unwrap();
	for ((run, authority), expected) in [
		(judge, RunRefusal::NotAParticipant),
		(stranger, RunRefusal::NotAParticipant),
		((holder, stale), RunRefusal::Superseded),
	] {
		let mut claim = granted("123");
		let first = claim.claim_generation;
		let by = (&run, &authority);
		let refused = [
			WorkClaim::grant(id(0x61), page("124"), by.0, by.1, at(2)).map(drop),
			claim.acquire(by.0, by.1, everyone, at(2)).map(drop),
			claim.renew(by, first, &progress, &[], at(2)).map(drop),
			claim.release(by.0, by.1, first, at(2)),
		];
		for refused in refused {
			assert_eq!(refusal(refused.unwrap_err()), expected.clone().into());
		}
		assert_eq!(claim, granted("123"), "nothing about the claim has changed");
	}
}

#[test]
fn a_released_claim_is_free_and_a_peer_that_is_gone_holds_nobody_up() {
	let mut claim = granted("123");
	assert_eq!(
		ask(&mut claim, HOLDER, 1),
		Acquisition::Held(ClaimGeneration::FIRST),
		"asking again gives no more time"
	);
	assert_eq!(claim.expires_at, at(5));
	ask(&mut claim, PEER, 1);
	let (holder, authority) = run_at(HOLDER, 2);
	claim
		.release(&holder, &authority, ClaimGeneration::FIRST, at(2))
		.unwrap();
	assert_eq!(claim.state(at(2)), ClaimState::Free);

	// The peer that waited has crashed: the next one that asks gets it.
	let is_at_work = |run: RunId| run != id(PEER);
	assert!(matches!(
		claim
			.acquire(&holder, &authority, is_at_work, at(2))
			.unwrap(),
		Acquisition::Granted(_)
	));
	claim.forget(id(HOLDER), at(3));
	assert_eq!(claim.state(at(3)), ClaimState::Free);
}

/// Two Runs that look into the same open question both report what they find.
#[test]
fn exploring_the_same_question_needs_no_claim() {
	let task = task();
	let mut posted = Vec::new();
	for n in [HOLDER, PEER] {
		let (run, authority) = working(&task, n, at(0));
		for (offset, kind) in [
			(0, BoardEntryKind::Announcement),
			(1, BoardEntryKind::Finding),
		] {
			let message = NewMessage {
				recipient_run_ids: vec![],
				priority: Default::default(),
				reason: None,
				task_seq: 0,
				id: id(0x400 + 2 * n + offset),
				reply_to: None,
				board_kind: Some(kind),
				body: "Better ways to read the scans".into(),
				artifact_refs: vec![],
			};
			posted.push(
				Message::post(
					message,
					Actor::Run(&run, &authority),
					&task,
					None,
					&[],
					at(1),
				)
				.unwrap(),
			);
		}
	}
	assert_eq!(board(&posted, &[], &[], at(1)).len(), 4);
}

/// The Board is a view: a claim's entry changes with the claim, and nobody can post one.
#[test]
fn the_board_shows_who_holds_a_claim_now() {
	let task = task();
	let mut claim = granted("123");
	let entry = Message::of_claim(id(0x40), &task, &claim);
	let holder_at = |claim: &WorkClaim, minute| {
		let shown = board(
			std::slice::from_ref(&entry),
			std::slice::from_ref(claim),
			&[],
			at(minute),
		);
		match shown[0].claim {
			Some(ClaimState::Held { holder_run_id, .. }) => Some(holder_run_id),
			Some(ClaimState::Free) => None,
			None => panic!("the entry is about a claim"),
		}
	};
	assert_eq!(holder_at(&claim, 1), Some(id(HOLDER)));
	assert_eq!(holder_at(&claim, 5), None);
	ask(&mut claim, PEER, 5);
	assert_eq!(holder_at(&claim, 6), Some(id(PEER)));

	let (run, authority) = working(&task, HOLDER, at(0));
	let forged = Message::post(
		NewMessage {
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: id(0x41),
			reply_to: None,
			board_kind: Some(BoardEntryKind::Claim),
			body: "I hold page 123.".into(),
			artifact_refs: vec![],
		},
		Actor::Run(&run, &authority),
		&task,
		None,
		&[],
		at(1),
	);
	assert!(matches!(forged, Err(Error::ToolRefused(_))));
}
