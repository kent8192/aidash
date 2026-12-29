//! Exercise separate committed transactions, including reopening the
//! operation and its reservation under a replacement execution generation.
use crate::{Store, database::test_root, testing::workspace};
use aidash_application::{
	OutsideTx,
	coordination::{InferenceRoute, WorkspaceState},
	external_operations::{Action, DispatchDecision},
	ports::WorkspaceRepository,
};
use aidash_domain::{
	ConnectionScope, RunAuthority, WorkspaceId,
	budgets::{BudgetRefusal, NewReservation, Purpose, ReservationState, Reserved},
	consent::CallEffect,
	external_operations::{
		Answer, Answered, OperationState, Payload, Receipt, ReceiptCheck, ReceiptOutcome,
		ReceiptSource, Settlement, VerifiedReceipt,
	},
	provider::usage::{ProviderCost, ReportedUsage},
	refusal::WorkRefusal,
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
	tool::ReceiptRefusal,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;

async fn change<T: Send + 'static>(
	db: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	op: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> aidash_application::Result<T> + Send,
) -> T {
	db.transact(outside, ws, op).await.unwrap()
}

async fn start(db: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> RunAuthority {
	change(db, outside, ws, |s, now| {
		let requester = s.workspace.owner_identity_id;
		let agent = s.register_agent(
			requester,
			NewSpecialist {
				agent: AgentRef {
					agent_id: "reader".into(),
					agent_version: "1.0.0".into(),
				},
				name: "Reader".into(),
				instructions: "Read the receipt.".into(),
				uses: Default::default(),
			},
			now,
		)?;
		let new = NewTask {
			id: Uuid::new_v4().into(),
			workspace_id: ws,
			requester,
			title: "Check receipt".into(),
			goal: GoalText::parse("Report the receipt number")?,
			limits: TaskLimits {
				initial_participants: 1,
				..Default::default()
			},
			duty_event_id: None,
		};
		let task = s.start_task(new, &[agent], now)?;
		let run = *s.tasks[&task].runs.keys().next().unwrap();
		s.acquire(task, run, "original", Duration::minutes(2), now)
	})
	.await
}

async fn take_over(db: &Store, outside: &mut OutsideTx, first: RunAuthority) -> RunAuthority {
	let ws = first.workspace_id;
	change(db, outside, ws, |s, now| {
		s.task_mut(first.task_id)?
			.runs
			.get_mut(&first.run_id)
			.unwrap()
			.lease_expires_at = Some(now);
		Ok(())
	})
	.await;
	let next = change(db, outside, ws, |s, now| {
		s.acquire(
			first.task_id,
			first.run_id,
			"replacement",
			Duration::minutes(2),
			now,
		)
	})
	.await;
	assert!(next.generation > first.generation);
	next
}

fn reserve(authority: RunAuthority) -> NewReservation {
	NewReservation {
		attempt_id: Uuid::new_v4().into(),
		authority,
		purpose: Purpose::Work,
		request_digest: "e".repeat(64),
		estimate_nanocredits: 100_000,
	}
}

fn route(name: &str) -> InferenceRoute {
	InferenceRoute {
		model: name.into(),
		connection_id: None,
	}
}

fn report(nanocredits: i64, input: u64) -> ReportedUsage {
	ReportedUsage {
		input_tokens: Some(input),
		output_tokens: Some(3),
		cache_read_tokens: Some(2),
		cost: Some(ProviderCost {
			nanocredits,
			upstream_nanocredits: None,
		}),
		..Default::default()
	}
}

#[tokio::test]
async fn retried_model_calls_record_late_usage_once_under_the_original_owner() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let initial = reserve(first);
		let original = initial.attempt_id;
		change(&db, outside, ws, |s, now| {
			s.reserve_inference(initial, route("first"), now)
		})
		.await;
		let retry = reserve(take_over(&db, outside, first).await);
		let second = retry.attempt_id;
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.reconcile_stale_dispatches(now)?, [original]);
			s.reserve_inference(retry, route("alternate"), now)
		})
		.await;
		for expected in [true, false] {
			let changed = change(&db, outside, ws, |s, now| {
				s.record_usage(original, report(70_000, 5), now)
			})
			.await;
			assert_eq!(changed, expected);
		}
		change(&db, outside, ws, |s, now| {
			assert_eq!(
				s.reservations[&original].execution_generation,
				first.generation
			);
			assert_eq!(s.reservations[&original].run_id, first.run_id);
			assert_eq!(s.inference_usage[&original].route, route("first"));
			assert_eq!(s.inference_usage[&original].input_tokens, Some(5));
			assert_eq!(s.reservations[&second].state, ReservationState::Dispatched);
			assert_eq!(s.allowance(now).reserved_nanocredits, 100_000);
			assert!(s.record_usage(second, report(30_000, 10), now)?);
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.inference_usage[&second].route, route("alternate"));
			assert_eq!(s.inference_usage[&second].input_tokens, Some(10));
			assert_eq!(s.allowance(now).spent_nanocredits, 100_000);
			assert_eq!(s.allowance(now).reserved_nanocredits, 0);
			Ok(())
		})
		.await;
	})
	.await;
}

