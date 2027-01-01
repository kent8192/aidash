//! ADR 0286: one record for each external action, and nobody's word against a receipt.
use crate::connections::{HOST, call, connection_scope, usable};
use crate::fixtures::*;
use aidash_domain::budgets::{Charge, NewReservation, Payment, Purpose, Reservation, Reserved};
use aidash_domain::consent::{CallEffect, Consent, ConsentRefusal, WorkspaceConnection};
use aidash_domain::external_operations::{
	Answer, Answered, Cover, DispatchChecks, ExternalOperation, InitiatingEvent, Joined,
	NewOperation, OperationKey, OperationRefusal, OperationState, Payload, Receipt, ReceiptCheck,
	ReceiptOutcome, ReceiptSource, Settlement, VerifiedReceipt,
};
use aidash_domain::message::{Message, NewMessage};
use aidash_domain::task::{Actor, RunAuthority, RunKind, RunRefusal, Task, TaskRun};
use aidash_domain::workspace::{Access, Workspace};
use aidash_domain::{Error, Result};
use chrono::{DateTime, Utc};
use rstest::rstest;
use serde_json::{Value, json};

/// Who sends, with the authority it holds.
type By<'a> = (&'a TaskRun, &'a RunAuthority);

pub fn mail(text: &str) -> Value {
	json!({ "to": "team@example.com", "text": text })
}

fn duty_task() -> Task {
	let mut task = task();
	task.duty_event_id = Some(id(0x70));
	task
}

fn wanted(n: u128, event: InitiatingEvent, arguments: &Value, effect: CallEffect) -> NewOperation {
	NewOperation {
		id: id(n),
		key: OperationKey::new(event, &call(arguments)),
		payload: payload(arguments),
		effect,
		claim: None,
		attempt_id: None,
	}
}

fn payload(arguments: &Value) -> Payload {
	Payload {
		destination: HOST.into(),
		arguments: arguments.clone(),
	}
}

fn reserve(new: NewOperation, by: By<'_>, now: DateTime<Utc>) -> Result<ExternalOperation> {
	ExternalOperation::reserve(new, usable(&connection_scope()), by.0, by.1, now)
}

/// A mail the Requester has to agree to.
pub fn asked_for(task: &Task, by: By<'_>, arguments: &Value) -> ExternalOperation {
	let event = InitiatingEvent::of_task(task);
	reserve(
		wanted(0x80, event, arguments, CallEffect::Changes),
		by,
		at(0),
	)
	.unwrap()
}

/// A mail with the Requester's consent, ready to leave.
fn reserved(task: &Task, by: By<'_>, text: &str) -> (ExternalOperation, Consent) {
	let mut operation = asked_for(task, by, &mail(text));
	let consent = agreed(&mut operation, task, at(0));
	(operation, consent)
}

/// The Requester agrees to what `operation` would send now.
fn agreed(operation: &mut ExternalOperation, task: &Task, now: DateTime<Utc>) -> Consent {
	let mut consent = Consent::ask(id(0x85), operation, now);
	consent
		.decide(requester(), task, &operation.call(), true, now)
		.unwrap();
	operation
		.consented(cover(&consent, task, Some(requester())), now)
		.unwrap();
	consent
}

fn cover<'a>(consent: &'a Consent, task: &'a Task, decider: Option<Access>) -> Cover<'a> {
	Cover::Exact {
		consent,
		task,
		decider,
	}
}

/// Send, if every check holds. Returns whether the call left.
fn send(
	operation: &mut ExternalOperation,
	consent: &Consent,
	by: By<'_>,
	now: DateTime<Utc>,
) -> Result<()> {
	operation
		.dispatch(
			DispatchChecks {
				dispatcher: by.0,
				authority: by.1,
				claim: None,
				connection: usable(&connection_scope()),
				cover: Some(cover(consent, &duty_task(), Some(requester()))),
			},
			now,
		)
		.map(drop)
}

