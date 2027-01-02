use super::*;
use crate::{
	OutsideTx,
	test_support::{MemoryRepository, connect, in_tenant, participants},
};
use aidash_domain::{
	RunPhase,
	budgets::{Charge, NewReservation, Payment, Purpose},
	consent::AdvanceGrant,
	duties::{Definition, Delivery, EventInput},
	external_operations::{Dispatch, Receipt, ReceiptCheck, ReceiptOutcome},
	identity::Principal,
	work_claims::{Acquisition, ClaimedResource},
};
use chrono::Duration;
use std::sync::atomic::{AtomicUsize, Ordering};

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn fixture() -> (WorkspaceState, Vec<RunAuthority>, Action) {
	let (mut state, runs) = participants(2, NOW);
	let connection_id = connect(&mut state, "mail", &["mail.example"], &["send"], NOW);
	let action = Action {
		connection_id,
		request: None,
		operation: "send".into(),
		target: "inbox".into(),
		payload: Payload {
			destination: "mail.example".into(),
			arguments: json!({"text":"hello"}),
		},
		effect: CallEffect::Changes,
		claim: None,
		attempt_id: None,
	};
	(state, runs, action)
}

fn approve(state: &mut WorkspaceState, op: &ExternalOperation, now: DateTime<Utc>) {
	let owner = state.tenant.owner_identity_id;
	let pending = state
		.approvals(owner)
		.unwrap()
		.into_iter()
		.find_map(|p| match p {
			Approval::Consent { consent, .. } if consent.operation_id == op.id => Some(consent.id),
			_ => None,
		})
		.unwrap();
	state
		.decide_consent(owner, op.key.task_id, pending, &op.call(), true, now)
		.unwrap();
}

fn dispatch(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	id: OperationId,
	now: DateTime<Utc>,
) -> Dispatch {
	let DispatchDecision::Send(permit) = state
		.dispatch_external(auth, id, CallEffect::Changes, now)
		.unwrap()
	else {
		panic!("expected a dispatch permit")
	};
	permit.dispatch()
}

fn service_receipt(dispatch: Dispatch, outcome: ReceiptOutcome) -> VerifiedReceipt {
	VerifiedReceipt::new(
		dispatch,
		Receipt {
			source: ReceiptSource::ServiceRecord,
			reference: Uuid::new_v4().to_string(),
			supplied_by: None,
			recorded_at: NOW,
			outcome,
		},
		ReceiptCheck::ReadAtService,
	)
	.unwrap()
}

struct Sender<'a> {
	repo: &'a MemoryRepository,
	calls: AtomicUsize,
	observation: TransportOutcome,
}

#[async_trait::async_trait]
impl OperationTransport for Sender<'_> {
	async fn send(&self, _outside: &mut OutsideTx, permit: DispatchPermit) -> TransportReport {
		let snapshot = self.repo.snapshot();
		let task = &snapshot.tasks[&permit.authority().task_id];
		let op = &task.operations[0];
		assert_eq!(op.last_dispatch(), Some(permit.dispatch()));
		assert_eq!(op.state, OperationState::DispatchedOutcomeUnknown);
		assert_eq!(permit.into_arguments(), json!({"text":"hello"}));
		self.calls.fetch_add(1, Ordering::SeqCst);
		TransportReport {
			observation: self.observation,
			reference: Uuid::new_v4().to_string(),
			// A tool cannot give itself a retry.
			output: json!({"not_delivered":true}),
			retry_after: Some(std::time::Duration::from_secs(7)),
		}
	}
}

