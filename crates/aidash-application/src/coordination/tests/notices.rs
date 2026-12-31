use super::*;
use aidash_domain::{
	NoticeDeliveryState,
	NoticePriority::{High, Normal, Urgent},
	TurnNoticeBudget,
	message::{Author, MessageRefusal},
	notice::NoticeException,
	refusal::WorkRefusal,
	tool::ReceiptRefusal,
};

pub(super) fn message(body: &str) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		recipient_run_ids: vec![],
		priority: Normal,
		reason: None,
		task_seq: 999,
		reply_to: None,
		board_kind: None,
		body: body.into(),
		artifact_refs: vec![],
	}
}

pub(super) fn urgent(run: RunId, body: &str) -> NewMessage {
	NewMessage {
		recipient_run_ids: vec![run],
		priority: Urgent,
		reason: Some("duplicate work".into()),
		..message(body)
	}
}

fn refused(result: Result<Message>) -> MessageRefusal {
	let Error::ToolRefused(error) = result.unwrap_err() else {
		panic!("expected message refusal");
	};
	let ReceiptRefusal::Work(WorkRefusal::Message(reason)) = *error else {
		panic!("wrong refusal");
	};
	reason
}

#[test]
fn explicit_recipients_only_and_never_a_replacement() {
	let (mut ws, runs) = participants(3, NOW);
	let (a, b, c) = (runs[0], runs[1], runs[2]);
	let body = format!("Quoted @{}", c.run_id);
	let mut request = message(&body);
	request.board_kind = Some(BoardEntryKind::Question);
	request.recipient_run_ids = vec![b.run_id, b.run_id];
	let committed = ws.post_run(a, request.clone(), NOW).unwrap();
	assert_eq!(committed.task_seq, 1);
	assert_eq!(committed.recipient_run_ids, [b.run_id]);
	assert!(ws.has_retirement_blocking_news(b, NOW).unwrap());
	assert!(!ws.has_retirement_blocking_news(c, NOW).unwrap());
	let indirect = ws.turn(c, NOW).unwrap().unwrap();
	assert!(indirect.notices.is_empty());
	assert_eq!(indirect.board.unwrap().latest_question_ids, [committed.id]);
	let direct = ws.turn(b, NOW).unwrap().unwrap();
	assert_eq!(direct.notices[0].priority, High);
	assert!(direct.board.is_none());
	let owner = ws.tenant.owner_identity_id;
	let next = ws.redo_run(a.task_id, b.run_id, owner, NOW).unwrap();
	request.id = Uuid::new_v4().into();
	assert_eq!(
		refused(ws.post_run(a, request.clone(), NOW)),
		MessageRefusal::RecipientLeft { run_id: b.run_id }
	);
	assert!(
		ws.tasks[&a.task_id]
			.pending_notices(next)
			.unwrap()
			.is_empty()
	);
	let unknown = Uuid::new_v4().into();
	request.recipient_run_ids = vec![c.run_id, unknown];
	assert_eq!(
		refused(ws.post_run(a, request.clone(), NOW)),
		MessageRefusal::RecipientNotParticipant { run_id: unknown }
	);
	request.recipient_run_ids = vec![a.run_id];
	assert_eq!(
		refused(ws.post_run(a, request, NOW)),
		MessageRefusal::SelfRecipient
	);
	assert_eq!(ws.tasks[&a.task_id].messages.len(), 1);
}

#[test]
fn a_burst_of_open_questions_is_linear_and_allows_retirement() {
	let (mut ws, runs) = participants(1024, NOW);
	let mut ids = Vec::new();
	for auth in &runs {
		let request = NewMessage {
			board_kind: Some(BoardEntryKind::Question),
			..message("What changed?")
		};
		ids.push(ws.post_run(*auth, request, NOW).unwrap().id);
	}
	let first = runs[0];
	let state = &ws.tasks[&first.task_id];
	assert_eq!(state.messages.len(), 1024);
	assert!(
		state
			.inboxes
			.values()
			.all(|i| i.unread.is_empty() && i.exceptions.is_empty())
	);
	let summary = ws.turn(first, NOW).unwrap().unwrap().board.unwrap();
	assert_eq!(summary.by_kind[&BoardEntryKind::Question], 1023);
	assert_eq!(
		summary.latest_question_ids,
		ids.iter().rev().take(10).copied().collect::<Vec<_>>()
	);
	assert!(ws.turn(first, NOW).unwrap().is_none());
	assert!(ws.retire_naturally(runs[1], NOW).unwrap());
}