fn receipt(source: ReceiptSource, outcome: ReceiptOutcome) -> Receipt {
	Receipt {
		source,
		reference: "msg-1".into(),
		outcome,
		supplied_by: None,
		recorded_at: at(0),
	}
}

fn from_service(operation: &ExternalOperation, outcome: ReceiptOutcome) -> VerifiedReceipt {
	VerifiedReceipt::new(
		operation.last_dispatch().unwrap(),
		receipt(ReceiptSource::ServiceRecord, outcome),
		ReceiptCheck::ReadAtService,
	)
	.unwrap()
}

/// Another Run, or the same one, asks for the same action with `payload`.
fn join(
	operation: &mut ExternalOperation,
	payload: &Payload,
	by: By<'_>,
	now: DateTime<Utc>,
) -> Result<Joined> {
	operation.join(payload, usable(&connection_scope()), by.0, by.1, now)
}

/// Two Agents answer one Duty event with the same notification: they find one record, one of them
/// sends, and a stale Worker neither sends nor commits.
#[test]
fn external_op_concurrent_duty_race_single_dispatch_and_takeover_egress_cut() {
	let task = duty_task();
	let (mut first, stale) = working(&task, 1, at(0));
	let (second, second_authority) = working(&task, 2, at(0));
	let (mut operation, consent) = reserved(&task, (&first, &stale), "Build 7 failed");
	let same = wanted(
		0x81,
		InitiatingEvent::of_task(&task),
		&mail("Build 7 failed"),
		CallEffect::Changes,
	);
	// The unique key is the same, so the second insert finds the first record.
	assert_eq!(same.key, operation.key);
	let second_by = (&second, &second_authority);
	assert_eq!(
		join(&mut operation, &same.payload, second_by, at(0)).unwrap(),
		Joined::Same
	);
	assert!(
		send(
			&mut operation,
			&consent,
			(&second, &second_authority),
			at(0)
		)
		.is_err()
	);
	// While its dispatcher lives, the right to send stays with it.
	assert!(
		operation
			.take_over(&first, &second, &second_authority, at(1))
			.is_err()
	);

	// The first Worker is lost before it sends; another one takes the Run over.
	let current = first.acquire("worker-2", LEASE, at(2)).unwrap();
	operation
		.take_over(&first.clone(), &first, &current, at(2))
		.unwrap();
	assert!(send(&mut operation, &consent, (&first, &stale), at(2)).is_err());
	send(&mut operation, &consent, (&first, &current), at(2)).unwrap();
	assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);

	// Nobody sends it a second time, the one that sent it included.
	assert!(send(&mut operation, &consent, (&first, &current), at(2)).is_err());
	assert!(operation.rearm(&first, &current, at(2)).is_err());

	// A late receipt settles it once, though its Run has ended.
	first.stop();
	let response = VerifiedReceipt::new(
		operation.last_dispatch().unwrap(),
		receipt(ReceiptSource::Response, ReceiptOutcome::Succeeded),
		ReceiptCheck::SameConnection,
	)
	.unwrap();
	assert_eq!(
		operation.settle(response.clone(), at(9)).unwrap(),
		Settlement::First(ReceiptOutcome::Succeeded)
	);
	assert_eq!(
		operation.settle(response, at(10)).unwrap(),
		Settlement::Repeated
	);
	assert_eq!(operation.receipts.len(), 2);

	// A person who asks for the same text again asks for another effect.
	let request = Message::post(
		NewMessage {
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: id(0x40),
			reply_to: None,
			board_kind: None,
			body: "Send it again, please.".into(),
			artifact_refs: vec![],
		},
		Actor::Person(requester()),
		&task,
		None,
		&[],
		at(11),
	)
	.unwrap();
	let repeat = InitiatingEvent::of_request(&task, &request).unwrap();
	let again = wanted(0x82, repeat, &mail("Build 7 failed"), CallEffect::Changes);
	assert_ne!(again.key, operation.key);
	assert!(
		reserve(again, (&second, &second_authority), at(1)).is_ok(),
		"a distinct request is a distinct action"
	);
}

