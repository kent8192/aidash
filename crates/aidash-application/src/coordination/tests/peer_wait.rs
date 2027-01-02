use super::notices::{message, urgent};
use super::*;
use aidash_domain::{
	PeerWait, PeerWaitCondition as C,
	PeerWaitOutcome::{Resolved, Waiting},
	PeerWaitRefusal, PeerWaitResolution as R, RunAlertKind, RunWaitDetail,
	external_operations::ClaimHold,
	ids::ClaimGeneration,
	peer_wait::ImpossibleReason,
	refusal::WorkRefusal,
	tool::{BuiltinTool, ReceiptRefusal},
	work_claims::{Acquisition, ClaimedResource},
};

fn wait(any_of: Vec<C>) -> PeerWait {
	PeerWait {
		any_of,
		timeout_seconds: None,
	}
}
fn from(run: RunAuthority) -> C {
	C::MessageFrom { run_id: run.run_id }
}
fn reacquire(ws: &mut WorkspaceState, run: RunAuthority, now: DateTime<Utc>) -> RunAuthority {
	ws.acquire(run.task_id, run.run_id, "next", Duration::hours(1), now)
		.unwrap()
}
fn refusal(error: Error) -> PeerWaitRefusal {
	let Error::ToolRefused(cause) = error else {
		panic!("wrong error");
	};
	let ReceiptRefusal::Work(WorkRefusal::PeerWait(reason)) = *cause else {
		panic!("wrong refusal");
	};
	reason
}

#[test]
fn registration_cannot_miss_a_committed_reply_or_mention() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let original = ws.post_run(a, message("plan"), NOW).unwrap();
	let reply = ws
		.post_run(
			b,
			NewMessage {
				reply_to: Some(original.id),
				..message("ok")
			},
			NOW,
		)
		.unwrap();
	let condition = C::Reply {
		message_id: original.id,
	};
	let request: PeerWait =
		serde_json::from_value(json!({"any_of":[{"kind":"reply","message_id":original.id}]}))
			.unwrap();
	assert!(matches!(ws.peer_wait(a,request,NOW).unwrap(),
        Resolved(R::Matched{message_id:Some(id),task_seq:Some(2),..}) if id==reply.id));
	ws.post_run(
		b,
		NewMessage {
			recipient_run_ids: vec![a.run_id],
			..message("review")
		},
		NOW,
	)
	.unwrap();
	assert!(matches!(
		ws.peer_wait(a, wait(vec![C::Mention]), NOW).unwrap(),
		Resolved(R::Matched {
			task_seq: Some(3),
			..
		})
	));
	let Waiting(registered) = ws.peer_wait(a, wait(vec![condition]), NOW).unwrap() else {
		panic!()
	};
	assert_eq!(registered.deadline_at, NOW + Duration::seconds(300));
	assert_eq!(registered.registered_at_task_seq, 3);
	assert!(ws.admit(a, NOW).is_err());
	ws.post_run(
		b,
		NewMessage {
			reply_to: Some(original.id),
			..message("another")
		},
		NOW,
	)
	.unwrap();
	let state = &ws.tasks[&a.task_id];
	assert_eq!(state.runs[&a.run_id].phase, RunPhase::Ready);
	assert_eq!(state.wait_inputs[&a.run_id]["task_seq"], 4);
	reacquire(&mut ws, a, NOW);
}

