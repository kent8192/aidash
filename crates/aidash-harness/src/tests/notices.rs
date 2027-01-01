use super::*;
use aidash_application::task_group::spawn_isolated_root;
use aidash_domain::{
	BoardEntryKind, NoticeDeliveryState, NoticePriority, RunActivityKind, RunId, WaitReason,
	ids::GoalRevision, message::NewMessage, task::GoalText,
};
use chrono::Duration as Span;

pub(super) fn urgent(recipient: RunId, body: &str) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		recipient_run_ids: vec![recipient],
		priority: NoticePriority::Urgent,
		reason: Some("duplicate work".into()),
		task_seq: 0,
		board_kind: None,
		reply_to: None,
		body: body.into(),
		artifact_refs: vec![],
	}
}

fn prompt(model: &Transport, index: usize) -> Vec<NativeMessage> {
	let requests = model.prompts.lock().unwrap();
	let ModelContext::Native(context) = &requests[index].context else {
		panic!("expected native history")
	};
	context.history.clone()
}

async fn started(model: &Transport) {
	tokio::time::timeout(Duration::from_millis(250), model.started.notified())
		.await
		.expect("immediate inference, before fallback or a retry");
}

#[tokio::test(start_paused = true)]
async fn peer_shield_allows_a_ninety_second_call_but_never_delays_an_approved_goal() {
	OutsideTx::test_root(async |outside| {
		let start = Utc::now();
		let (state, peers) = participants(3, start);
		let fx = Fixture::of(state, peers[0], None, 8, start);
		let space = fx.space;
		let worker = fx.worker.clone();
		let model = &fx.runtime.model;
		let (news, rx) = watch::channel(0);
		let task = spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				worker
					.execute_with_news(child, space, watch::channel(None).1, rx)
					.await
			})
		});
		started(model).await;
		let auth = fx.repo.snapshot().tasks[&space.task_id].runs[&space.run_id].authority();
		fx.repo.set_time(start + Span::seconds(1));
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.post_run(peers[1], urgent(space.run_id, "already checked"), now)?;
				Ok(())
			})
			.await
			.unwrap();
		news.send_replace(1);
		started(model).await;
		assert!(
			json!(prompt(model, 1))
				.to_string()
				.contains("already checked")
		);
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let mut proposal = urgent(space.run_id, "Goal revision proposal: use edition two");
				proposal.recipient_run_ids.clear();
				proposal.priority = NoticePriority::Normal;
				proposal.reason = None;
				proposal.board_kind = Some(BoardEntryKind::Question);
				state.post_run(peers[2], proposal, now)?;
				assert!(state.next_urgent(auth, now)?.is_none());
				Ok(())
			})
			.await
			.unwrap();
		news.send_replace(2);
		tokio::time::sleep(Duration::from_millis(300)).await;
		assert_eq!(model.prompts.lock().unwrap().len(), 2);
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.revise_goal(
					space.task_id,
					state.tenant.owner_identity_id,
					GoalRevision::FIRST,
					GoalText::parse("Use edition two").unwrap(),
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();
		news.send_replace(3);
		started(model).await;
		assert!(
			json!(prompt(model, 2))
				.to_string()
				.contains("Use edition two")
		);
		let began = tokio::time::Instant::now();
		for tick in 1..=9 {
			fx.repo.set_time(start + Span::seconds(1 + tick * 10));
			tokio::time::sleep(Duration::from_secs(10)).await;
			if tick % 3 != 0 {
				continue;
			}
			let sender = if tick == 6 { peers[1] } else { peers[2] };
			fx.repo
				.transact(outside, space.workspace_id, |state, now| {
					state.post_run(
						sender,
						urgent(space.run_id, &format!("another update {tick}")),
						now,
					)?;
					let inbox = &state.tasks[&space.task_id].inboxes[&space.run_id];
					assert!(!inbox.inference_completed_since_interruption);
					let n = inbox.unread.last().unwrap();
					assert_eq!(n.priority, NoticePriority::High);
					assert_eq!(n.delivery_state, NoticeDeliveryState::Downgraded);
					assert_eq!(
						state.tasks[&space.task_id].runs[&space.run_id].last_progress_at,
						start
					);
					Ok(())
				})
				.await
				.unwrap();
			news.send_replace(4);
			tokio::task::yield_now().await;
		}
		assert!(began.elapsed() >= Duration::from_secs(90));
		assert_eq!(model.prompts.lock().unwrap().len(), 3);
		model.reply(vec![], "tentative");
		model.reply(vec![], "reconsidered");
		model.resume.notify_one();
		assert_eq!(task.join().await.value.unwrap(), Some(RunPhase::Retired));
		let state = fx.repo.snapshot();
		let saved = &state.tasks[&space.task_id];
		let inbox = &saved.inboxes[&space.run_id];
		assert!(inbox.inference_completed_since_interruption);
		assert_eq!(inbox.interruptions.len(), 2);
		assert_eq!(
			saved.runs[&space.run_id].execution_generation,
			auth.generation
		);
		assert_eq!(saved.messages.last().unwrap().body, "reconsidered");
		assert!(
			json!(prompt(model, 3))
				.to_string()
				.contains("another update 9")
		);
		assert_eq!(
			saved
				.activities
				.iter()
				.filter(|r| r.activity_kind == RunActivityKind::NoticeDelivered
					&& r.payload["delivery_state"] == "downgraded")
				.count(),
			3
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn lost_signal_recovers_and_a_late_original_receipt_pays_exactly_once() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::metered(2);
		let space = fx.space;
		let worker = fx.worker.clone();
		let task = spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				worker
					.execute_next(child, space.workspace_id, watch::channel(None).1)
					.await
			})
		});
		started(&fx.runtime.model).await;
		let attempt = *fx.repo.snapshot().reservations.keys().next().unwrap();
		fx.runtime.model.reply(vec![], "done");
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.post_person(
					state.tenant.owner_identity_id,
					space.task_id,
					urgent(space.run_id, "recheck"),
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();
		let result = tokio::time::timeout(Duration::from_secs(5), task.join())
			.await
			.unwrap();
		assert_eq!(result.value.unwrap().unwrap().1, RunPhase::Retired);
		settles_late(&fx, outside, attempt).await;
	})
	.await;
}