/// Lose the reply and make the service's record inconclusive. A person's report of non-delivery
/// sends nothing again, and the late receipt settles the one call and its one charge.
#[test]
fn external_op_lost_reply_human_nondelivery_no_resend_late_receipt_q55() {
	let task = task();
	let (mut first, first_authority) = working(&task, 1, at(0));
	let (second, second_authority) = working(&task, 2, at(0));
	let (mut operation, consent) = reserved(&task, (&first, &first_authority), "Report is ready");
	let Reserved::Fresh(mut charge) = Reservation::take(
		None,
		NewReservation {
			attempt_id: id(0x90),
			tenant_id: shared_tenant().id,
			authority: first_authority,
			purpose: Purpose::Participant,
			request_digest: operation.arguments_sha256.clone(),
			payment: Payment::Metered,
		},
		at(0),
	)
	.unwrap() else {
		panic!("the first reservation is fresh")
	};
	send(&mut operation, &consent, (&first, &first_authority), at(0)).unwrap();

	let absent = receipt(ReceiptSource::ServiceRecord, ReceiptOutcome::NotSent);
	let dispatch = operation.last_dispatch().unwrap();
	assert!(
		VerifiedReceipt::new(dispatch, absent, ReceiptCheck::Inconclusive).is_err(),
		"an empty search result proves nothing"
	);
	let answer = Answer::SaysNotDelivered("They never got it.".into());
	assert_eq!(
		operation.answer(requester(), &task, answer, at(5)).unwrap(),
		Answered::StillUnknown
	);
	assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
	assert_eq!(operation.reports.len(), 1);

	// The holder changes, and still nobody may send.
	retire(&mut first, &first_authority, at(1));
	assert!(
		operation
			.take_over(&first, &second, &second_authority, at(1))
			.is_err()
	);
	assert!(
		send(
			&mut operation,
			&consent,
			(&second, &second_authority),
			at(1)
		)
		.is_err()
	);
	assert!(operation.rearm(&second, &second_authority, at(1)).is_err());
	assert_eq!(charge.charge(), Charge::Pending, "nobody settles it yet");

	// Independent work goes on; only what needs this outcome waits.
	assert!(operation.holds_up_dependents());
	publish(
		new_artifact(0x30, "unrelated"),
		None,
		&task,
		(&second, &second_authority),
		at(1),
	);

	let late = from_service(&operation, ReceiptOutcome::Succeeded);
	assert_eq!(
		operation.settle(late, at(60)).unwrap(),
		Settlement::First(ReceiptOutcome::Succeeded)
	);
	assert!(charge.settle(Some(70), at(60)).unwrap());
	assert!(!charge.settle(Some(70), at(61)).unwrap());
	assert_eq!(charge.charge(), Charge::Known { nanocredits: 70 });
	assert_eq!(operation.state, OperationState::Succeeded);
}

/// A person can bring a receipt that holds at the service. Where it shows that nothing left, the
/// call may leave again; where a person stopped the work first, nothing brings it back.
#[rstest]
#[case::receipt_alone(false)]
#[case::after_a_stop(true)]
fn a_person_can_stop_dependent_work_or_bring_a_receipt_that_holds(#[case] stop: bool) {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (mut operation, consent) = reserved(&task, by, "Report is ready");
	send(&mut operation, &consent, by, at(0)).unwrap();
	if stop {
		let answered = operation.answer(owner(), &task, Answer::StopDependentWork, at(1));
		assert_eq!(answered.unwrap(), Answered::Stopped);
		// Stopping work here says nothing about what happened there.
		assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
		assert!(!operation.holds_up_dependents());
	}
	let supplied = VerifiedReceipt::new(
		operation.last_dispatch().unwrap(),
		receipt(ReceiptSource::PersonSupplied, ReceiptOutcome::NotSent),
		ReceiptCheck::ReadAtService,
	)
	.unwrap();
	operation
		.answer(requester(), &task, Answer::Receipt(supplied), at(1))
		.unwrap();
	assert_eq!(operation.state, OperationState::DefinitelyNotSent);

	let again = operation.rearm(&run, &authority, at(1));
	if stop {
		let stopped = OperationRefusal::Stopped {
			operation: operation.id,
		};
		assert_eq!(refusal(again.unwrap_err()), stopped.clone().into());
		let other = payload(&mail("Another text"));
		let joined = join(&mut operation, &other, by, at(1));
		assert_eq!(refusal(joined.unwrap_err()), stopped.into());
	} else {
		// It leaves under the same record and the consent that still holds.
		again.unwrap();
		send(&mut operation, &consent, by, at(1)).unwrap();
	}
}

