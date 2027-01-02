//! Exercise separate committed transactions, including reopening the
//! operation and its reservation under a replacement execution generation.
use crate::{
	Store,
	database::test_root,
	models::TaskRuns,
	testing::{connect, hire, in_tenant, tenant_of, workspace},
};
use aidash_application::{
	OutsideTx,
	configurator::{
		AuthorKind, ConfiguratorMessage, ConfiguratorRepository, ConfiguratorSession, Entry, Turn,
	},
	coordination::{InferenceRoute, InferenceUsage, Spending, WorkspaceState},
	external_operations::{Action, DispatchDecision},
	ports::WorkspaceRepository,
	registry::{ConnectionState, INFERENCE, ModelDraft, ModelSource},
	workspaces::Settings,
};
use aidash_domain::{
	RunAuthority, RunKind, RunPhase, WorkspaceId,
	budgets::{
		AttemptRefusal, BudgetMonth, Charge, NewReservation, Payment, Purpose, Reservation,
		ReservationState, Reserved,
	},
	consent::CallEffect,
	external_operations::{
		Answer, Answered, OperationState, Payload, Receipt, ReceiptCheck, ReceiptOutcome,
		ReceiptSource, Settlement, VerifiedReceipt,
	},
	ids::ConnectionId,
	provider::usage::{ProviderCost, ReportedUsage},
	refusal::WorkRefusal,
	scaling::ActionableUnits,
	task::{GoalText, Leave, NewTask, TaskLimits, WaitReason},
	tool::ReceiptRefusal,
};
use aidash_harness::execution::terminal;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;

mod coordination;

async fn change<T: Send + 'static>(
	db: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	op: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> aidash_application::Result<T> + Send,
) -> T {
	db.transact(outside, ws, op).await.unwrap()
}