#[tokio::test]
async fn a_batch_keeps_confirmed_receipts_and_discards_only_unstarted_calls_on_urgency() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(2);
		let model = &fx.runtime.model;
		let space = fx.space;
		model.reply(
			vec![
				call("file_read", json!({})),
				call("file_read", json!({})),
				call("notify", json!({})),
			],
			"",
		);
		assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Ready));
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let mut high = urgent(space.run_id, "inspect first");
				high.priority = NoticePriority::High;
				state.post_person(state.tenant.owner_identity_id, space.task_id, high, now)?;
				Ok(())
			})
			.await
			.unwrap();
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.acquire(space.task_id, space.run_id, "reader", Span::minutes(1), now)
			})
			.await
			.unwrap();
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let crate::agent::Action::Invoke { invocation, .. } =
					Progress::next(state, auth, 1, &crate::agent::Saving::Unasked, now)?
				else {
					panic!("expected second read")
				};
				assert_eq!(invocation.call.name, "file_read");
				assert_eq!(
					state.tasks[&space.task_id].inboxes[&space.run_id]
						.presented
						.len(),
					1
				);
				state.post_person(
					state.tenant.owner_identity_id,
					space.task_id,
					urgent(space.run_id, "discard stale plan"),
					now,
				)?;
				Progress::tool(
					state,
					auth,
					invocation.id,
					ToolOutcome::Returned(AgentResult::Done {
						data: json!("second receipt"),
					}),
					now,
				)?;
				state.leave(auth, Leave::Yield, now)
			})
			.await
			.unwrap();
		model.reply(vec![], "changed");
		assert_eq!(
			fx.run(outside, space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let history = prompt(model, 1);
		aidash_domain::projection::native::check_model_turns(&history).unwrap();
		let text = json!(history).to_string();
		assert!(
			text.contains("second receipt")
				&& text.contains("inspect first")
				&& text.contains("discard stale plan")
		);
		assert!(!text.contains("notify"));
		assert_eq!(fx.runtime.invoked.lock().unwrap().len(), 1);
	})
	.await;
}