/// What shows that the first try never left says nothing about the second one. Presented again, it
/// must not open the way to a third.
#[test]
fn a_receipt_about_an_earlier_try_settles_no_later_one() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (mut operation, consent) = reserved(&task, by, "Report is ready");
	send(&mut operation, &consent, by, at(0)).unwrap();
	let never_left = from_service(&operation, ReceiptOutcome::NotSent);
	operation.settle(never_left.clone(), at(1)).unwrap();
	operation.rearm(&run, &authority, at(1)).unwrap();
	send(&mut operation, &consent, by, at(1)).unwrap();

	assert_eq!(
		operation.settle(never_left, at(1)).unwrap(),
		Settlement::Repeated
	);
	// Checked against the second try, it is the same evidence, whoever brings it and how it is
	// written.
	for source in [ReceiptSource::ServiceRecord, ReceiptSource::PersonSupplied] {
		let mut same = receipt(source, ReceiptOutcome::NotSent);
		same.reference = format!(" {}\n", same.reference);
		let dispatch = operation.last_dispatch().unwrap();
		let same = VerifiedReceipt::new(dispatch, same, ReceiptCheck::ReadAtService).unwrap();
		assert_eq!(
			operation
				.answer(requester(), &task, Answer::Receipt(same), at(1))
				.unwrap(),
			Answered::Settled(Settlement::Repeated)
		);
	}
	assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
	assert!(operation.rearm(&run, &authority, at(1)).is_err());
	assert_eq!(operation.receipts.len(), 4, "they are kept all the same");
	let late = from_service(&operation, ReceiptOutcome::Succeeded);
	assert_eq!(
		operation.settle(late, at(5)).unwrap(),
		Settlement::First(ReceiptOutcome::Succeeded)
	);
}

/// A receipt settles the operation it was checked for. One about another call, even of the same
/// Task, settles nothing here.
#[test]
fn a_receipt_of_another_operation_settles_nothing() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (mut operation, consent) = reserved(&task, by, "Report is ready");
	send(&mut operation, &consent, by, at(0)).unwrap();
	let event = InitiatingEvent::of_task(&task);
	let new = wanted(0x81, event, &mail("Another one"), CallEffect::KnownRead);
	let mut other = reserve(new, by, at(0)).unwrap();
	send(&mut other, &consent, by, at(0)).unwrap();

	let foreign = from_service(&other, ReceiptOutcome::NotSent);
	assert!(operation.settle(foreign.clone(), at(1)).is_err());
	assert!(
		operation
			.answer(requester(), &task, Answer::Receipt(foreign), at(1))
			.is_err()
	);
	assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
	assert!(operation.receipts.is_empty());
}

