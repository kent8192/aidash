use super::*;
use aidash_domain::{NoticePriority, WaitReason};

pub(super) fn addressed(auth: RunAuthority, text: &str) -> NewMessage {
	NewMessage {
		recipient_run_ids: vec![auth.run_id],
		priority: NoticePriority::Urgent,
		reason: Some("obsolete premise".into()),
		board_kind: None,
		..question(text)
	}
}

#[tokio::test]
async fn a_burst_of_open_questions_cannot_hold_a_participant_at_end_turn() {
	let fx = Fixture::new(vec![Ok(vec![
		meanwhile(|state, auth, now| {
			for n in 0..1024 {
				state.post_person(
					state.tenant.owner_identity_id,
					auth.task_id,
					question(&format!("Who knows {n}?")),
					now,
				)?;
			}
			Ok(())
		}),
		says("Done."),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(fx.turns().len(), 1);
		assert_eq!(fx.task().messages.len(), 1025);
	})
	.await;
}

#[tokio::test]
async fn peer_wait_commits_one_receipt_then_resumes_with_the_same_session() {
	let mut fx = Fixture::new(vec![Ok(vec![
		Do("participant_list", json!({})),
		somebody_asks("Ready?"),
		Do("peer_wait", json!({"any_of":[{"kind":"mention"}]})),
		Do(
			"peer_wait",
			json!({"any_of":[{"kind":"elapsed","seconds":5}]}),
		),
		reply(json!({"status":"stopped","reason":"cancelled"}), ""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		assert_eq!(
			fx.answer(0).result["data"][0]["run_id"],
			json!(fx.space.run_id)
		);
		assert_eq!(fx.answer(1).result["data"]["kind"], "matched");
		assert_eq!(fx.answer(2).result["status"], "waiting");
		let task = fx.task();
		let run = &task.runs[&fx.space.run_id];
		assert_eq!(run.wait_reason, Some(WaitReason::Peer));
		assert_eq!(run.stall_paused_at, Some(fx.now));
		assert_eq!(fx.rows(RunActivityKind::CoordinationCall).len(), 3);
		fx.pass(Duration::seconds(5));
		fx.then(vec![says("Done.")]);
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[1].session, Some(("s1".into(), turns[0].operation)));
		assert!(turns[1].prompt.contains("wait_resolved") && turns[1].prompt.contains("elapsed"));
		assert!(fx.pod.invoked.lock().unwrap().is_empty());
	})
	.await;
}

#[rstest]
#[case::restored(true, false)]
#[case::missing(false, false)]
#[case::unsupported(true, true)]
#[tokio::test(start_paused = true)]
async fn an_intentional_cancel_resumes_without_retry_or_partial_output(
	#[case] saved: bool,
	#[case] fails_restore: bool,
) {
	let (news, rx) = watch::channel(0);
	let mut script = vec![Ok(vec![
		Do("message_post", json!({"body":"confirmed finding"})),
		Act::Inference(news),
		End(json!({
			"reply":{"session":"s1","prompt_queued":true,"final_text":"partial output",
				"status":"stopped","reason":"cancelled"},
			"write_back_failed": if saved {json!([])} else {json!(["session"])}
		})),
	])];
	if fails_restore {
		script.push(Ok(vec![reply(
			json!({"status":"failed","reason":"restoration_unsupported","prompt_queued":false}),
			"",
		)]));
	}
	script.push(Ok(vec![
		meanwhile(|state, auth, _| {
			assert_eq!(Exchange::load(state, auth)?.broken, 0);
			assert!(
				!state.tasks[&auth.task_id].inboxes[&auth.run_id]
					.inference_completed_since_interruption
			);
			Ok(())
		}),
		says("revised answer"),
	]));
	// A cancelled inference must not spend the Slot's last step.
	let fx = Fixture::with_steps(script, if fails_restore { 2 } else { 1 });
	OutsideTx::test_root(async |outside| {
		let phase = fx
			.worker
			.execute_with_news(outside, fx.space, watch::channel(None).1, rx)
			.await
			.unwrap();
		assert_eq!(phase, Some(RunPhase::Retired));
		let turns = fx.turns();
		let last = turns.last().unwrap();
		assert_eq!(turns.len(), if fails_restore { 3 } else { 2 });
		assert_eq!(last.authority, turns[0].authority);
		assert_eq!(last.started_at, turns[0].started_at);
		assert_eq!(
			turns[1].session,
			saved.then(|| ("s1".into(), turns[0].operation))
		);
		assert_eq!(last.session.is_some(), saved && !fails_restore);
		assert!(last.prompt.contains("Change inputs") && !last.prompt.contains("partial output"));
		let task = fx.task();
		assert_eq!(task.messages.len(), 3);
		assert_eq!(task.messages[2].body, "revised answer");
		if last.session.is_none() {
			assert!(
				last.prompt.contains(&task.messages[0].id.to_string()),
				"a fresh session must know which post committed before cancellation"
			);
		}
		let inbox = &task.inboxes[&fx.space.run_id];
		assert_eq!(inbox.interruptions.len(), 1);
		assert!(inbox.inference_completed_since_interruption);
		let rows = fx.rows(RunActivityKind::NoticeDelivered);
		assert_eq!(rows.len(), 2);
		assert_eq!(rows[0].payload["delivery_state"], "pending");
		assert_eq!(rows[1].payload["delivery_state"], "presented");
		assert_eq!(rows[1].payload["interrupted"], true);
		assert_eq!(rows[1].payload["message_id"], json!(task.messages[1].id));
		let snapshot = fx.repo.snapshot();
		let attempt = snapshot
			.reservations
			.values()
			.find(|r| r.state == ReservationState::Unknown)
			.unwrap()
			.attempt_id;
		for _ in 0..2 {
			settle_request(
				outside,
				&*fx.repo,
				last.authority,
				attempt,
				answered(123, 42),
			)
			.await
			.unwrap();
		}
		assert_eq!(fx.repo.snapshot().spending(fx.now).spent_nanocredits, 42);
	})
	.await;
}

async fn begin_turn(fx: &Fixture, outside: &mut OutsideTx) -> Turn {
	let space = fx.space;
	let auth = fx
		.repo
		.transact(outside, space.workspace_id, move |state, now| {
			state.acquire(space.task_id, space.run_id, "host", LEASE, now)
		})
		.await
		.unwrap();
	open(outside, &*fx.repo, auth).await.unwrap().unwrap()
}

fn update(sequence: u64, payload: Value) -> Record {
	Record {
		sequence,
		source: "live".into(),
		method: "session/update".into(),
		observed_at_unix_ms: None,
		payload,
	}
}

async fn tool(
	fx: &Fixture,
	outside: &mut OutsideTx,
	turn: &Turn,
	name: &str,
	arguments: Value,
) -> Answer {
	call_tool(
		outside,
		&*fx.repo,
		&*fx.pod,
		turn.authority,
		turn.operation,
		Call {
			call_id: Uuid::new_v4(),
			name: name.into(),
			arguments,
		},
	)
	.await
	.unwrap()
}

#[tokio::test]
async fn a_long_turn_defers_during_a_write_and_reports_ids_until_full_messages_are_saved() {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let turn = begin_turn(&fx, outside).await;
		let (auth, op) = (turn.authority, turn.operation);
		let remaining = || fx.task().inboxes[&auth.run_id].turn_budget.as_ref().unwrap().remaining_bytes;
		assert_eq!(remaining(), 8192);
		for batch in 0..2 {
			fx.change(outside, move |state, now| {
				for i in 0..6 {
					let mut m = addressed(auth, &format!("{batch}-{i} {}", "x".repeat(500)));
					m.priority = NoticePriority::High;
					state.post_person(state.tenant.owner_identity_id, auth.task_id, m, now)?;
				}
				Ok(())
			}).await;
			let previous = remaining();
			let result = tool(&fx, outside, &turn, "agent_discover", json!({})).await;
			assert!(remaining() < previous);
			assert!(!result.notices.is_empty());
		}
		let exhausted = remaining();
		assert!(exhausted < 1200);
		let attempt = Uuid::new_v4().into();
		admit_request(outside, &*fx.repo, auth, op, Some(attempt)).await.unwrap();
		observe(outside, &*fx.repo, auth, op, vec![
			update(1,json!({"sessionUpdate":"usage_update","size":50000,"used":2420})),
			update(2,json!({"sessionUpdate":"tool_call","toolCallId":"local","title":"write","status":"in_progress","kind":"edit"}))
		]).await.unwrap();
		let urgent = "変更".repeat(300);
		let owner = fx.owner;
		fx.change(outside, |state, now| {
			state.post_person(owner, auth.task_id, addressed(auth, &urgent), now)?;
			state.revise_goal(auth.task_id, owner, GoalRevision::FIRST, GoalText::parse("追加".repeat(300)).unwrap(), now)?;
			Ok(())
		}).await;
		for _ in 0..2 {
			assert!(poll_urgent_cancellation(outside, &*fx.repo, auth, op, false).await.unwrap().is_none());
		}
		assert_eq!(remaining(), exhausted);
		let open_turn = Exchange::load(&fx.repo.snapshot(), auth).unwrap().open.unwrap();
		assert_eq!(open_turn.deferred_urgent_count, 2);
		assert_eq!(open_turn.deferred_since, Some(fx.now));
		assert!(open_turn.urgent_cancel.is_none());
		fx.pass(Duration::seconds(3));
		observe(outside, &*fx.repo, auth, op, vec![update(3,json!({
			"sessionUpdate":"tool_call_update","toolCallId":"local","status":"completed"
		}))]).await.unwrap();
		settle_request(outside, &*fx.repo, auth, attempt, UsageOutcome::Unknown).await.unwrap();
		// Quiet after a write, without an admitted inference, is still not proof.
		assert!(poll_urgent_cancellation(outside, &*fx.repo, auth, op, false).await.unwrap().is_none());
		let pending = fx.task().pending_notices(auth.run_id).unwrap();
		let urgent_rows: Vec<_> = pending.iter().filter(|n| n.priority == NoticePriority::Urgent).collect();
		assert_eq!(urgent_rows.len(), 2);
		let message_id = urgent_rows[0].kind.message_id().unwrap();
		let goal_id = urgent_rows[1].kind.message_id().unwrap();
		let before = tool(&fx, outside, &turn, "participant_list", json!({})).await;
		assert_eq!(before.interrupt, None);
		assert!(!before.result.to_string().contains("urgent_indicator"));
		assert_eq!(before.notices.len(), 1);
		let kind = &before.notices[0]["kind"];
		assert_eq!(kind["kind"], "urgent_indicator");
		assert_eq!(kind["urgent_notice_ids"], json!([urgent_rows[1].id,urgent_rows[0].id]));
		assert_eq!(kind["urgent_message_ids"], json!([goal_id,message_id]));
		assert_eq!(kind["current_goal_revision"], 2);
		let page = tool(&fx, outside, &turn, "message_read", json!({
			"unread_notices":true, "notice_ids":[urgent_rows[0].id], "after_task_seq":12, "limit":1
		})).await;
		assert_eq!(page.notices, before.notices);
		assert_eq!(page.result["data"][0]["id"], json!(urgent_rows[0].id));
		let task = fx.task();
		assert!(task.inboxes[&auth.run_id].interruptions.is_empty());
		assert_eq!(task.pending_notices(auth.run_id).unwrap(), pending);
		let full = tool(&fx, outside, &turn, "message_read", json!({"message_ids":[message_id,goal_id], "limit":1})).await;
		assert_eq!(full.result["data"][0]["body"], urgent);
		assert_eq!(full.notices[0]["kind"]["urgent_message_ids"], json!([goal_id]));
		let exchange = Exchange::load(&fx.repo.snapshot(), auth).unwrap();
		let saved = exchange.open.unwrap();
		assert!(json!(saved.parts).to_string().contains(&urgent));
		assert_eq!(saved.deferral_latency_ms, Some(3000));
		let goal = tool(&fx, outside, &turn, "message_read", json!({"message_ids":[goal_id]})).await;
		assert!(goal.notices.is_empty());
		assert_eq!(goal.result["data"][0]["goal_revision"], 2);
		assert_eq!(fx.task().inboxes[&auth.run_id].turn_budget.as_ref().unwrap().remaining_bytes, exhausted);
		assert!(!fx.repo.snapshot().tasks[&auth.task_id].inboxes[&auth.run_id].inference_completed_since_interruption);
		let completion = serde_json::from_value(json!({"reply":{"status":"stopped","reason":"end_turn","prompt_queued":true,"session":"s1"}})).unwrap();
		complete(outside, &*fx.repo, auth, op, completion).await.unwrap();
		assert_eq!(fx.rows(RunActivityKind::AcpTurnFinished)[0].payload["deferral_latency_ms"], 3000);
		let next = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		assert!(next.prompt.contains("x".repeat(100).as_str()));
		assert_eq!(fx.task().inboxes[&auth.run_id].turn_budget.as_ref().unwrap().token_limit, Some(2500));
	}).await;
}

#[rstest]
#[case::reply("reply")]
#[case::mention("mention")]
#[case::approved("goal")]
#[tokio::test]
async fn directed_news_or_a_new_goal_at_end_turn_keeps_the_same_acp_run(
	#[case] kind: &'static str,
) {
	let fx = Fixture::new(vec![
		Ok(vec![
			Do("message_post", json!({"body":"What changed?"})),
			meanwhile(move |state, auth, now| {
				let owner = state.tenant.owner_identity_id;
				if kind == "goal" {
					state.revise_goal(
						auth.task_id,
						owner,
						GoalRevision::FIRST,
						GoalText::parse("Check the appendix").unwrap(),
						now,
					)?;
				} else {
					let mut message = addressed(auth, "Check the appendix");
					message.priority = NoticePriority::Normal;
					if kind == "reply" {
						message.recipient_run_ids.clear();
						message.reply_to = Some(state.task(auth.task_id)?.messages[0].id);
					}
					state.post_person(owner, auth.task_id, message, now)?;
				}
				Ok(())
			}),
			says("obsolete"),
		]),
		Ok(vec![says("checked")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns.len(), 2);
		assert_eq!(turns[0].authority, turns[1].authority);
		assert!(turns[1].prompt.contains("Check the appendix"));
		assert_eq!(fx.task().messages.last().unwrap().body, "checked");
		assert!(!fx.task().messages.iter().any(|m| m.body == "obsolete"));
	})
	.await;
}

#[tokio::test]
async fn only_a_current_gateway_completion_can_release_the_peer_shield() {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let turn = begin_turn(&fx, outside).await;
		let (auth, op) = (turn.authority, turn.operation);
		let attempt = Uuid::new_v4().into();
		let progress = fx.task().runs[&auth.run_id].last_progress_at;
		fx.pass(Duration::seconds(4));
		admit_request(outside, &*fx.repo, auth, op, Some(attempt))
			.await
			.unwrap();
		let peer = fx
			.repo
			.transact(outside, auth.workspace_id, |state, now| {
				let agent = state.participant(auth, now)?.agent();
				let aidash_domain::task::help::Admission::Joined(run) =
					state.request_help(auth, agent, "double check references", 1, now)?
				else {
					panic!("expected peer")
				};
				let peer = state.acquire(auth.task_id, run.id, "peer", LEASE, now)?;
				state.post_run(peer, addressed(auth, "read the index"), now)?;
				Ok(peer)
			})
			.await
			.unwrap();
		let intent = poll_urgent_cancellation(outside, &*fx.repo, auth, op, false)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(intent.operation, op);
		assert!(
			poll_urgent_cancellation(outside, &*fx.repo, auth, op, false)
				.await
				.unwrap()
				.is_none()
		);
		assert!(
			admit_request(outside, &*fx.repo, auth, op, None)
				.await
				.is_err()
		);
		let completion =
			serde_json::from_value(json!({"reply":{"status":"cancelled","prompt_queued":true}}))
				.unwrap();
		complete(outside, &*fx.repo, auth, op, completion)
			.await
			.unwrap();
		let resumed = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		assert!(resumed.prompt.contains("read the index"));
		assert_eq!(fx.task().runs[&auth.run_id].last_progress_at, progress);
		fx.pass(Duration::seconds(30));
		settle_request(outside, &*fx.repo, auth, attempt, answered(10, 12))
			.await
			.unwrap();
		tool(&fx, outside, &resumed, "participant_list", json!({})).await;
		assert!(fx.task().inboxes[&auth.run_id].peer_protected(fx.now));
		let next = Uuid::new_v4().into();
		admit_request(outside, &*fx.repo, auth, resumed.operation, Some(next))
			.await
			.unwrap();
		settle_request(outside, &*fx.repo, auth, next, answered(20, 13))
			.await
			.unwrap();
		assert!(!fx.task().inboxes[&auth.run_id].peer_protected(fx.now));
		fx.change(outside, move |state, now| {
			state.post_run(peer, addressed(auth, "another premise"), now)?;
			assert!(state.next_urgent(auth, now)?.is_some());
			Ok(())
		})
		.await;
		assert!(
			poll_urgent_cancellation(outside, &*fx.repo, auth, resumed.operation, false)
				.await
				.unwrap()
				.is_none()
		);
		assert_eq!(fx.repo.snapshot().spending(fx.now).spent_nanocredits, 25);
	})
	.await;
}

#[tokio::test]
async fn cancellation_without_an_intent_is_still_a_broken_turn() {
	let fx = Fixture::new(vec![Ok(vec![reply(
		json!({"status":"stopped","reason":"cancelled"}),
		"discarded",
	)])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		let auth = fx.turns()[0].authority;
		let exchange = Exchange::load(&fx.repo.snapshot(), auth).unwrap();
		assert_eq!(exchange.broken, 1);
		assert!(fx.task().messages.is_empty());
		assert_eq!(fx.demand(outside).await, 0);
	})
	.await;
}