#[tokio::test]
async fn transport_outcomes_commit_before_io_and_never_resend_on_lost_or_failed_responses() {
	use OperationState::{DefinitelyNotSent, DispatchedOutcomeUnknown, FailedAfterSend, Succeeded};
	use TransportOutcome::*;
	OutsideTx::test_root(async |outside| {
		for (observation, expected) in [
			(BeforeSend, DefinitelyNotSent),
			(Http(422), FailedAfterSend),
			(Http(429), DefinitelyNotSent),
			(Http(204), Succeeded),
			(Http(500), DispatchedOutcomeUnknown),
			(LostResponse, DispatchedOutcomeUnknown),
			(McpSetupFailure, DefinitelyNotSent),
			(McpHttpFailure(503), DispatchedOutcomeUnknown),
			(McpHttpFailure(429), DefinitelyNotSent),
			(McpRpcError(-32000), DispatchedOutcomeUnknown),
			(McpResult { is_error: true }, FailedAfterSend),
			(McpResult { is_error: false }, Succeeded),
		] {
			let (mut state, runs, action) = fixture();
			let op = state
				.reserve_external(runs[0], action.clone(), NOW)
				.unwrap();
			assert_eq!(
				state.reserve_external(runs[1], action, NOW).unwrap().id,
				op.id
			);
			approve(&mut state, &op, NOW);
			let repo = MemoryRepository::new(state);
			let sender = Sender {
				repo: &repo,
				calls: AtomicUsize::new(0),
				observation,
			};
			let reply = send_external(outside, &repo, &sender, runs[0], op.id, CallEffect::Changes)
				.await
				.unwrap();
			let OperationReply::Observed {
				state, retry_after, ..
			} = reply
			else {
				panic!("expected an observation")
			};
			assert_eq!(state, expected, "{observation:?}");
			assert_eq!(retry_after.is_some(), expected == DefinitelyNotSent);
			for auth in &runs {
				assert!(
					send_external(outside, &repo, &sender, *auth, op.id, CallEffect::Changes)
						.await
						.is_err()
				);
			}
			let task = &repo.snapshot().tasks[&runs[0].task_id];
			assert_eq!(task.operations.len(), 1);
			assert_eq!(task.operations[0].state, expected);
			assert_eq!(sender.calls.load(Ordering::SeqCst), 1);
		}
	})
	.await;
}

#[test]
fn a_person_cannot_release_an_unknown_operation_or_answer_another_dispatch_with_its_receipt() {
	let (mut state, runs, mut action) = fixture();
	let (auth, peer) = (runs[0], runs[1]);
	let owner = state.tenant.owner_identity_id;
	let attempt_id = Uuid::new_v4().into();
	state
		.reserve(
			NewReservation {
				attempt_id,
				tenant_id: state.tenant.id,
				authority: auth,
				purpose: Purpose::Participant,
				request_digest: aidash_domain::registry::digest(&action.payload.arguments),
				payment: Payment::Metered,
			},
			NOW,
		)
		.unwrap();
	action.attempt_id = Some(attempt_id);
	let op = state.reserve_external(auth, action.clone(), NOW).unwrap();
	approve(&mut state, &op, NOW);
	let first = dispatch(&mut state, auth, op.id, NOW);
	state.wait_external(auth, op.id, NOW).unwrap();
	let report = Answer::SaysNotDelivered("nothing arrived".into());
	assert_eq!(
		state
			.answer_operation(owner, auth.task_id, op.id, report, NOW)
			.unwrap(),
		Answered::StillUnknown
	);
	assert!(state.take_dispatch(peer, op.id, None, NOW).is_err());
	action.attempt_id = None;
	let same = state.reserve_external(peer, action.clone(), NOW).unwrap();
	assert_eq!(same.id, op.id);
	assert_eq!(same.attempt_id, Some(attempt_id));
	assert_eq!(state.reservations[&attempt_id].charge(), Charge::Pending);
	assert_eq!(same.state, OperationState::DispatchedOutcomeUnknown);
	assert_eq!(same.reports.len(), 1);
	let task = &state.tasks[&auth.task_id];
	assert_eq!(task.runs[&auth.run_id].phase, RunPhase::WaitingForOperation);
	assert_eq!(task.runs[&peer.run_id].phase, RunPhase::Running);

	action.target = "another".into();
	let other = state.reserve_external(peer, action, NOW).unwrap();
	approve(&mut state, &other, NOW);
	dispatch(&mut state, peer, other.id, NOW);
	let proof = Receipt {
		source: ReceiptSource::PersonSupplied,
		reference: "service/receipt".into(),
		supplied_by: Some(owner),
		recorded_at: NOW,
		outcome: ReceiptOutcome::Succeeded,
	};
	assert!(VerifiedReceipt::new(first, proof.clone(), ReceiptCheck::Inconclusive).is_err());
	let receipt = VerifiedReceipt::new(first, proof, ReceiptCheck::Signature).unwrap();
	assert!(
		state
			.answer_operation(
				owner,
				auth.task_id,
				other.id,
				Answer::Receipt(receipt.clone()),
				NOW
			)
			.is_err()
	);
	let result = state
		.answer_operation(owner, auth.task_id, op.id, Answer::Receipt(receipt), NOW)
		.unwrap();
	assert_eq!(
		result,
		Answered::Settled(Settlement::First(ReceiptOutcome::Succeeded))
	);
	assert_eq!(
		state.tasks[&auth.task_id].runs[&auth.run_id].phase,
		RunPhase::Ready
	);
	assert!(state.settle(attempt_id, Some(65), NOW).unwrap());
	let late = service_receipt(first, ReceiptOutcome::Succeeded);
	assert_eq!(
		state
			.settle_external(auth.task_id, op.id, late, NOW)
			.unwrap(),
		Settlement::Repeated
	);
	assert!(!state.settle(attempt_id, Some(65), NOW).unwrap());
	assert_eq!(state.spending(NOW).spent_nanocredits, 65);
	state
		.answer_operation(
			owner,
			auth.task_id,
			other.id,
			Answer::StopDependentWork,
			NOW,
		)
		.unwrap();
	let stopped = &state.tasks[&auth.task_id].operations[1];
	assert!(stopped.is_stopped());
	assert_eq!(stopped.state, OperationState::DispatchedOutcomeUnknown);
}

