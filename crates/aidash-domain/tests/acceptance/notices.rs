//! ADR 0287: what is enforced at once, and what waits for the next turn.
use crate::fixtures::*;
use aidash_domain::message::{BoardEntryKind, Message, NewMessage, board};
use aidash_domain::notice::{Delivery, Interrupt, Notice, NoticeKind, RunInbox};
use aidash_domain::task::Actor;
use serde_json::json;

/// Deliver a mention and a stop during one tool call. The recorded result stays as it was, the
/// mention comes with the next turn, and the stop applies without one.
#[test]
fn notice_immediate_stop_vs_turn_boundary_mention_tool_result_separation() {
	let task = task();
	let (mut run, authority) = working(&task, 1, at(0));
	let (peer, peers) = working(&task, 2, at(0));
	let mut inbox = RunInbox::new(task.workspace_id, task.id, run.id);
	let tool_result = json!({"status": "done", "data": {"rows": 3}});
	let recorded = tool_result.clone();

	let mention = Message::post(
		NewMessage {
			id: id(0x40),
			reply_to: None,
			board_kind: Some(BoardEntryKind::Finding),
			body: format!("@{} page 7 is upside down.", run.id),
			artifact_refs: vec![],
		},
		Actor::Run(&peer, &peers),
		&task,
		None,
		&[],
		at(1),
	)
	.unwrap();
	let kind = NoticeKind::of_message(&mention, run.id, &[]).unwrap();
	assert!(matches!(kind, NoticeKind::Mention { .. }));
	let notice = Notice {
		id: id(0xD0),
		kind,
		created_at: at(1),
	};
	assert_eq!(inbox.receive(notice.clone()), Delivery::AtNextTurn);
	assert_eq!(inbox.receive(notice), Delivery::AtNextTurn, "redelivered");
	assert!(run.admits(&authority, at(1)).is_ok());

	let stop = Notice {
		id: id(0xD1),
		kind: NoticeKind::Interrupt {
			cause: Interrupt::Stopped,
		},
		created_at: at(1),
	};
	assert_eq!(
		inbox.receive(stop),
		Delivery::EnforceNow(Interrupt::Stopped)
	);
	run.stop();
	assert!(run.admits(&authority, at(1)).is_err());

	assert_eq!(tool_result, recorded);
	let entries = board(&[mention], &[], &[], at(1));
	let turn = inbox.at_turn_boundary(&entries).unwrap();
	assert_eq!(turn.notices.len(), 2);
	assert_eq!(turn.board.unwrap().latest, [id(0x40)]);
	// Shown once. Nothing here records that the Agent acted on it.
	assert_eq!(inbox.at_turn_boundary(&entries), None);
}

#[test]
fn the_board_is_summed_up_without_the_runs_own_entries() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let (peer, peers) = working(&task, 2, at(0));
	let post = |n, by: Actor<'_>, kind, minute| {
		Message::post(
			NewMessage {
				id: id(n),
				reply_to: None,
				board_kind: Some(kind),
				body: "A long finding".into(),
				artifact_refs: vec![],
			},
			by,
			&task,
			None,
			&[],
			at(minute),
		)
		.unwrap()
	};
	let own = post(
		0x40,
		Actor::Run(&run, &authority),
		BoardEntryKind::Finding,
		0,
	);
	let theirs = Actor::Run(&peer, &peers);
	let mut foreign = post(0x44, theirs, BoardEntryKind::Progress, 1);
	foreign.workspace_id = id(0xFA);
	let mut other_task = post(0x45, theirs, BoardEntryKind::Progress, 1);
	other_task.task_id = id(0xFB);
	let messages = [
		foreign,
		other_task,
		own,
		post(0x41, theirs, BoardEntryKind::Finding, 0),
		post(0x42, theirs, BoardEntryKind::Progress, 1),
		post(0x43, theirs, BoardEntryKind::Finding, 1),
	];
	let mut inbox = RunInbox::new(task.workspace_id, task.id, run.id);
	let summary = inbox
		.at_turn_boundary(&board(&messages, &[], &[], at(1)))
		.unwrap()
		.board
		.unwrap();
	assert_eq!(
		summary.by_kind,
		[(BoardEntryKind::Finding, 2), (BoardEntryKind::Progress, 1)].into()
	);
	assert_eq!(summary.latest, [id(0x43), id(0x42), id(0x41)]);
}

#[test]
fn a_question_and_an_answer_to_ones_own_message_are_told_apart_from_the_rest() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let person = Actor::Person(requester());
	let post = |n, by, reply_to: Option<&Message>, kind| {
		Message::post(
			NewMessage {
				id: id(n),
				reply_to: reply_to.map(|m| m.id),
				board_kind: kind,
				body: "Which edition?".into(),
				artifact_refs: vec![],
			},
			by,
			&task,
			reply_to,
			&[],
			at(1),
		)
		.unwrap()
	};
	let question = Some(BoardEntryKind::Question);
	let own = post(0x40, Actor::Run(&run, &authority), None, question);
	let answer = post(0x41, person, Some(&own), None);
	let open = post(0x42, person, None, question);
	let chat = post(0x43, person, None, None);
	let kind = |message: &Message| NoticeKind::of_message(message, run.id, &[own.id]);
	assert_eq!(kind(&own), None);
	assert!(matches!(kind(&answer), Some(NoticeKind::Mention { .. })));
	assert!(matches!(kind(&open), Some(NoticeKind::Question { .. })));
	assert_eq!(kind(&chat), None);
}