/// The Scratch Space is saved between two transactions before a call that can let go of the Run. What
/// the first of them told the Agent must not be lost then, because it counts as told.
#[tokio::test]
async fn news_taken_in_before_a_save_still_reaches_the_model() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(1);
		let model = &fx.runtime.model;
		let space = fx.space;
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.acquire(space.task_id, space.run_id, "reader", Span::minutes(1), now)
			})
			.await
			.unwrap();
		model.reply(
			vec![call("human_request", json!({"question":"Which?"}))],
			"",
		);
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				state.leave(auth, Leave::Yield, now)
			})
			.await
			.unwrap();
		assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Ready));
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let mut high = urgent(space.run_id, "read the second edition");
				high.priority = NoticePriority::High;
				state.post_person(state.tenant.owner_identity_id, space.task_id, high, now)?;
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(
			fx.run(outside, space).await.unwrap(),
			Some(RunPhase::WaitingForHuman)
		);
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let owner = state.tenant.owner_identity_id;
				state.answer_run(space.task_id, space.run_id, owner, json!("First"), now)
			})
			.await
			.unwrap();
		model.reply(vec![], "done");
		fx.run(outside, space).await.unwrap();
		let told = json!(prompt(model, 1)).to_string();
		assert_eq!(told.matches("read the second edition").count(), 1, "{told}");
	})
	.await;
}

/// Regression: the copy that was saved for a call was committed although an Urgent Notice discarded
/// the call. It went through a step that the Run never took, and it pushed out the copy of the last
/// step that it did take. Another Worker then went on without the files of that step.
#[tokio::test]
async fn a_copy_for_a_call_that_urgency_discards_never_replaces_the_one_of_the_last_step() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let model = &fx.runtime.model;
		let space = fx.space;
		// The reading in step 2 changes files. Nothing does after it.
		fx.storage.unchanged_through.store(1, Ordering::SeqCst);
		*fx.storage.urgent_during.lock().unwrap() = Some((3, fx.repo.clone()));
		model.reply(
			vec![
				call("file_read", json!({"path":"source"})),
				call(
					"peer_wait",
					json!({"any_of":[{"kind":"elapsed","seconds":60}]}),
				),
			],
			"",
		);
		let dropped = Err(Error::InferenceStalled);
		model.replies.lock().unwrap().push_back(dropped);
		let start = fx.repo.snapshot().workspace.created_at;
		assert_eq!(
			fx.run(outside, space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert!(fx.storage.urgent_during.lock().unwrap().is_none());
		assert_eq!(fx.saved_and_last_step(), (2, 2));

		// Another Worker without the volume finds the committed copies in storage.
		let state = fx.repo.snapshot();
		let task = &state.tasks[&space.task_id];
		let run = &task.runs[&space.run_id];
		let copies: Vec<_> = task
			.committed_scratch(space.run_id)
			.unwrap()
			.into_iter()
			.map(|copy| {
				let through_step = fx.storage.saved.lock().unwrap()[&copy.id];
				let sha256 = fx.storage.digest(through_step);
				let manifest = ScratchCheckpoint {
					id: copy.id,
					space,
					execution_generation: run.execution_generation,
					through_step,
					sha256: sha256.clone(),
					saved_at: start,
				};
				(manifest, sha256)
			})
			.collect();
		let last = copies.iter().find(|(copy, _)| copy.through_step == 2);
		let last = last.expect("the copy of the last step").0.id;
		*fx.storage.lost.lock().unwrap() = Some(copies);
		fx.repo.set_time(start + Span::minutes(2));
		model.reply(vec![], "changed");
		let (_stop, rx) = watch::channel(None);
		let (auth, phase) = fx
			.worker
			.execute_next(outside, space.workspace_id, rx)
			.await
			.unwrap()
			.expect("the Run is due");
		assert_eq!((auth.run_id, phase), (space.run_id, RunPhase::Retired));
		assert_eq!(*fx.storage.mounted.lock().unwrap(), [Some(last)]);
		let told = json!(prompt(model, 2)).to_string();
		assert!(told.contains("the premise is wrong"), "{told}");
		assert!(
			told.contains("checkpoint_time") && told.contains(".archiveignore"),
			"{told}"
		);
		assert!(!told.contains("scratch_gap_detected"), "{told}");
	})
	.await;
}