#[test]
fn a_conflict_invalidates_the_original_consent_and_the_choice_still_requires_approval() {
	let (mut state, runs, mut action) = fixture();
	let auth = runs[0];
	let owner = state.tenant.owner_identity_id;
	let op = state.reserve_external(auth, action.clone(), NOW).unwrap();
	let old = state.tasks[&auth.task_id].consents[0].id;
	action.payload.arguments = json!({"text":"changed"});
	let conflict = state
		.reserve_external(runs[1], action.clone(), NOW)
		.unwrap();
	assert_eq!(conflict.state, OperationState::PayloadConflict);
	assert!(
		state
			.decide_consent(owner, auth.task_id, old, &op.call(), true, NOW)
			.is_err()
	);
	assert!(
		state
			.dispatch_external(auth, op.id, CallEffect::Changes, NOW)
			.is_err()
	);
	let call = ExactCall::new(
		action.connection_id,
		&action.payload.destination,
		&action.operation,
		&action.target,
		&action.payload.arguments,
	)
	.unwrap();
	let pending = state
		.pick_payload(owner, auth.task_id, op.id, &call, NOW)
		.unwrap();
	assert_ne!(pending, old);
	assert!(
		state
			.decide_consent(owner, auth.task_id, pending, &op.call(), true, NOW)
			.is_err()
	);
	let mut changed = call.clone();
	changed.target = "another".into();
	assert!(
		state
			.decide_consent(owner, auth.task_id, pending, &changed, true, NOW)
			.is_err()
	);
	state.wait_external(auth, op.id, NOW).unwrap();
	state
		.decide_consent(owner, auth.task_id, pending, &call, true, NOW)
		.unwrap();
	let current = state
		.acquire(
			auth.task_id,
			auth.run_id,
			"recovered",
			Duration::minutes(5),
			NOW,
		)
		.unwrap();
	assert!(
		state
			.dispatch_external(auth, op.id, CallEffect::Changes, NOW)
			.is_err()
	);
	let DispatchDecision::Send(permit) = state
		.dispatch_external(current, op.id, CallEffect::Changes, NOW)
		.unwrap()
	else {
		panic!("the exact approval should suffice")
	};
	assert_eq!(permit.call(), &call);
	assert_eq!(permit.into_arguments(), action.payload.arguments);
}