#[test]
fn cycles_need_a_real_exit_and_urgent_does_not_release_a_human_wait() {
	let (mut ws, runs) = participants(4, NOW);
	let (a, b, c, human) = (runs[0], runs[1], runs[2], runs[3]);
	ws.leave(human, Leave::Wait(WaitReason::HumanQuestion), NOW)
		.unwrap();
	ws.peer_wait(a, wait(vec![from(b)]), NOW).unwrap();
	assert_eq!(
		refusal(ws.peer_wait(b, wait(vec![from(a)]), NOW).unwrap_err()),
		PeerWaitRefusal::CircularWait
	);
	assert!(matches!(
		ws.peer_wait(b, wait(vec![from(a), from(c)]), NOW).unwrap(),
		Waiting(_)
	));
	assert_eq!(
		refusal(ws.peer_wait(c, wait(vec![from(a)]), NOW).unwrap_err()),
		PeerWaitRefusal::CircularWait
	);
	let owner = ws.tenant.owner_identity_id;
	ws.post_person(
		owner,
		a.task_id,
		NewMessage {
			priority: aidash_domain::NoticePriority::Urgent,
			..message("invalid premise")
		},
		NOW,
	)
	.unwrap();
	let state = &ws.tasks[&a.task_id];
	for auth in [a, b] {
		assert_eq!(state.wait_inputs[&auth.run_id]["kind"], "urgent");
		assert_eq!(state.runs[&auth.run_id].phase, RunPhase::Ready);
	}
	assert_eq!(state.runs[&human.run_id].phase, RunPhase::WaitingForHuman);
	assert_eq!(state.pending_notices(human.run_id).unwrap().len(), 1);
}

#[test]
fn peer_wait_releases_all_claims_and_honors_arrival_order_without_slots() {
	let (mut ws, runs) = participants(4, NOW);
	let (a, b, c, d) = (runs[0], runs[1], runs[2], runs[3]);
	let resource = |key| ClaimedResource::new(a.task_id, "page", key, "v1").unwrap();
	let (claim_id, _) = ws.claim_work(a, resource("1"), NOW).unwrap();
	ws.claim_work(a, resource("2"), NOW).unwrap();
	let condition = C::ClaimReleased {
		claim_id,
		claim_generation: None,
	};
	for peer in [b, c] {
		assert!(matches!(
			ws.peer_wait(peer, wait(vec![condition.clone()]), NOW)
				.unwrap(),
			Waiting(_)
		));
	}
	ws.peer_wait(a, wait(vec![C::Elapsed { seconds: 1 }]), NOW)
		.unwrap();
	let state = &ws.tasks[&a.task_id];
	assert!(state.claims.iter().all(|claim| !claim.is_live(NOW)));
	assert_eq!(state.claims[0].waiting_run_ids, [b.run_id, c.run_id]);
	assert_eq!(state.wait_inputs[&b.run_id]["claim_generation"], 1);
	assert!(matches!(
		ws.peer_wait(d, wait(vec![condition]), NOW).unwrap(),
		Resolved(R::Matched {
			claim_generation: Some(ClaimGeneration::FIRST),
			..
		})
	));
	let now = NOW + Duration::seconds(1);
	let a = reacquire(&mut ws, a, now);
	let c = reacquire(&mut ws, c, now);
	for run in [a, c] {
		assert_eq!(
			ws.claim_work(run, resource("1"), now).unwrap().1,
			Acquisition::Waiting
		);
	}
	ws.stop_run(a.task_id, b.run_id, ws.tenant.owner_identity_id, now)
		.unwrap();
	let (_, Acquisition::Granted(generation)) = ws.claim_work(c, resource("1"), now).unwrap()
	else {
		panic!()
	};
	assert_eq!(generation.get(), 2);
	ws.release_claim(
		c,
		ClaimHold {
			claim_id,
			claim_generation: generation,
		},
		now,
	)
	.unwrap();
}