/// A Goal judge examines and a Dreaming Run writes notes. Neither they nor a Run of another Task
/// reserve, take over, send or send again.
#[rstest]
#[case::goal_judge(RunKind::GoalJudge, 0x20)]
#[case::dreaming(RunKind::Dreaming, 0x20)]
#[case::another_task(RunKind::Participant, 0x21)]
fn only_a_participant_of_the_task_acts_outside(#[case] kind: RunKind, #[case] of_task: u128) {
	let task = task();
	let mut its_task = task.clone();
	its_task.id = id(of_task);
	let (run, authority) = working_as(&its_task, 0xF0, kind, at(0));
	let by = (&run, &authority);
	let (first, first_authority) = working(&task, 1, at(0));
	let (mut operation, consent) = reserved(&task, (&first, &first_authority), "Report is ready");
	let (mut unsent, sent) = (operation.clone(), &mut operation);
	send(sent, &consent, (&first, &first_authority), at(0)).unwrap();
	let not_sent = from_service(sent, ReceiptOutcome::NotSent);
	sent.settle(not_sent, at(0)).unwrap();

	let new = wanted(
		0x81,
		InitiatingEvent::of_task(&task),
		&mail("Report is ready"),
		CallEffect::KnownRead,
	);
	for refused in [
		reserve(new, by, at(0)).map(drop),
		join(&mut unsent, &payload(&mail("Another text")), by, at(0)).map(drop),
		send(&mut unsent, &consent, by, at(0)),
		unsent.take_over(&first, &run, &authority, at(0)),
		sent.rearm(&run, &authority, at(0)),
	] {
		assert_eq!(
			refusal(refused.unwrap_err()),
			RunRefusal::NotAParticipant.into()
		);
	}
	let artifact = aidash_domain::artifact::Artifact::publish(
		new_artifact(0x30, "draft"),
		None,
		&task,
		&run,
		&authority,
		None,
		at(0),
	);
	assert_eq!(
		refusal(artifact.unwrap_err()),
		RunRefusal::NotAParticipant.into()
	);
}

#[test]
fn an_answer_about_another_task_or_from_a_bystander_is_refused() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let (mut operation, _) = reserved(&task, (&run, &authority), "Report is ready");
	let mut stop = |by, task: &Task| operation.answer(by, task, Answer::StopDependentWork, at(1));
	assert!(stop(bystander(), &task).unwrap_err().is_forbidden());
	let mut other = task.clone();
	other.id = id(0x21);
	assert!(matches!(stop(owner(), &other), Err(Error::Invalid(_))));
}

/// The same words to another host are no repeat of the same call either. A host the Connection
/// does not allow is not even a proposal, so it holds nothing up.
#[test]
fn another_host_for_the_same_action_is_a_conflict() {
	let task = duty_task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (mut operation, consent) = reserved(&task, by, "Build 7 failed");
	let elsewhere = Payload {
		destination: "mirror.example.com".into(),
		..payload(&mail("Build 7 failed"))
	};
	let refused = join(&mut operation, &elsewhere, by, at(1));
	assert_eq!(
		refusal(refused.unwrap_err()),
		ConsentRefusal::OutsideScope.into()
	);
	assert_eq!(operation.state, OperationState::Reserved);
	let mut wider = connection_scope();
	wider.destinations.insert("mirror.example.com".into());
	assert_eq!(
		operation
			.join(&elsewhere, usable(&wider), &run, &authority, at(1))
			.unwrap(),
		Joined::Conflict
	);
	assert!(send(&mut operation, &consent, by, at(1)).is_err());
}

/// Other arguments for the same intent wait for a person, before anything has left.
#[test]
fn a_conflicting_payload_is_decided_before_dispatch_and_refused_after_it() {
	let task = duty_task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (mut operation, mut former) = reserved(&task, by, "Build 7 failed");
	let other = mail("Build 7 is broken");
	assert_eq!(
		join(&mut operation, &payload(&other), by, at(1)).unwrap(),
		Joined::Conflict
	);
	assert!(send(&mut operation, &former, by, at(1)).is_err());

	let mut pick =
		|arguments: &Value| operation.pick_payload(requester(), &task, &call(arguments), at(1));
	assert!(pick(&mail("Nobody proposed this")).is_err());
	pick(&other).unwrap();
	assert_eq!(operation.arguments_json, other);
	// Picking the words is no consent to send them, and the consent to the former words is void.
	assert!(send(&mut operation, &former, by, at(1)).is_err());
	let stale = operation.consented(cover(&former, &task, Some(requester())), at(1));
	assert_eq!(
		refusal(stale.unwrap_err()),
		ConsentRefusal::OtherCall.into()
	);
	assert!(former.invalidate_if_changed(&operation));
	let consent = agreed(&mut operation, &task, at(1));
	assert!(!consent.clone().invalidate_if_changed(&operation));
	send(&mut operation, &consent, by, at(1)).unwrap();
	assert!(join(&mut operation, &payload(&mail("Third text")), by, at(1)).is_err());
	assert_eq!(operation.state, OperationState::DispatchedOutcomeUnknown);
	assert_eq!(operation.arguments_json, other);
}