#[tokio::test]
async fn usage_records_complete_once_and_stale_dispatches_become_unknown() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let [done, pending, unsent] = std::array::from_fn(|_| reserve(first));
		let [a, b, c] = [done.attempt_id, pending.attempt_id, unsent.attempt_id];
		change(&db, outside, ws, |s, now| {
			for new in [done, pending, unsent] {
				s.reserve_inference(new, route("primary"), now)?;
			}
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert!(s.record_usage(a, report(55, 120), now)?);
			assert!(s.release_unsent(c, now)?);
			assert!(s.reconcile_stale_dispatches(now)?.is_empty());
			Ok(())
		})
		.await;
		take_over(&db, outside, first).await;
		change(&db, outside, ws, |s, now| {
			assert!(!s.record_usage(a, report(999, 777), now)?);
			assert_eq!(s.reconcile_stale_dispatches(now)?, [b]);
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert!(s.reconcile_stale_dispatches(now)?.is_empty());
			assert_eq!(s.reservations[&b].state, ReservationState::Unknown);
			assert_eq!(s.reservations[&c].state, ReservationState::Rejected);
			assert_eq!(s.allowance(now).spent_nanocredits, 55);
			assert_eq!(s.allowance(now).reserved_nanocredits, 100_000);
			let usage = &s.inference_usage[&a];
			assert_eq!(
				(
					usage.input_tokens,
					usage.output_tokens,
					usage.cache_read_tokens
				),
				(Some(120), Some(3), Some(2))
			);
			Ok(())
		})
		.await;
	})
	.await;
}

#[tokio::test]
async fn a_charged_attempt_is_recovered_and_never_charged_twice() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let new = reserve(start(&db, outside, ws).await);
		let first = new.attempt_id;
		let reserve_once =
			|s: &mut WorkspaceState, now| s.reserve_inference(new.clone(), route("primary"), now);
		assert!(matches!(
			change(&db, outside, ws, reserve_once).await,
			Reserved::Fresh(_)
		));
		assert_eq!(
			change(&db, outside, ws, reserve_once).await,
			Reserved::Recovered(ReservationState::Dispatched)
		);
		let mut changed = new.clone();
		changed.request_digest = "7".repeat(64);
		let mismatched = db
			.transact(outside, ws, |s, now| {
				s.reserve_inference(changed, route("primary"), now)
			})
			.await;
		let Err(aidash_application::Error::ToolRefused(refusal)) = mismatched else {
			panic!("a charged attempt cannot be reused with a different digest");
		};
		assert!(matches!(
			*refusal,
			ReceiptRefusal::Work(WorkRefusal::Budget(BudgetRefusal::OtherRequest))
		));
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.allowance(now).reserved_nanocredits, 100_000);
			assert!(s.record_usage(first, report(19, 8), now)?);
			Ok(())
		})
		.await;
		assert_eq!(
			change(&db, outside, ws, reserve_once).await,
			Reserved::Recovered(ReservationState::Completed)
		);
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.reservations.len(), 1);
			assert_eq!(s.allowance(now).spent_nanocredits, 19);
			assert_eq!(s.allowance(now).reserved_nanocredits, 0);
			Ok(())
		})
		.await;
	})
	.await;
}