#[test]
fn only_a_direct_reply_holds_the_lease_and_explicit_retirement_wins() {
	let (mut ws, runs) = participants(3, NOW);
	let (a, b, c) = (runs[0], runs[1], runs[2]);
	let original = ws.post_run(a, message("ready"), NOW).unwrap();
	ws.post_run(
		b,
		NewMessage {
			reply_to: Some(original.id),
			board_kind: Some(BoardEntryKind::Question),
			..message("why?")
		},
		NOW,
	)
	.unwrap();
	assert!(ws.retire_naturally(c, NOW).unwrap());
	assert!(!ws.retire_naturally(a, NOW).unwrap());
	ws.leave(a, Leave::Retire, NOW).unwrap();
	assert_eq!(
		ws.tasks[&a.task_id].runs[&a.run_id].phase,
		RunPhase::Retired
	);
}

#[test]
fn sender_window_and_receiver_shield_require_actual_completion_across_recovery() {
	let (mut ws, runs) = participants(3, NOW);
	let (a, b, c) = (runs[0], runs[1], runs[2]);
	let person = crate::test_support::add_person(&mut ws, aidash_domain::TenantRole::Member, NOW);
	let wide = NewMessage {
		priority: Urgent,
		..message("all hands")
	};
	assert_eq!(
		refused(ws.post_person(person, a.task_id, wide, NOW)),
		MessageRefusal::UrgentRequiresSingleRecipient
	);
	let hidden = NewMessage {
		reply_to: Some(ws.post_run(c, message("my update"), NOW).unwrap().id),
		..urgent(b.run_id, "two targets")
	};
	assert_eq!(
		refused(ws.post_run(a, hidden, NOW)),
		MessageRefusal::UrgentRequiresSingleRecipient
	);
	let mut bad = urgent(b.run_id, "missing reason");
	bad.reason = Some("   ".into());
	assert_eq!(
		refused(ws.post_run(a, bad, NOW)),
		MessageRefusal::UrgentRequiresReason
	);
	for ids in [vec![], vec![b.run_id, c.run_id]] {
		let mut request = urgent(b.run_id, "too many");
		request.recipient_run_ids = ids;
		assert_eq!(
			refused(ws.post_run(a, request, NOW)),
			MessageRefusal::UrgentRequiresSingleRecipient
		);
	}
	ws.post_run(a, urgent(b.run_id, "stop"), NOW).unwrap();
	let notice = ws.next_urgent(b, NOW).unwrap().unwrap();
	assert!(ws.note_urgent_interruption(b, notice.id, NOW).unwrap());
	assert!(!ws.note_urgent_interruption(b, notice.id, NOW).unwrap());
	ws.post_run(a, urgent(c.run_id, "sender excess"), NOW)
		.unwrap();
	assert_eq!(
		ws.read_notices(c, &[], 0, 1, NOW).unwrap()[0].delivery_state,
		NoticeDeliveryState::Downgraded
	);
	let saved = serde_json::to_vec(&ws.tasks[&a.task_id].inboxes[&b.run_id]).unwrap();
	ws.task_mut(a.task_id)
		.unwrap()
		.inboxes
		.insert(b.run_id, serde_json::from_slice(&saved).unwrap());
	for (peer, seconds) in [(c, 1), (a, 30), (c, 61)] {
		let at = NOW + Duration::seconds(seconds);
		ws.post_run(peer, urgent(b.run_id, &format!("new {seconds}")), at)
			.unwrap();
		assert!(ws.next_urgent(b, at).unwrap().is_none());
		assert_eq!(
			ws.read_notices(b, &[], 0, 10, at)
				.unwrap()
				.last()
				.unwrap()
				.priority,
			High
		);
	}
	let at = NOW + Duration::seconds(90);
	ws.note_inference_completed(b, at).unwrap();
	ws.post_run(a, urgent(b.run_id, "after completion"), at)
		.unwrap();
	let another = ws.next_urgent(b, at).unwrap().unwrap();
	assert!(ws.note_urgent_interruption(b, another.id, at).unwrap());
	ws.note_inference_completed(b, at).unwrap();
	ws.post_run(c, urgent(b.run_id, "too soon"), at + Duration::seconds(1))
		.unwrap();
	assert!(
		ws.next_urgent(b, at + Duration::seconds(1))
			.unwrap()
			.is_none()
	);
	let state = &ws.tasks[&a.task_id];
	assert_eq!(state.runs[&b.run_id].last_progress_at, NOW);
}