#[test]
fn a_new_holder_needs_the_current_grant_and_only_a_not_sent_receipt_allows_retry() {
	let (mut state, runs, mut action) = fixture();
	let (first, second) = (runs[0], runs[1]);
	let resource = ClaimedResource::new(first.task_id, "notification", "invoice", "v1").unwrap();
	let (claim_id, grant) = state.claim_work(first, resource.clone(), NOW).unwrap();
	let Acquisition::Granted(claim_generation) = grant else {
		panic!("first grant")
	};
	let original = ClaimHold {
		claim_id,
		claim_generation,
	};
	action.claim = Some(original);
	let op = state.reserve_external(first, action, NOW).unwrap();
	approve(&mut state, &op, NOW);
	let now = NOW + Duration::minutes(5);
	assert!(
		state
			.dispatch_external(first, op.id, CallEffect::Changes, now)
			.is_err()
	);
	state.leave(first, Leave::Retire, now).unwrap();
	let (_, grant) = state.claim_work(second, resource, now).unwrap();
	let Acquisition::Granted(claim_generation) = grant else {
		panic!("successor")
	};
	let successor = ClaimHold {
		claim_id,
		claim_generation,
	};
	assert!(
		state
			.take_dispatch(second, op.id, Some(original), now)
			.is_err()
	);
	assert!(state.take_dispatch(second, op.id, None, now).is_err());
	state
		.take_dispatch(second, op.id, Some(successor), now)
		.unwrap();
	let sent = dispatch(&mut state, second, op.id, now);
	assert!(
		state
			.take_dispatch(second, op.id, Some(successor), now)
			.is_err()
	);
	let receipt = service_receipt(sent, ReceiptOutcome::NotSent);
	state
		.settle_external(second.task_id, op.id, receipt.clone(), now)
		.unwrap();
	state
		.take_dispatch(second, op.id, Some(successor), now)
		.unwrap();
	let retry = dispatch(&mut state, second, op.id, now);
	assert_ne!(sent, retry);
	assert_eq!(
		state
			.settle_external(second.task_id, op.id, receipt, now)
			.unwrap(),
		Settlement::Repeated
	);
	assert_eq!(
		state.tasks[&second.task_id].operations[0].state,
		OperationState::DispatchedOutcomeUnknown
	);
	let success = service_receipt(retry, ReceiptOutcome::Succeeded);
	state
		.settle_external(second.task_id, op.id, success, now)
		.unwrap();
	// A wait registered after delivery still wakes the original Run.
	state.wait_external(second, op.id, now).unwrap();
	assert_eq!(
		state.tasks[&second.task_id].runs[&second.run_id].phase,
		RunPhase::Ready
	);
}

#[test]
fn duty_dispatch_rechecks_advance_expiry_and_connection_revocation() {
	let (mut state, runs, action) = fixture();
	let owner = state.tenant.owner_identity_id;
	let definition: Definition = serde_json::from_value(json!({
		"title":"Notify","goal":"Send the receipt", "connection_id": action.connection_id,
		"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger":{"trigger_kind":"webhook","trigger_config":{}}
	}))
	.unwrap();
	let duty = state
		.draft_duty(Principal::Person(owner), definition.clone(), NOW)
		.unwrap();
	state.enable_duty(owner, duty, &definition, NOW).unwrap();
	let expires_at = NOW + Duration::minutes(1);
	let grant = AdvanceGrant {
		connection_id: action.connection_id,
		destination: action.payload.destination.clone(),
		operation: action.operation.clone(),
		target: action.target.clone(),
		expires_at,
	};
	let consent = state
		.grant_advance_consent(owner, duty, grant, NOW)
		.unwrap();
	state
		.record_event(
			duty,
			EventInput {
				external_event_key: "event".into(),
				payload: json!({}),
			},
			None,
			NOW,
		)
		.unwrap();
	let agents = state.tasks[&runs[0].task_id].agents.clone();
	let Delivery::Started(start) = state.deliver_duty(duty, &agents, None, NOW).unwrap() else {
		panic!("eligible delivery")
	};
	let task = start.task.id;
	let run = *state.tasks[&task].runs.keys().next().unwrap();
	let auth = state
		.acquire(task, run, "worker", Duration::minutes(4), NOW)
		.unwrap();
	let op = state.reserve_external(auth, action.clone(), NOW).unwrap();
	assert_eq!(op.consent, Some(CoveredBy::AdvanceConsent(consent)));
	assert!(matches!(
		state
			.dispatch_external(auth, op.id, CallEffect::Changes, expires_at)
			.unwrap(),
		DispatchDecision::ConsentRequired(_)
	));
	approve(&mut state, &op, expires_at);
	in_tenant(&mut state, expires_at, |tenant| {
		tenant.revoke_connection(owner, action.connection_id, expires_at)
	})
	.unwrap();
	assert!(
		state
			.dispatch_external(auth, op.id, CallEffect::Changes, expires_at)
			.is_err()
	);
	assert!(state.reserve_external(auth, action, expires_at).is_err());
}