#[test]
fn claim_expiry_and_elapsed_time_are_independent_exits_and_wake_from_zero() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let resource = ClaimedResource::new(a.task_id, "page", "1", "v1").unwrap();
	let (claim_id, _) = ws.claim_work(a, resource.clone(), NOW).unwrap();
	let request = PeerWait {
		any_of: vec![C::ClaimReleased {
			claim_id,
			claim_generation: Some(ClaimGeneration::FIRST),
		}],
		timeout_seconds: Some(1800),
	};
	ws.peer_wait(b, request, NOW).unwrap();
	assert_eq!(ws.earliest_deadline(), Some(NOW + Duration::minutes(5)));
	let later = NOW + Duration::minutes(5);
	assert_eq!(ws.actionable_units(later).unwrap().released_waits, 1);
	let b = reacquire(&mut ws, b, later);
	let (_, Acquisition::Granted(generation)) = ws.claim_work(b, resource, later).unwrap() else {
		panic!()
	};
	ws.release_claim(
		b,
		ClaimHold {
			claim_id,
			claim_generation: generation,
		},
		later,
	)
	.unwrap();
	let request = wait(vec![C::Mention, C::Elapsed { seconds: 5 }]);
	ws.peer_wait(a, request, later).unwrap();
	ws.peer_wait(b, wait(vec![C::Mention, C::Elapsed { seconds: 10 }]), later)
		.unwrap();
	assert_eq!(ws.earliest_deadline(), Some(later + Duration::seconds(5)));
	assert_eq!(ws.actionable_units(later).unwrap().released_waits, 0);
	let now = later + Duration::seconds(5);
	assert_eq!(ws.actionable_units(now).unwrap().released_waits, 1);
	assert_eq!(
		ws.earliest_deadline_after(now),
		Some(later + Duration::seconds(10))
	);
	let resumed = ws
		.acquire_next("timer", Duration::minutes(1), now)
		.unwrap()
		.unwrap();
	assert_eq!(resumed.run_id, a.run_id);
	assert_eq!(
		ws.tasks[&a.task_id].wait_inputs[&a.run_id]["kind"],
		"matched"
	);
}

#[test]
fn timeouts_carry_stalls_but_never_consume_a_review() {
	let (mut ws, runs) = participants(2, NOW);
	let (mut a, b) = (runs[0], runs[1]);
	let mut now = NOW + Duration::minutes(15);
	assert_eq!(
		ws.detect_stall(a.task_id, a.run_id, now).unwrap(),
		Stall::Warn
	);
	let mut request = wait(vec![from(b), C::Mention]);
	for seconds in [0, 1801] {
		request.timeout_seconds = Some(seconds);
		assert_eq!(
			refusal(ws.peer_wait(a, request.clone(), now).unwrap_err()),
			PeerWaitRefusal::InvalidConditions
		);
	}
	for seconds in [400, 3, 2] {
		request.timeout_seconds = Some(seconds);
		request.any_of.reverse();
		ws.peer_wait(a, request.clone(), now).unwrap();
		if seconds == 400 {
			let before = now + Duration::minutes(6);
			assert_eq!(
				ws.wait_details(a.task_id, before).unwrap()[&a.run_id],
				RunWaitDetail::PeerWait
			);
			let owner = ws.tenant.owner_identity_id;
			assert!(
				!ws.run_alerts(owner, before)
					.unwrap()
					.iter()
					.any(|alert| alert.run_id == a.run_id
						&& alert.kind == RunAlertKind::WaitingOverdue)
			);
		}
		now += Duration::seconds(seconds.into());
		a = reacquire(&mut ws, a, now);
		let state = &ws.tasks[&a.task_id];
		let run = &state.runs[&a.run_id];
		assert_eq!(state.wait_inputs[&a.run_id]["kind"], "timed_out");
		assert_eq!(run.stall_warned_at, Some(now));
		assert_eq!(run.last_progress_at, now - Duration::minutes(15));
		assert_eq!(run.stall(now + Duration::minutes(10)), Stall::Reclaim);
	}
	request.any_of.push(C::Mention);
	request.timeout_seconds = None;
	assert_eq!(
		refusal(ws.peer_wait(a, request.clone(), now).unwrap_err()),
		PeerWaitRefusal::RepeatedTimeoutWithoutProgress
	);
	assert_eq!(ws.tasks[&a.task_id].task.all_retired_review_rounds, 0);
	ws.task_mut(a.task_id)
		.unwrap()
		.runs
		.get_mut(&a.run_id)
		.unwrap()
		.progressed(&a, now)
		.unwrap();
	assert!(matches!(ws.peer_wait(a, request, now).unwrap(), Waiting(_)));
}