#[test]
fn presentation_out_of_order_survives_reload_and_never_cancels_twice() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	for _ in 0..9 {
		ws.post_run(a, message("chat"), NOW).unwrap();
	}
	let ten = ws
		.post_run(
			a,
			NewMessage {
				recipient_run_ids: vec![b.run_id],
				..message(&"日".repeat(900))
			},
			NOW,
		)
		.unwrap();
	let eleven = ws.post_run(a, urgent(b.run_id, "urgent"), NOW).unwrap();
	let mut budget = TurnNoticeBudget::new(Some(5000));
	let turn = ws.turn_with_budget(b, &mut budget, NOW).unwrap().unwrap();
	assert_eq!(turn.notices.len(), 1);
	assert_eq!(turn.notices[0].kind.message_id(), Some(eleven.id));
	assert!(turn.render().len() <= 1000);
	assert!(serde_json::to_vec(&turn).unwrap().len() <= 1000);
	let inbox = &ws.tasks[&a.task_id].inboxes[&b.run_id];
	assert_eq!(inbox.contiguous_task_seq, 9);
	assert!(matches!(
		inbox.exceptions[&11],
		NoticeException::EarlyPresented { .. }
	));
	let saved = serde_json::to_vec(inbox).unwrap();
	ws.task_mut(a.task_id)
		.unwrap()
		.inboxes
		.insert(b.run_id, serde_json::from_slice(&saved).unwrap());
	assert!(ws.next_urgent(b, NOW).unwrap().is_none());
	assert_eq!(ws.read_messages(b, &[ten.id], 9, 1, NOW).unwrap(), [ten]);
	let later = ws.turn(b, NOW).unwrap().unwrap();
	assert_eq!(later.notices.len(), 1);
	let NoticeKind::Mention { excerpt, .. } = &later.notices[0].kind else {
		panic!()
	};
	assert_eq!(excerpt.chars().count(), 500);
	let inbox = &ws.tasks[&a.task_id].inboxes[&b.run_id];
	assert_eq!(inbox.contiguous_task_seq, 11);
	assert!(inbox.exceptions.contains_key(&11));
	assert!(ws.turn(b, NOW).unwrap().is_none());
}