/// Regression: a call that urgency gave up counted as one of unknown cost forever, although its late
/// answer proved that it had never left.
#[tokio::test]
async fn a_call_given_up_for_urgency_is_free_once_it_is_known_not_to_have_left() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::metered(4);
		let space = fx.space;
		let worker = fx.worker.clone();
		let (news, rx) = watch::channel(0);
		let task = spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				worker
					.execute_with_news(child, space, watch::channel(None).1, rx)
					.await
			})
		});
		let model = fx.runtime.model.clone();
		started(&model).await;
		let given_up = *fx.repo.snapshot().reservations.keys().next().unwrap();
		fx.repo
			.transact(outside, space.workspace_id, |state, now| {
				let owner = state.tenant.owner_identity_id;
				state.post_person(owner, space.task_id, urgent(space.run_id, "recheck"), now)
			})
			.await
			.unwrap();
		let unsent = Err(Error::ConnectionStoreUnavailable);
		model.replies.lock().unwrap().push_back(unsent);
		model.reply(vec![call("retire", json!({}))], "");
		// The Worker hears of the Notice before the call ends.
		news.send_replace(1);
		model.resume.notify_one();
		assert_eq!(task.join().await.value.unwrap(), Some(RunPhase::Retired));

		let state = fx.repo.snapshot();
		let attempt = &state.reservations[&given_up];
		assert_eq!(attempt.state, ReservationState::Rejected);
		assert_eq!(attempt.charge(), Charge::Known { nanocredits: 0 });
		let spent = state.task_spending(space.task_id);
		assert_eq!((spent.spent_nanocredits, spent.unknown_cost_calls), (7, 0));
		let ends: Vec<_> = state.tasks[&space.task_id]
			.activities
			.iter()
			.filter(|row| {
				row.activity_kind == RunActivityKind::DispatchFinished
					&& row.payload["attempt_id"] == json!(given_up)
			})
			.map(|row| row.status.as_deref().unwrap())
			.collect();
		assert_eq!(ends, ["unknown", "rejected"]);
	})
	.await;
}

#[tokio::test]
async fn open_questions_do_not_delay_a_final_answer_but_directed_news_does() {
	OutsideTx::test_root(async |outside| {
		for kind in ["open", "mention", "question", "reply", "goal"] {
			let fx = Fixture::new(1);
			let space = fx.space;
			let model = &fx.runtime.model;
			model.reply(vec![], "first answer");
			let own = fx.repo.transact(outside, space.workspace_id, |state, now| {
				let auth = state.acquire(space.task_id, space.run_id, "reader", Span::minutes(1), now)?;
				let mut message = urgent(space.run_id, "My question");
				message.priority = NoticePriority::Normal;
				message.recipient_run_ids.clear();
				let own = state.post_run(auth, message, now)?;
				state.leave(auth, Leave::Yield, now)?;
				Ok(own.id)
			}).await.unwrap();
			assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Ready));
			fx.repo.transact(outside, space.workspace_id, |state, now| {
				let owner = state.tenant.owner_identity_id;
				if kind == "goal" {
					state.revise_goal(space.task_id, owner, GoalRevision::FIRST, GoalText::parse("Change editions").unwrap(), now)?;
				} else {
					for i in 0..if kind == "open" {1024} else {1} {
						let mut message = urgent(space.run_id, &format!("Question {i} @{}", space.run_id));
						message.priority = NoticePriority::Normal;
						if kind == "open" || kind == "reply" { message.recipient_run_ids.clear(); }
						if kind == "reply" {message.reply_to = Some(own);}
						if kind == "open" || kind == "question" {message.board_kind = Some(BoardEntryKind::Question);}
						state.post_person(owner, space.task_id, message, now)?;
					}
				}
				Ok(())
			}).await.unwrap();
			if kind != "open" {
				model.reply(vec![], "updated answer");
				assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Ready), "{kind}");
				assert!(prompt(model, 1).iter().any(|part| matches!(part, NativeMessage::Data { envelope, .. } if envelope.source == Source::TurnNotice)));
			}
			assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Retired));
			assert_eq!(model.prompts.lock().unwrap().len(), if kind == "open" { 1 } else { 2 });
			let state = fx.repo.snapshot();
			let messages = &state.tasks[&space.task_id].messages;
			assert_eq!(messages.last().unwrap().body, if kind == "open" { "first answer" } else { "updated answer" });
		}
	}).await;
}