#[test]
fn participant_list_and_waits_observe_only_published_versions_and_remaining_peers() {
	let (mut ws, runs) = participants(3, NOW);
	let (a, b, c) = (runs[0], runs[1], runs[2]);
	let owner = ws.tenant.owner_identity_id;
	let artifact_id = Uuid::new_v4().into();
	let published = ws
		.publish(
			b,
			NewArtifact {
				id: artifact_id,
				name: "report".into(),
				sha256: "1".repeat(64),
				size_bytes: 3,
				storage_key: "private-key".into(),
				media_type: "text/plain".into(),
				input_version: None,
				completed_range: None,
				files_manifest: None,
			},
			None,
			NOW,
		)
		.unwrap();
	ws.post_run(
		b,
		NewMessage {
			board_kind: Some(BoardEntryKind::Announcement),
			..message("Checking")
		},
		NOW,
	)
	.unwrap();
	ws.post_run(b, message("private aside"), NOW).unwrap();
	let list = ws.participant_list(a, NOW).unwrap();
	let item = list.iter().find(|p| p.run_id == b.run_id).unwrap();
	assert_eq!(item.agent_name, "Reader");
	assert_eq!(item.published_artifacts[0].reference, published.reference());
	assert_eq!(item.announced_work, ["Checking"]);
	let serialized = serde_json::to_string(&item).unwrap();
	for secret in [
		"private aside",
		"Check the pages.",
		"private-key",
		"context_state",
		"scratch_checkpoint_id",
	] {
		assert!(!serialized.contains(secret));
	}
	let artifact = C::Artifact {
		artifact_id,
		minimum_version: 1,
	};
	assert!(matches!(
		ws.peer_wait(a, wait(vec![artifact.clone()]), NOW).unwrap(),
		Resolved(R::Matched {
			artifact_version: Some(1),
			..
		})
	));
	ws.withdraw_artifact(a.task_id, owner, published.reference(), NOW)
		.unwrap();
	assert!(
		ws.participant_list(a, NOW)
			.unwrap()
			.iter()
			.all(|p| p.published_artifacts.is_empty())
	);
	let missing = C::Reply {
		message_id: Uuid::new_v4().into(),
	};
	let Waiting(reg) = ws
		.peer_wait(a, wait(vec![artifact, missing, from(c)]), NOW)
		.unwrap()
	else {
		panic!()
	};
	assert_eq!(reg.impossible.len(), 2);
	assert!(
		reg.impossible
			.iter()
			.any(|v| v.reason == ImpossibleReason::ArtifactWithdrawn)
	);
	ws.leave(c, Leave::Retire, NOW).unwrap();
	assert_eq!(
		ws.tasks[&a.task_id].wait_inputs[&a.run_id]["kind"],
		"impossible"
	);
	for tool in [BuiltinTool::ParticipantList, BuiltinTool::PeerWait] {
		assert!(tool.available_to(RunKind::Participant));
		assert!(!tool.available_to(RunKind::Dreaming));
		assert!(!tool.available_to(RunKind::GoalJudge));
	}
}

#[test]
fn alert_needs_blocked_progress_and_delivery_does_not_erase_stall_evidence() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let owner = ws.tenant.owner_identity_id;
	let warned = NOW + Duration::minutes(15);
	ws.detect_stall(a.task_id, a.run_id, warned).unwrap();
	ws.post_run(b, urgent(a.run_id, "premise"), warned).unwrap();
	let later = warned + Duration::minutes(5);
	let blocked = |ws: &WorkspaceState| {
		ws.run_alerts(owner, later)
			.unwrap()
			.iter()
			.any(|r| r.kind == RunAlertKind::NoticeDeliveryBlocked && r.run_id == a.run_id)
	};
	assert!(blocked(&ws));
	ws.turn(a, later).unwrap();
	assert!(!blocked(&ws));
	let run = &ws.tasks[&a.task_id].runs[&a.run_id];
	assert_eq!(run.stall_warned_at, Some(warned));
	assert_eq!(run.last_progress_at, NOW);
}