#[tokio::test]
async fn lease_fencing_and_uncertain_effect_reconciliation() {
	let (_fixture, db, ws, owner) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let new = reserve(first);
		let attempt = new.attempt_id;
		let action = Action {
			connection_id: Uuid::new_v4().into(),
			request: None,
			operation: "send".into(),
			target: "inbox".into(),
			payload: Payload {
				destination: "mail.example".into(),
				arguments: json!({"text":"Hello"}),
			},
			effect: CallEffect::Changes,
			claim: None,
			attempt_id: Some(attempt),
		};
		let op = change(&db, outside, ws, |s, now| {
			s.add_connection(
				owner,
				ConnectionScope {
					connection_id: action.connection_id,
					workspace_id: ws,
					destinations: ["mail.example".into()].into(),
					operations: ["send".into()].into(),
					revoked_at: None,
				},
			)?;
			s.reserve_inference(new, route("primary"), now)?;
			s.reserve_external(first, action.clone(), now)
		})
		.await;
		change(&db, outside, ws, |s, now| {
			let consent = s.task(first.task_id)?.consents[0].id;
			s.decide_consent(owner, first.task_id, consent, &op.call(), true, now)
		})
		.await;
		let decision = change(&db, outside, ws, |s, now| {
			s.dispatch_external(first, op.id, action.effect, now)
		})
		.await;
		let DispatchDecision::Send(permit) = decision else {
			panic!("approved dispatch")
		};
		let replacement = take_over(&db, outside, first).await;
		change(&db, outside, ws, |s, now| {
			let task = s.task(first.task_id)?;
			let grant = task
				.grants
				.iter()
				.find(|g| g.execution_generation == first.generation)
				.unwrap();
			assert!(grant.revoked_at.is_some());
			assert!(s.heartbeat(first, Duration::minutes(2), now).is_err());
			let same = s.reserve_external(replacement, action.clone(), now)?;
			assert_eq!(same.id, op.id);
			assert_eq!(same.state, OperationState::DispatchedOutcomeUnknown);
			assert!(s.take_dispatch(replacement, op.id, None, now).is_err());
			assert!(
				s.dispatch_external(replacement, op.id, action.effect, now)
					.is_err()
			);
			assert_eq!(
				s.answer_operation(
					owner,
					first.task_id,
					op.id,
					Answer::SaysNotDelivered("Nothing arrived".into()),
					now
				)?,
				Answered::StillUnknown
			);
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			let operation = &s.task(first.task_id)?.operations[0];
			assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
			assert_eq!(operation.reports.len(), 1);
			assert_eq!(s.allowance(now).reserved_nanocredits, 100_000);
			let receipt = VerifiedReceipt::new(
				permit.dispatch(),
				Receipt {
					source: ReceiptSource::ServiceRecord,
					reference: "message-123".into(),
					outcome: ReceiptOutcome::Succeeded,
					supplied_by: None,
					recorded_at: now,
				},
				ReceiptCheck::ReadAtService,
			)?;
			assert_eq!(
				s.settle_external(first.task_id, op.id, receipt, now)?,
				Settlement::First(ReceiptOutcome::Succeeded)
			);
			assert!(s.settle(attempt, 65, now)?);
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			let operations = &s.task(first.task_id)?.operations;
			assert_eq!(operations.len(), 1);
			assert_eq!(operations[0].state, OperationState::Succeeded);
			assert_eq!(operations[0].attempt_id, Some(attempt));
			assert_eq!(operations[0].receipts[0].reference, "message-123");
			assert_eq!(operations[0].reports.len(), 1);
			assert_eq!(s.allowance(now).spent_nanocredits, 65);
			assert!(
				s.dispatch_external(replacement, op.id, action.effect, now)
					.is_err()
			);
			Ok(())
		})
		.await;
	})
	.await;
}