#[tokio::test]
async fn a_missing_service_record_never_proves_non_delivery() {
	struct ServiceRecord;
	#[async_trait::async_trait]
	impl OperationReceiptVerifier for ServiceRecord {
		async fn verify(
			&self,
			_outside: &mut OutsideTx,
			operation: &ExternalOperation,
			reference: &str,
		) -> Result<Option<(ReceiptOutcome, ReceiptCheck)>> {
			Ok((reference == format!("rejected/{}", operation.id))
				.then_some((ReceiptOutcome::NotSent, ReceiptCheck::ReadAtService)))
		}
	}
	let (mut state, runs, action) = fixture();
	let auth = runs[0];
	let owner = state.tenant.owner_identity_id;
	let op = state.reserve_external(auth, action, NOW).unwrap();
	approve(&mut state, &op, NOW);
	dispatch(&mut state, auth, op.id, NOW);
	let repo = MemoryRepository::new(state);
	let submission = |reference| ReceiptSubmission {
		workspace_id: auth.workspace_id,
		task_id: auth.task_id,
		operation_id: op.id,
		reference,
	};
	OutsideTx::test_root(async |outside| {
		let unverified = attach_receipt(
			outside,
			&repo,
			&ServiceRecord,
			owner,
			submission("missing".into()),
		)
		.await;
		assert!(unverified.is_err());
		assert_eq!(repo.exclusive_transactions(), 0);
		assert_eq!(
			repo.snapshot().tasks[&auth.task_id].operations[0].state,
			OperationState::DispatchedOutcomeUnknown
		);
		let accepted = attach_receipt(
			outside,
			&repo,
			&ServiceRecord,
			owner,
			submission(format!("rejected/{}", op.id)),
		)
		.await
		.unwrap();
		assert_eq!(
			accepted,
			Answered::Settled(Settlement::First(ReceiptOutcome::NotSent))
		);
		assert_eq!(repo.exclusive_transactions(), 1);
		assert_eq!(
			repo.snapshot().tasks[&auth.task_id].operations[0].state,
			OperationState::DefinitelyNotSent
		);
	})
	.await;
}

#[test]
fn an_intentional_repeat_needs_a_persons_new_request_and_fresh_consent() {
	let (mut state, runs, mut action) = fixture();
	let auth = runs[0];
	let owner = state.tenant.owner_identity_id;
	let original = state.reserve_external(auth, action.clone(), NOW).unwrap();
	approve(&mut state, &original, NOW);
	dispatch(&mut state, auth, original.id, NOW);
	let message = || aidash_domain::message::NewMessage {
		recipient_run_ids: vec![],
		priority: Default::default(),
		reason: None,
		task_seq: 0,
		id: Uuid::new_v4().into(),
		reply_to: None,
		board_kind: None,
		body: "Send the same notification again".into(),
		artifact_refs: vec![],
	};
	action.request = Some(state.post_run(auth, message(), NOW).unwrap().id);
	assert!(state.reserve_external(auth, action.clone(), NOW).is_err());
	action.request = Some(
		state
			.post_person(owner, auth.task_id, message(), NOW)
			.unwrap()
			.id,
	);
	let repeat = state.reserve_external(auth, action, NOW).unwrap();
	assert_ne!(repeat.id, original.id);
	assert_eq!(repeat.state, OperationState::ConsentPending);
	assert!(
		state
			.dispatch_external(auth, repeat.id, CallEffect::Changes, NOW)
			.is_err()
	);
	approve(&mut state, &repeat, NOW);
	dispatch(&mut state, auth, repeat.id, NOW);
	assert_eq!(state.tasks[&auth.task_id].operations.len(), 2);
}

#[test]
fn a_new_private_disclosure_requires_consent_even_for_a_previously_known_read() {
	let (mut state, runs, mut action) = fixture();
	let auth = runs[0];
	action.effect = CallEffect::KnownRead;
	let op = state.reserve_external(auth, action, NOW).unwrap();
	assert_eq!(op.state, OperationState::Reserved);
	assert!(matches!(
		state
			.dispatch_external(auth, op.id, CallEffect::Discloses, NOW)
			.unwrap(),
		DispatchDecision::ConsentRequired(_)
	));
	approve(&mut state, &op, NOW);
	let task = state.task_mut(auth.task_id).unwrap();
	task.operations[0].arguments_json = json!({"secret": "changed after consent"});
	assert!(
		state
			.dispatch_external(auth, op.id, CallEffect::Discloses, NOW)
			.is_err()
	);
}