/// The Connection is revoked, was read for another Workspace, or whoever agreed has left between
/// the consent and the send. Nothing leaves.
#[rstest]
#[case::revoked(Some(at(1)), shared_workspace(), Some(requester()))]
#[case::for_a_sibling_workspace(None, sibling_workspace(), Some(requester()))]
#[case::decider_left(None, shared_workspace(), None)]
#[case::answered_by_someone_else(None, shared_workspace(), Some(owner()))]
fn access_and_consent_are_read_again_when_the_call_leaves(
	#[case] revoked_at: Option<DateTime<Utc>>,
	#[case] caller: Workspace,
	#[case] decider: Option<Access>,
) {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let (mut operation, consent) = reserved(&task, (&run, &authority), "Report is ready");
	let mut scope = connection_scope();
	scope.revoked_at = revoked_at;
	let connection = scope.for_workspace(&caller).unwrap();
	let mut dispatch = |connection: WorkspaceConnection<'_>, cover| {
		operation
			.dispatch(
				DispatchChecks {
					dispatcher: &run,
					authority: &authority,
					claim: None,
					connection,
					cover,
				},
				at(1),
			)
			.map(drop)
	};
	assert!(dispatch(connection, Some(cover(&consent, &task, decider))).is_err());
	assert!(
		dispatch(usable(&connection_scope()), None).is_err(),
		"an operation that needed a consent does not leave without one"
	);
	assert_eq!(operation.state, OperationState::Reserved);
}

/// A consent to one call covers no other, however alike the two are.
#[test]
fn a_consent_covers_only_the_operation_it_was_asked_for() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let by = (&run, &authority);
	let (_, consent) = reserved(&task, by, "Report is ready");
	let request = Message::post(
		NewMessage {
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: id(0x40),
			reply_to: None,
			board_kind: None,
			body: "Send it once more.".into(),
			artifact_refs: vec![],
		},
		Actor::Person(requester()),
		&task,
		None,
		&[],
		at(1),
	)
	.unwrap();
	let event = InitiatingEvent::of_request(&task, &request).unwrap();
	let new = wanted(0x81, event, &mail("Report is ready"), CallEffect::Changes);
	let mut repeat = reserve(new, by, at(1)).unwrap();
	assert_eq!(repeat.call(), consent.call, "the calls are equal");
	let covered = repeat.consented(cover(&consent, &task, Some(requester())), at(1));
	assert_eq!(
		refusal(covered.unwrap_err()),
		ConsentRefusal::OtherCall.into()
	);
}

#[test]
fn an_agents_message_is_no_request_for_a_repeat() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let message = Message::post(
		NewMessage {
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: id(0x40),
			reply_to: None,
			board_kind: None,
			body: "Send it again.".into(),
			artifact_refs: vec![],
		},
		Actor::Run(&run, &authority),
		&task,
		None,
		&[],
		at(1),
	)
	.unwrap();
	assert!(InitiatingEvent::of_request(&task, &message).is_err());
}

/// A person's request in one Task is no request in another, so it opens no way around the record
/// that exists there.
#[test]
fn a_request_belongs_to_the_task_it_was_made_in() {
	let task = task();
	let mut other = task.clone();
	other.id = id(0x21);
	let elsewhere = Message::post(
		NewMessage {
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: id(0x40),
			reply_to: None,
			board_kind: None,
			body: "Send it again, please.".into(),
			artifact_refs: vec![],
		},
		Actor::Person(requester()),
		&other,
		None,
		&[],
		at(1),
	)
	.unwrap();
	assert!(InitiatingEvent::of_request(&task, &elsewhere).is_err());
	assert!(InitiatingEvent::of_request(&other, &elsewhere).is_ok());
}