#[test]
fn shared_goal_and_requester_bypass_peer_shield_without_spending_another_turn_budget() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let owner = ws.tenant.owner_identity_id;
	ws.post_run(a, urgent(b.run_id, "check premise"), NOW)
		.unwrap();
	let notice = ws.next_urgent(b, NOW).unwrap().unwrap();
	ws.note_urgent_interruption(b, notice.id, NOW).unwrap();
	let mut budget = TurnNoticeBudget::default();
	assert_eq!(budget.remaining_bytes, 8192);
	assert_eq!(TurnNoticeBudget::new(Some(0)), budget);
	assert_eq!(TurnNoticeBudget::new(Some(100000)).remaining_bytes, 16384);
	ws.turn_with_budget(b, &mut budget, NOW).unwrap();
	assert!(budget.remaining_bytes < 8192);
	budget.remaining_bytes = 0;
	ws.post_run(
		a,
		NewMessage {
			board_kind: Some(BoardEntryKind::Question),
			..message("Propose a Goal change")
		},
		NOW,
	)
	.unwrap();
	assert!(ws.next_urgent(b, NOW).unwrap().is_none());
	ws.revise_goal(
		a.task_id,
		owner,
		GoalRevision::FIRST,
		GoalText::parse("Recheck every page").unwrap(),
		NOW,
	)
	.unwrap();
	let goal = ws.tasks[&a.task_id].messages.last().unwrap().clone();
	assert_eq!(goal.author, Author::System);
	assert_eq!(goal.goal_revision.unwrap().get(), 2);
	assert!(
		ws.tasks[&a.task_id]
			.inboxes
			.values()
			.all(|i| i.unread.is_empty())
	);
	let mut broadcast = message("stop work");
	broadcast.priority = Urgent;
	let posted = ws.post_person(owner, a.task_id, broadcast, NOW).unwrap();
	for auth in [a, b] {
		let rows = ws.read_notices(auth, &[], 0, 10, NOW).unwrap();
		assert_eq!(rows.len(), 2);
		assert!(ws.has_retirement_blocking_news(auth, NOW).unwrap());
		let indicator = ws
			.turn_with_budget(auth, &mut budget, NOW)
			.unwrap()
			.unwrap()
			.urgent_indicator
			.unwrap();
		assert_eq!(indicator.urgent_message_ids, [posted.id, goal.id]);
		assert_eq!(indicator.current_goal_revision.get(), 2);
		let targeted = ws
			.read_notices(auth, &[indicator.urgent_notice_ids[1]], 0, 1, NOW)
			.unwrap();
		assert_eq!(targeted[0].presented_at, None);
		assert_eq!(
			ws.next_urgent(auth, NOW).unwrap().unwrap().id,
			targeted[0].id
		);
		let saved = ws.read_messages(auth, &[goal.id], 0, 1, NOW).unwrap();
		assert!(ws.has_retirement_blocking_news(auth, NOW).unwrap());
		ws.presented_messages(auth, &saved, NOW).unwrap();
		assert!(!ws.has_retirement_blocking_news(auth, NOW).unwrap());
		assert_eq!(ws.turn(auth, NOW).unwrap().unwrap().notices.len(), 1);
		assert!(!ws.has_retirement_blocking_news(auth, NOW).unwrap());
	}
}

#[test]
fn repeated_causes_share_one_cancellation_and_a_saved_turn_cannot_refill_its_budget() {
	let (mut ws, runs) = participants(3, NOW);
	let (a, b, c) = (runs[0], runs[1], runs[2]);
	ws.begin_notice_turn(b, Some(5000), NOW).unwrap();
	let earlier = ws
		.post_run(a, urgent(b.run_id, "same premise"), NOW)
		.unwrap();
	let later = NOW + Duration::seconds(31);
	ws.post_run(a, urgent(b.run_id, "same premise"), later)
		.unwrap();
	ws.post_run(a, urgent(c.run_id, "different recipient"), later)
		.unwrap();
	assert!(ws.next_urgent(c, later).unwrap().is_some());
	let grouped = ws.turn(b, later).unwrap().unwrap();
	assert_eq!(grouped.notices.len(), 1);
	assert_eq!(grouped.notices[0].kind.message_id(), Some(earlier.id));
	assert!(ws.read_notices(b, &[], 0, 10, later).unwrap().is_empty());
	let remaining = ws.tasks[&a.task_id].inboxes[&b.run_id]
		.turn_budget
		.as_ref()
		.unwrap()
		.remaining_bytes;
	let fresh = ws
		.post_run(c, urgent(b.run_id, &"界".repeat(500)), later)
		.unwrap();
	let deferred = ws.turn(b, later).unwrap().unwrap();
	assert_eq!(
		deferred.urgent_indicator.unwrap().urgent_message_ids,
		[fresh.id]
	);
	assert_eq!(
		ws.tasks[&a.task_id].inboxes[&b.run_id]
			.turn_budget
			.as_ref()
			.unwrap()
			.remaining_bytes,
		remaining
	);
	ws.begin_notice_turn(b, None, later).unwrap();
	assert_eq!(
		ws.turn(b, later).unwrap().unwrap().notices[0]
			.kind
			.message_id(),
		Some(fresh.id)
	);
}