async fn start(db: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> RunAuthority {
	start_named(db, outside, ws, "reader").await
}

async fn start_named(
	db: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	name: &str,
) -> RunAuthority {
	let agent = hire(db, outside, ws, name, "Read the receipt.").await;
	change(db, outside, ws, |s, now| {
		let requester = s.tenant.owner_identity_id;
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

async fn reserve(db: &Store, outside: &mut OutsideTx, authority: RunAuthority) -> NewReservation {
	NewReservation {
		tenant_id: tenant_of(db, outside, authority.workspace_id).await,
		attempt_id: Uuid::new_v4().into(),
		authority,
		purpose: Purpose::Participant,
		request_digest: "e".repeat(64),
		payment: Payment::Included,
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
		let initial = reserve(&db, outside, first).await;
		let original = initial.attempt_id;
		change(&db, outside, ws, |s, now| {
			s.reserve_inference(initial, route("first"), now)
		})
		.await;
		let replacement = take_over(&db, outside, first).await;
		let retry = reserve(&db, outside, replacement).await;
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
			assert_eq!(s.reservations[&second].charge(), Charge::Pending);
			assert!(s.record_usage(second, report(30_000, 10), now)?);
			Ok(())
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.inference_usage[&second].route, route("alternate"));
			assert_eq!(s.inference_usage[&second].input_tokens, Some(10));
			assert_eq!(
				s.spending(now),
				Spending {
					spent_nanocredits: 100_000,
					input_tokens: 15,
					output_tokens: 6,
					..Default::default()
				}
			);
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
		let done = reserve(&db, outside, first).await;
		let pending = reserve(&db, outside, first).await;
		let unsent = reserve(&db, outside, first).await;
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
			assert_eq!(s.reservations[&b].charge(), Charge::Included);
			let sum = s.spending(now);
			assert_eq!((sum.spent_nanocredits, sum.included_calls), (55, 1));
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

/// The Tenant's sum is made in the database and the Workspace's in memory, by the same rules.
#[tokio::test]
async fn every_kind_of_call_reads_back_and_counts_the_same_for_its_tenant() {
	let (_fixture, db, ws, owner) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let connection = ConnectionId::from(Uuid::new_v4());
		connect(&db, outside, ws, connection, "openrouter.ai", INFERENCE).await;
		let tenant_id = tenant_of(&db, outside, ws).await;
		let written = change(&db, outside, ws, |s, now| {
			for purpose in Purpose::ALL {
				let mut run_id = first.run_id;
				if *purpose != Purpose::Participant {
					// A Run of that kind, which is over.
					let task = s.task_mut(first.task_id)?;
					let mut run = task.runs[&first.run_id].clone();
					run_id = Uuid::now_v7().into();
					run.id = run_id;
					run.role_kind = match purpose {
						Purpose::GoalJudge => RunKind::GoalJudge,
						_ => RunKind::Dreaming,
					};
					run.phase = RunPhase::Stopped;
					run.lease_holder_worker_id = None;
					run.lease_expires_at = None;
					task.runs.insert(run_id, run);
				}
				for payment in Payment::ALL {
					for (state, actual_nanocredits) in [
						(ReservationState::Dispatched, None),
						(ReservationState::Unknown, None),
						(ReservationState::Rejected, Some(0)),
						(ReservationState::Completed, Some(7)),
						(ReservationState::Completed, None),
					] {
						let id = Uuid::new_v4().into();
						let row = Reservation {
							attempt_id: id,
							tenant_id,
							workspace_id: ws,
							task_id: first.task_id,
							run_id,
							execution_generation: first.generation,
							purpose: *purpose,
							month: BudgetMonth::of(now),
							request_digest: "e".repeat(64),
							payment: *payment,
							state,
							actual_nanocredits,
							created_at: now,
							settled_at: matches!(
								state,
								ReservationState::Rejected | ReservationState::Completed
							)
							.then_some(now),
						};
						let usage = InferenceUsage {
							route: InferenceRoute {
								model: "chat".into(),
								connection_id: (*payment == Payment::Metered).then_some(connection),
							},
							input_tokens: Some(10),
							output_tokens: actual_nanocredits.map(|_| 1),
							cache_read_tokens: None,
						};
						s.reservations.insert(id, row);
						s.inference_usage.insert(id, usage);
					}
				}
			}
			Ok(s.reservations.clone())
		})
		.await;
		assert_eq!(written.len(), 45);
		let (read, of_calls) = change(&db, outside, ws, |s, now| {
			Ok((s.reservations.clone(), s.spending(now)))
		})
		.await;
		assert_eq!(read, written);
		// For each purpose: one paid call of each payment, and an unknown and an unpriced one,
		// which cost something unless they are included or have attempts of their own.
		let expected = Spending {
			spent_nanocredits: 63,
			unknown_cost_calls: 6,
			included_calls: 6,
			input_tokens: 450,
			output_tokens: 18,
		};
		assert_eq!(of_calls, expected);

		let asked = Spending {
			spent_nanocredits: 100,
			unknown_cost_calls: 20,
			included_calls: 3,
			input_tokens: 4,
			output_tokens: 5,
		};
		let turn = Turn {
			spending: asked,
			..Default::default()
		};
		let session = db
			.open_session(outside, tenant_id, |_, now| {
				Ok(ConfiguratorSession {
					id: Uuid::now_v7(),
					tenant_id,
					title: String::new(),
					created_by: owner,
					approved_payers: Default::default(),
					created_at: now,
					updated_at: now,
				})
			})
			.await
			.unwrap()
			.id;
		let said = turn.clone();
		db.transact_session(outside, tenant_id, session, move |_, conversation, now| {
			conversation.messages.push(Entry {
				message: ConfiguratorMessage {
					id: Uuid::now_v7(),
					session_id: session,
					sequence: 0,
					author_kind: AuthorKind::Configurator,
					author_id: Some(owner),
					engine: None,
					body: String::new(),
					tool_calls: Vec::new(),
					diffs: Vec::new(),
					action_cards: Vec::new(),
					created_at: now,
				},
				turn: Some(said),
			});
			Ok(())
		})
		.await
		.unwrap();
		let (read, usage) = db
			.transact_session(outside, tenant_id, session, |tenant, conversation, now| {
				let turn = conversation.messages[0].turn.clone();
				Ok((turn, tenant.usage_summary(now)))
			})
			.await
			.unwrap();
		assert_eq!(read, Some(turn));
		assert_eq!(usage.spending, of_calls.and(asked));
	})
	.await;
}

#[tokio::test]
async fn a_charged_attempt_is_recovered_and_never_charged_twice() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let new = reserve(&db, outside, first).await;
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
			ReceiptRefusal::Work(WorkRefusal::Attempt(AttemptRefusal::OtherRequest))
		));
		change(&db, outside, ws, |s, now| {
			assert_eq!(s.reservations[&first].charge(), Charge::Pending);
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
			assert_eq!(s.spending(now).spent_nanocredits, 19);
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
		let new = reserve(&db, outside, first).await;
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
		connect(
			&db,
			outside,
			ws,
			action.connection_id,
			"mail.example",
			"send",
		)
		.await;
		let op = change(&db, outside, ws, |s, now| {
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
			assert_eq!(s.reservations[&attempt].charge(), Charge::Pending);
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
			assert!(s.settle(attempt, Some(65), now)?);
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
			assert_eq!(s.spending(now).spent_nanocredits, 65);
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
	use aidash_domain::{BoardEntryKind, message::NewMessage};
	let (_fixture, db, ws, person) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let (task, run) = (first.task_id, first.run_id);
		let files = json!({"files":[{"id":Uuid::new_v4(),"version":1,"path":"receipt.txt"}]});
		let (prompt, open) = change(&db, outside, ws, |s, now| {
			let saved = s.task_mut(task)?;
			saved.duty_input = Some(files.clone());
			saved.contexts.insert(run, json!({"offset":19}));
			s.leave(first, Leave::Wait(WaitReason::HumanQuestion), now)?;
			let question = |recipients, body: &str| NewMessage {
				recipient_run_ids: recipients,
				priority: Default::default(),
				reason: None,
				task_seq: 0,
				id: Uuid::new_v4().into(),
				reply_to: None,
				board_kind: Some(BoardEntryKind::Question),
				body: body.into(),
				artifact_refs: vec![],
			};
			let directed = s.post_person(
				person,
				task,
				question(vec![run], "Who signed the receipt?"),
				now,
			)?;
			let open = s.post_person(
				person,
				task,
				question(Vec::new(), "Who can check the date?"),
				now,
			)?;
			Ok((directed, open))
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
			assert_eq!(turn.notices[0].kind.message_id(), Some(prompt.id));
			let board = turn.board.unwrap();
			assert_eq!(board.latest, [open.id]);
			assert_eq!(board.latest_question_ids, [open.id]);
			Ok(next)
		})
		.await;
		change(&db, outside, ws, |s, now| {
			assert!(s.task(task)?.released_waits.is_empty());
			assert!(s.task(task)?.wait_inputs.is_empty());
			let inbox = &s.task(task)?.inboxes[&run];
			assert_eq!(inbox.open_question_summarized_seq, open.task_seq);
			assert_eq!(inbox.contiguous_task_seq, open.task_seq);
			assert_eq!(inbox.presented.len(), 1);
			assert!(s.turn(second, now)?.is_none());
			Ok(())
		})
		.await;
	})
	.await;
}

const LEASE: Duration = Duration::minutes(2);

/// How many Slots `ws` asks for, read back from the database.
async fn wanted(db: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> ActionableUnits {
	change(db, outside, ws, |s, now| s.actionable_units(now)).await
}

async fn next(db: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> Option<RunAuthority> {
	change(db, outside, ws, |s, now| s.acquire_next("next", LEASE, now)).await
}

#[tokio::test]
async fn a_throttled_model_call_wakes_and_resumes_after_retry_deadline() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let (task, run) = (first.task_id, first.run_id);
		let due = change(&db, outside, ws, |s, now| {
			s.wait_model_retry(first, Duration::seconds(40), now)?;
			Ok(s.task(task)?.retry_waits[&run])
		})
		.await;
		let waiting = change(&db, outside, ws, |s, _| {
			let state = s.task(task)?;
			Ok((
				state.retry_waits.get(&run).copied(),
				state.runs[&run].clone(),
			))
		})
		.await;
		assert_eq!(
			waiting.0,
			Some(due),
			"another process reads the same deadline"
		);
		assert_eq!(waiting.1.phase, RunPhase::WaitingForOperation);
		assert_eq!(waiting.1.wait_reason, Some(WaitReason::ExternalOperation));
		assert_eq!(wanted(&db, outside, ws).await, ActionableUnits::NONE);
		assert!(next(&db, outside, ws).await.is_none());

		// Only the recorded deadline moves, because the clock is the database's.
		change(&db, outside, ws, |s, now| {
			s.task_mut(task)?
				.retry_waits
				.insert(run, now - Duration::seconds(1));
			Ok(())
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await.released_waits, 1);
		let resumed = next(&db, outside, ws).await.unwrap();
		assert_eq!((resumed.task_id, resumed.run_id), (task, run));
		assert!(resumed.generation > first.generation);
		change(&db, outside, ws, |s, _| {
			let state = s.task(task)?;
			assert!(state.retry_waits.is_empty() && state.wait_keys.is_empty());
			Ok(())
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await.active_runs, 1);
	})
	.await;
}

#[tokio::test]
async fn an_unbound_model_wait_stays_idle_until_a_model_is_enabled() {
	let (_fixture, db, ws, owner) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let local = in_tenant(&db, outside, ws, |t, _| {
			let model = t.registry.model_named("Local").unwrap().id;
			t.disable_model(owner, model)?;
			Ok(model)
		})
		.await;
		let is_waiting = change(&db, outside, ws, |s, now| s.wait_model_unbound(first, now)).await;
		assert!(is_waiting);
		for _ in 0..2 {
			assert_eq!(wanted(&db, outside, ws).await, ActionableUnits::NONE);
			assert!(next(&db, outside, ws).await.is_none());
		}
		in_tenant(&db, outside, ws, |t, _| {
			t.registry.models.get_mut(&local).unwrap().enabled = true;
			Ok(())
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await.released_waits, 1);
		let resumed = next(&db, outside, ws).await.unwrap();
		assert_eq!(resumed.run_id, first.run_id);
	})
	.await;
}

#[tokio::test]
async fn deferred_dreaming_survives_outcome_delivery_and_starts_once_a_model_recovers() {
	let (_fixture, db, ws, owner) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let task = first.task_id;
		let connection = ConnectionId::from(Uuid::new_v4());
		connect(&db, outside, ws, connection, "openrouter.ai", INFERENCE).await;
		in_tenant(&db, outside, ws, |t, now| {
			let free = t.registry.model_named("Local").unwrap().id;
			t.disable_model(owner, free)?;
			let draft = ModelDraft {
				slug: "example/model".into(),
				label: "Paid".into(),
				source: ModelSource::Connection {
					connection_id: connection,
				},
			};
			t.save_model(owner, &draft, now)?;
			t.connection_refused(connection, now, now)
		})
		.await;
		let learn = Settings {
			dreaming_enabled: Some(true),
			..Default::default()
		};
		change(&db, outside, ws, |s, now| {
			s.change_settings(owner, learn, now)?;
			s.stop_task(task, owner, now)
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await.undelivered_outcomes, 1);
		assert!(
			terminal::deliver(outside, &db, &db, &db, ws, task)
				.await
				.unwrap()
		);

		for _ in 0..2 {
			let is_pending =
				change(&db, outside, ws, |s, _| Ok(s.task(task)?.dreaming_pending)).await;
			assert!(is_pending);
			assert_eq!(wanted(&db, outside, ws).await, ActionableUnits::NONE);
			assert!(next(&db, outside, ws).await.is_none());
		}

		in_tenant(&db, outside, ws, |t, _| {
			let connection = t.registry.connections.get_mut(&connection).unwrap();
			connection.state = ConnectionState::Active;
			Ok(())
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await.ready_runs, 1);
		let learner = next(&db, outside, ws).await.unwrap();
		change(&db, outside, ws, |s, now| {
			let state = s.task(task)?;
			assert!(!state.dreaming_pending);
			assert_eq!(state.run(learner.run_id)?.role_kind, RunKind::Dreaming);
			s.leave(learner, Leave::Done, now)
		})
		.await;
		assert_eq!(wanted(&db, outside, ws).await, ActionableUnits::NONE);
		assert!(next(&db, outside, ws).await.is_none(), "it learns once");
	})
	.await;
}

/// The Graph View asks for these again and again, so they come without the rest of the row.
/// `a_file_and_the_whole_story_of_a_task_come_back_as_the_client_reads_them` has a past claim.
#[tokio::test]
async fn the_times_and_past_claims_of_runs_are_read_by_themselves() {
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		let first = start(&db, outside, ws).await;
		let task = first.task_id;
		let (rows, past, changed, nobody) = db
			.workspace_tx(outside, ws, async |tx| {
				let past = super::past(tx, ws.get(), task.get()).await?;
				let rows = TaskRuns::rows(tx, ws.get()).await?;
				let changed = super::last_change(tx, ws.get(), task.get()).await?;
				let nobody = super::last_change(tx, ws.get(), Uuid::new_v4()).await?;
				Ok((rows, past, changed, nobody))
			})
			.await
			.unwrap();
		assert_eq!(past.len(), rows.len());
		for row in &rows {
			let known = past.iter().find(|past| past.run == row.id).unwrap();
			assert_eq!(known.times, (row.created_at, row.phase_changed_at));
			assert!(known.claims.is_empty());
		}
		assert_eq!(changed, rows.iter().map(|row| row.updated_at).max());
		assert_eq!(nobody, None);
	})
	.await;
}