#[tokio::test]
async fn submitted_version_survives_author_retirement_and_judge_replacement() {
	use aidash_application::work_claims::ClaimProgress;
	use aidash_domain::{
		TaskStatus,
		artifact::{CompletedRange, NewArtifact},
		candidate::{Submission, Submitted},
		external_operations::ClaimHold,
		ids::GoalRevision,
		judgment::{Applied, AttemptState, Verdict},
		task::{Leave, help::Admission},
		work_claims::{Acquisition, ClaimedResource},
	};
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let author = start(&db, outside, ws).await;
		let task = author.task_id;
		let (peer, hold, published) = change(&db, outside, ws, |s, now| {
			let pin = s.task(task)?.agents[0].clone();
			let Admission::Joined(peer) = s.request_help(author, pin, "Read the number", 1, now)?
			else {
				panic!("expected a peer")
			};
			let resource = ClaimedResource::new(task, "page", "1", "input-v3")?;
			let (claim_id, Acquisition::Granted(claim_generation)) =
				s.claim_work(author, resource, now)?
			else {
				panic!("expected claim")
			};
			let hold = ClaimHold {
				claim_id,
				claim_generation,
			};
			let result = s.publish(
				author,
				NewArtifact {
					id: Uuid::new_v4().into(),
					name: "receipt.txt".into(),
					sha256: "a".repeat(64),
					size_bytes: 12,
					storage_key: "report/1".into(),
					media_type: "text/plain".into(),
					input_version: None,
					completed_range: Some(CompletedRange::new("page", 1, 1)?),
					files_manifest: None,
				},
				Some(hold),
				now,
			)?;
			Ok((peer.id, hold, result.reference()))
		})
		.await;
		let reader = change(&db, outside, ws, |s, now| {
			let claim = &s.task(task)?.claims[0];
			assert_eq!(
				claim.hard_cap_at - claim.initial_granted_at,
				Duration::minutes(30)
			);
			assert_eq!(
				claim.expires_at - claim.initial_granted_at,
				Duration::minutes(5)
			);
			s.renew_claim(author, hold, ClaimProgress::Published(published), now)?;
			s.acquire(task, peer, "reader", Duration::minutes(2), now)
		})
		.await;
		let submit = |answer: &str, replaces| Submission {
			id: Uuid::new_v4().into(),
			goal_revision: GoalRevision::FIRST,
			answer_text: answer.into(),
			artifact_versions: vec![published],
			replaces,
		};
		let first = change(&db, outside, ws, |s, now| {
			assert_eq!(s.task(task)?.renewals.len(), 1);
			assert!(
				s.renew_claim(author, hold, ClaimProgress::Published(published), now)
					.is_err()
			);
			s.leave(author, Leave::Retire, now)?;
			let Submitted::Pending(id) = s.submit(reader, submit("receipt #34", None), now)? else {
				panic!("expected new submission")
			};
			Ok(id)
		})
		.await;
		let replacement = change(&db, outside, ws, |s, now| {
			assert!(s.task(task)?.claims[0].released_at.is_some());
			let Submitted::Pending(id) =
				s.submit(reader, submit("receipt #34B", Some(first)), now)?
			else {
				panic!("expected replacement")
			};
			Ok(id)
		})
		.await;
		let judge = change(&db, outside, ws, |s, now| {
			let judgments = &s.task(task)?.judgments;
			assert_eq!(judgments.len(), 2);
			assert_eq!(judgments[0].state, AttemptState::Discarded);
			s.acquire(
				task,
				judgments[1].judge_run_id,
				"judge",
				Duration::minutes(2),
				now,
			)
		})
		.await;
		let outcome = change(&db, outside, ws, |s, now| {
			s.verdict(
				judge,
				Verdict::Met {
					reason: "Checked the exact receipt.".into(),
				},
				now,
			)
		})
		.await;
		assert_eq!(outcome, Applied::Completed);
		change(&db, outside, ws, |s, _| {
			let saved = s.task(task)?;
			assert_eq!(saved.task.status, TaskStatus::Completed);
			assert_eq!(saved.task.started_judgment_attempts, 2);
			let deliverable = saved.outcome().unwrap().deliverable.unwrap();
			assert_eq!(deliverable.id, replacement);
			assert_eq!(deliverable.artifact_versions, [published]);
			assert_eq!(
				saved.artifacts[0].input_version.as_deref(),
				Some("input-v3")
			);
			Ok(())
		})
		.await;
	})
	.await;
}

#[tokio::test]
async fn a_released_wait_preserves_input_and_presents_the_question_once() {
	use aidash_domain::{BoardEntryKind, message::NewMessage, task::Leave};
	let (_fixture, db, ws, person) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let (task, run) = (first.task_id, first.run_id);
		let files = json!({"files":[{"id":Uuid::new_v4(),"version":1,"path":"receipt.txt"}]});
		let prompt = change(&db, outside, ws, |s, now| {
			let saved = s.task_mut(task)?;
			saved.duty_input = Some(files.clone());
			saved.contexts.insert(run, json!({"offset":19}));
			s.leave(first, Leave::ForHuman, now)?;
			s.post_person(
				person,
				task,
				NewMessage {
					id: Uuid::new_v4().into(),
					reply_to: None,
					board_kind: Some(BoardEntryKind::Question),
					body: "Who signed the receipt?".into(),
					artifact_refs: vec![],
				},
				now,
			)
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert!(s.task(task)?.released_waits.is_empty());
			s.answer_run(task, run, person, json!(null), now)
		})
		.await;
		let second = change(&db, outside, ws, |s, now| {
			let saved = s.task(task)?;
			assert!(saved.released_waits.contains(&run));
			assert_eq!(saved.duty_input.as_ref(), Some(&files));
			assert_eq!(saved.contexts[&run], json!({"offset":19}));
			let next = s.acquire(task, run, "reader", Duration::minutes(2), now)?;
			assert_eq!(
				s.task_mut(task)?.wait_inputs.remove(&run),
				Some(json!(null))
			);
			let turn = s.turn(next, now)?.unwrap();
			assert_eq!(turn.notices.len(), 1);
			assert_eq!(turn.board.unwrap().latest, [prompt.id]);
			Ok(next)
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert!(s.task(task)?.released_waits.is_empty());
			assert!(s.task(task)?.wait_inputs.is_empty());
			assert!(s.turn(second, now)?.is_none());
			Ok(())
		})
		.await;
	})
	.await;
}