#[tokio::test]
async fn participant_and_wait_tools_release_claims_and_deliver_the_resolution_to_the_same_run() {
	OutsideTx::test_root(async |outside| {
		let start = Utc::now();
		let (state, runs) = participants(2, start);
		let fx = Fixture::of(state, runs[0], None, 12, start);
		let model = &fx.runtime.model;
		let space = fx.space;
		fx.repo.transact(outside, space.workspace_id, |state, now| {
			let mut mention = urgent(space.run_id,"take this");
			mention.priority = NoticePriority::Normal;
			state.post_run(runs[1], mention, now)?;
			Ok(())
		}).await.unwrap();
		model.reply(vec![
			call("participant_list", json!({})),
			call("message_post", json!({"body":"Check this first", "recipient_run_ids":[runs[1].run_id],"priority":"urgent","reason":"invalid premise"})),
			call("message_read", json!({"after_task_seq":1,"limit":1})),
			call("work_claim",json!({"resource_kind":"file","resource_key":"index","input_version":"v1"})),
			call("peer_wait",json!({"any_of":[{"kind":"mention"}]})),
			call("peer_wait",json!({"any_of":[{"kind":"elapsed","seconds":2}]})),
		], "");
		assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::WaitingForOperation));
		let state = fx.repo.snapshot();
		let task = &state.tasks[&space.task_id];
		let run = &task.runs[&space.run_id];
		assert_eq!(run.wait_reason, Some(WaitReason::Peer));
		assert_eq!(run.stall_paused_at, Some(start));
		assert!(run.lease_holder_worker_id.is_none());
		assert_eq!(task.claims.len(), 1);
		assert_eq!(task.claims[0].released_at, Some(start));
		assert_eq!(task.inboxes[&runs[1].run_id].unread[0].priority, NoticePriority::Urgent);
		fx.repo.set_time(start + Span::seconds(2));
		model.reply(vec![], "done");
		assert_eq!(fx.run(outside, space).await.unwrap(), Some(RunPhase::Retired));
		let history = prompt(model, 1);
		let results: Vec<_> = history.iter().filter_map(|m| match m {
			NativeMessage::Tool { envelope, .. } => Some(&envelope.content),
			_ => None,
		}).collect();
		assert_eq!(results[0]["data"].as_array().unwrap().len(), 2);
		assert_eq!(results[2]["data"][0]["body"], "Check this first");
		assert_eq!(results[4]["data"]["status"], "resolved");
		assert_eq!(results[5]["status"], "waiting");
		assert!(history.iter().any(|part| matches!(part, NativeMessage::Data { envelope, .. }
			if envelope.content["wait_resolved"]["condition"]["kind"] == "elapsed")));
		assert!(fx.runtime.invoked.lock().unwrap().is_empty());
	}).await;
}

#[tokio::test]
async fn waiting_alone_never_clears_the_warning_or_resets_the_three_timeout_limit() {
	OutsideTx::test_root(async |outside| {
		let start = Utc::now();
		let (state, runs) = participants(2, start);
		let fx = Fixture::of(state, runs[0], None, 6, start);
		let space = fx.space;
		fx.repo
			.transact(outside, space.workspace_id, |state, _| {
				let run = state
					.task_mut(space.task_id)?
					.runs
					.get_mut(&space.run_id)
					.unwrap();
				run.last_progress_at = start - Span::minutes(16);
				run.stall_warned_at = Some(start - Span::minutes(1));
				Ok(())
			})
			.await
			.unwrap();
		for i in 0..4 {
			let now = start + Span::seconds(2 * i);
			fx.repo.set_time(now);
			fx.runtime.model.reply(
				vec![call(
					"peer_wait",
					json!({"any_of":[{"kind":"mention"}],"timeout_seconds":1}),
				)],
				"",
			);
			if i == 3 {
				fx.runtime.model.reply(vec![], "changed approach");
				assert_eq!(
					fx.run(outside, space).await.unwrap(),
					Some(RunPhase::Retired)
				);
				assert!(
					json!(prompt(&fx.runtime.model, 4))
						.to_string()
						.contains("peer_wait_repeated_timeout")
				);
			} else {
				assert_eq!(
					fx.run(outside, space).await.unwrap(),
					Some(RunPhase::WaitingForOperation)
				);
				let state = fx.repo.snapshot();
				let run = &state.tasks[&space.task_id].runs[&space.run_id];
				assert_eq!(run.last_progress_at, now - Span::minutes(16));
				assert_eq!(run.stall_warned_at, Some(now - Span::minutes(1)));
				assert_eq!(run.peer_wait_history.consecutive_timeouts as i64, i);
			}
		}
	})
	.await;
}