#[test]
fn urgent_invalidates_only_unsent_intents_and_never_retries_an_unknown_dispatch() {
	use aidash_domain::{NoticePriority, ids::GoalRevision, message::NewMessage, task::GoalText};
	let (mut state, runs, action) = fixture();
	let (a, b) = (runs[0], runs[1]);
	let owner = state.tenant.owner_identity_id;
	let op = state.reserve_external(a, action.clone(), NOW).unwrap();
	approve(&mut state, &op, NOW);
	state
		.post_run(
			b,
			NewMessage {
				id: Uuid::new_v4().into(),
				priority: NoticePriority::Urgent,
				recipient_run_ids: vec![a.run_id],
				reason: Some("invalid premise".into()),
				body: "Check the destination".into(),
				board_kind: None,
				reply_to: None,
				artifact_refs: vec![],
				task_seq: 0,
			},
			NOW,
		)
		.unwrap();
	assert_eq!(
		state.tasks[&a.task_id].operations[0].state,
		OperationState::DefinitelyNotSent
	);
	assert!(
		state
			.dispatch_external(a, op.id, CallEffect::Changes, NOW)
			.is_err()
	);
	state.turn(a, NOW).unwrap();
	state.take_dispatch(a, op.id, None, NOW).unwrap();
	assert!(matches!(
		state
			.dispatch_external(a, op.id, CallEffect::Changes, NOW)
			.unwrap(),
		DispatchDecision::ConsentRequired(_)
	));
	approve(&mut state, &op, NOW);
	let sent = dispatch(&mut state, a, op.id, NOW);
	let other = state
		.reserve_external(
			b,
			Action {
				target: "other".into(),
				..action
			},
			NOW,
		)
		.unwrap();
	approve(&mut state, &other, NOW);
	state
		.revise_goal(
			a.task_id,
			owner,
			GoalRevision::FIRST,
			GoalText::parse("Check the recipient").unwrap(),
			NOW,
		)
		.unwrap();
	let ops = &state.tasks[&a.task_id].operations;
	assert_eq!(ops[0].state, OperationState::DispatchedOutcomeUnknown);
	assert_eq!(ops[0].last_dispatch(), Some(sent));
	assert_eq!(ops[1].state, OperationState::DefinitelyNotSent);
	assert_eq!(ops[1].settled_at, Some(NOW));
	assert_eq!(
		ops[1].receipts.last().map(|r| r.outcome),
		Some(ReceiptOutcome::NotSent)
	);
	assert!(state.take_dispatch(a, op.id, None, NOW).is_err());
	assert!(
		state
			.dispatch_external(a, op.id, CallEffect::Changes, NOW)
			.is_err()
	);
	state
		.settle_external(
			a.task_id,
			op.id,
			service_receipt(sent, ReceiptOutcome::Succeeded),
			NOW,
		)
		.unwrap();
	assert_eq!(
		state.tasks[&a.task_id].operations[0].state,
		OperationState::Succeeded
	);
}

#[test]
fn two_investigations_cannot_send_the_same_reminder() {
	let (mut state, runs, action) = fixture();
	let first = runs[0];
	let new = aidash_domain::task::NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester: state.tenant.owner_identity_id,
		title: "Second investigation".into(),
		goal: state.tasks[&first.task_id].goals[0].text.clone(),
		limits: Default::default(),
		duty_event_id: None,
	};
	let task = state.start_task(new, &[], NOW).unwrap();
	let run = *state.tasks[&task].runs.keys().next().unwrap();
	let other = state
		.acquire(task, run, "worker", Duration::minutes(2), NOW)
		.unwrap();
	let op = state.reserve_external(first, action.clone(), NOW).unwrap();
	approve(&mut state, &op, NOW);
	dispatch(&mut state, first, op.id, NOW);
	let mut changed = action;
	changed.payload.arguments = json!({"text":"rewritten reminder"});
	assert!(state.reserve_external(other, changed.clone(), NOW).is_err());
	changed.target = "another inbox".into();
	state.reserve_external(other, changed, NOW).unwrap();
}
