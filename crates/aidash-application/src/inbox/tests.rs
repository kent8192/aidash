use super::*;
use crate::{
	external_operations::Action,
	registry::INFERENCE,
	tenants::{NewWorkspace, change_tenant},
	test_support::{MemoryRepository, add_person, connect, in_tenant, participants},
};
use aidash_domain::{
	RunAuthority, TenantKind, TenantMembership, TenantRole, WorkspaceAccessMode,
	candidate::{GapAnswer, Submission},
	consent::CallEffect,
	duties::{Definition, EventInput},
	external_operations::Payload,
	identity::Principal,
	ids::GoalRevision,
	message::NewMessage,
	task::{AgentRef, GoalText, Leave, MoreRoom, NewTask, TaskLimits},
};
use chrono::Duration;
use serde_json::json;
use std::collections::BTreeSet;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// A Task that a Member asked for, with one Run at work on it.
struct Work {
	state: WorkspaceState,
	requester: IdentityId,
	/// Another Member, who has nothing to settle in it.
	peer: IdentityId,
	run: RunAuthority,
}

impl Work {
	fn new() -> Self {
		let (mut state, _) = participants(1, NOW);
		let requester = add_person(&mut state, TenantRole::Member, NOW);
		let peer = add_person(&mut state, TenantRole::Member, NOW);
		let run = start(&mut state, requester);
		Self {
			state,
			requester,
			peer,
			run,
		}
	}

	/// The one thing that waits for the Requester and for the administrator, and for nobody else.
	fn waits(&self) -> InboxItem {
		let shown = self.state.attention(self.requester, NOW).unwrap();
		let owner = self.state.tenant.owner_identity_id;
		assert_eq!(self.state.attention(owner, NOW).unwrap(), shown);
		assert!(self.state.attention(self.peer, NOW).unwrap().is_empty());
		assert_eq!(shown.len(), 1, "{shown:?}");
		let item = shown.into_iter().next().unwrap();
		assert_eq!(item.task_id, Some(self.run.task_id));
		assert_eq!(item.task_title.as_deref(), Some("Weekly report"));
		assert_eq!(item.workspace_label.as_deref(), Some("Example"));
		item
	}

	fn is_settled(&self) -> bool {
		let shown = self.state.attention(self.requester, NOW).unwrap();
		shown.is_empty()
	}
}

fn start(state: &mut WorkspaceState, requester: IdentityId) -> RunAuthority {
	let new = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester,
		title: "Weekly report".into(),
		goal: GoalText::parse("List the missing pages").unwrap(),
		limits: TaskLimits {
			initial_participants: 1,
			max_all_retired_review_rounds: 0,
			..TaskLimits::default()
		},
		duty_event_id: None,
	};
	let task = state.start_task(new, &[], NOW).unwrap();
	let run = *state.tasks[&task].runs.keys().next().unwrap();
	state
		.acquire(task, run, "worker", Duration::hours(1), NOW)
		.unwrap()
}

fn asks_for_mail(work: &mut Work) -> ExactCall {
	let connection_id = connect(&mut work.state, "mail", &["mail.example"], &["send"], NOW);
	let action = Action {
		request: None,
		connection_id,
		operation: "send".into(),
		target: "finance".into(),
		payload: Payload {
			destination: "mail.example".into(),
			arguments: json!({"text": "hello"}),
		},
		effect: CallEffect::Changes,
		claim: None,
		attempt_id: None,
	};
	let operation = work.state.reserve_external(work.run, action, NOW).unwrap();
	operation.call()
}

#[test]
fn a_call_waits_for_the_consent_of_those_who_may_give_it() {
	let mut work = Work::new();
	let call = asks_for_mail(&mut work);
	let item = work.waits();
	assert_eq!(item.kind, InboxItemKind::Consent);
	assert_eq!(item.summary, "send finance (mail.example)");
	work.state
		.decide_consent(
			work.requester,
			work.run.task_id,
			item.id.into(),
			&call,
			false,
			NOW,
		)
		.unwrap();
	assert!(work.is_settled());
}

#[test]
fn a_question_of_the_judge_waits_until_somebody_answers_it() {
	let mut work = Work::new();
	let submission = Submission {
		id: Uuid::new_v4().into(),
		goal_revision: GoalRevision::FIRST,
		answer_text: "Pages 3 and 4".into(),
		artifact_versions: Vec::new(),
		replaces: None,
	};
	let (task, candidate) = (work.run.task_id, submission.id);
	work.state.submit(work.run, submission, NOW).unwrap();
	let judge = work.state.tasks[&task].judgments[0].judge_run_id;
	let judge = work
		.state
		.acquire(task, judge, "judge", Duration::hours(1), NOW)
		.unwrap();
	let verdict = Verdict::NeedsHuman {
		question: "Which edition?".into(),
		reason: "Only one edition is accessible.".into(),
	};
	work.state.verdict(judge, verdict, NOW).unwrap();

	let item = work.waits();
	assert_eq!(
		(item.kind, item.summary.as_str(), item.id),
		(
			InboxItemKind::JudgeQuestion,
			"Which edition?",
			candidate.get()
		)
	);
	work.state
		.answer_gap(
			task,
			work.requester,
			candidate,
			GapAnswer::Information("The second".into()),
			NOW,
		)
		.unwrap();
	assert!(work.is_settled());
}

#[test]
fn a_question_of_an_agent_waits_until_its_run_goes_on() {
	let mut work = Work::new();
	let question = NewMessage {
		recipient_run_ids: vec![],
		priority: Default::default(),
		reason: None,
		task_seq: 0,
		id: Uuid::new_v4().into(),
		reply_to: None,
		board_kind: Some(BoardEntryKind::Question),
		body: "May I drop the appendix?".into(),
		artifact_refs: Vec::new(),
	};
	let id = question.id.get();
	work.state.post_run(work.run, question, NOW).unwrap();
	assert!(work.is_settled(), "the Run still works");
	work.state
		.leave(work.run, Leave::Wait(WaitReason::HumanQuestion), NOW)
		.unwrap();
	let item = work.waits();
	assert_eq!(
		(item.kind, item.summary.as_str(), item.id),
		(InboxItemKind::JudgeQuestion, "May I drop the appendix?", id)
	);
	let RunAuthority {
		task_id, run_id, ..
	} = work.run;
	work.state
		.answer_run(task_id, run_id, work.requester, json!("yes"), NOW)
		.unwrap();
	assert!(work.is_settled());
}

#[test]
fn a_task_at_its_limits_waits_until_somebody_raises_them() {
	let mut work = Work::new();
	work.state.leave(work.run, Leave::Retire, NOW).unwrap();
	let item = work.waits();
	assert_eq!(item.kind, InboxItemKind::LimitReached);
	assert!(item.summary.contains("How should work continue?"));
	let more = MoreRoom {
		judgment_attempts: 0,
		review_rounds: 1,
	};
	work.state
		.continue_task(work.run.task_id, work.requester, more, NOW)
		.unwrap();
	assert!(work.is_settled());
}

#[test]
fn a_duty_needs_attention_until_somebody_answers_for_it() {
	let mut work = Work::new();
	let owner = work.state.tenant.owner_identity_id;
	let definition: Definition = serde_json::from_value(json!({
		"title": "Mail", "goal": "Read new mail",
		"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger": {"trigger_kind": "webhook", "trigger_config": {}}
	}))
	.unwrap();
	let duty = work
		.state
		.draft_duty(Principal::Run(work.run), definition.clone(), NOW)
		.unwrap();
	let seen = |state: &WorkspaceState, person| -> Vec<(InboxItemKind, String)> {
		state
			.attention(person, NOW)
			.unwrap()
			.into_iter()
			.map(|item| {
				assert_eq!((item.id, item.task_id), (duty.get(), None));
				(item.kind, item.summary)
			})
			.collect()
	};
	let attention = |summary: &str| vec![(InboxItemKind::DutyAttention, summary.to_owned())];
	let review = attention("Mail: Review it to enable it.");
	assert_eq!(seen(&work.state, work.requester), review);
	assert!(
		seen(&work.state, owner).is_empty(),
		"only its Requester can"
	);

	work.state
		.enable_duty(work.requester, duty, &definition, NOW)
		.unwrap();
	assert!(seen(&work.state, work.requester).is_empty());
	let event = EventInput {
		external_event_key: "one".into(),
		payload: json!({}),
	};
	work.state.record_event(duty, event, None, NOW).unwrap();
	in_tenant(&mut work.state, NOW, |tenant| {
		tenant.remove_agent(owner, "reader")
	})
	.unwrap();
	work.state.deliver_duty(duty, &[], None, NOW).unwrap();
	let refused = seen(&work.state, work.requester);
	assert_eq!(refused[0].0, InboxItemKind::DutyAttention);
	assert!(refused[0].1.contains("initial Duty Agent is unavailable"));
	assert_eq!(seen(&work.state, owner), refused);

	in_tenant(&mut work.state, NOW, |tenant| {
		tenant.remove_member(owner, work.requester, NOW)
	})
	.unwrap();
	let orphaned = attention("Mail: Its Requester has left.");
	assert_eq!(seen(&work.state, work.peer), orphaned);
	work.state.take_over_duty(work.peer, duty, NOW).unwrap();
	assert_eq!(seen(&work.state, work.peer), review);
	assert!(seen(&work.state, owner).is_empty());
}

/// Two Tenants of one person. In the first they are a Member of an Open Workspace and know nothing
/// of a Restricted one; in the second they administrate, without being in its Restricted Workspace.
#[tokio::test]
async fn the_inbox_spans_every_tenant_and_workspace_that_is_open_to_a_person() {
	OutsideTx::test_root(async |outside| {
		let mut work = Work::new();
		asks_for_mail(&mut work);
		let (person, first) = (work.requester, work.state.tenant.id);
		let owner = work.state.tenant.owner_identity_id;
		connect(
			&mut work.state,
			"openrouter",
			&["openrouter.ai"],
			&[INFERENCE],
			NOW,
		);
		let store = MemoryRepository::new(work.state);

		let founder = Uuid::new_v4().into();
		let second = crate::tenants::create_shared(
			outside,
			&store,
			founder,
			crate::tenants::NewTenant {
				label: "Second".into(),
				slug: None,
			},
			NOW,
		)
		.await
		.unwrap()
		.0
		.id;
		let mut restricted = Vec::new();
		for (tenant, by) in [(first, owner), (second, founder)] {
			let id = change_tenant(outside, &store, tenant, |state, now| {
				if tenant == second {
					let row = TenantMembership {
						tenant_id: tenant,
						identity_id: person,
						role: TenantRole::Administrator,
						joined_at: now,
					};
					state.members.insert(person, row);
				}
				let model = state.register_model(
					by,
					format!("Local {tenant}"),
					crate::test_support::keyless_model(),
					None,
					now,
				)?;
				let agent = aidash_domain::task::specialist::NewSpecialist {
					agent: AgentRef {
						agent_id: "clerk".into(),
						agent_version: "1".into(),
					},
					name: "Clerk".into(),
					instructions: "Count.".into(),
					engine: aidash_domain::AgentEngine::InternalModel { model_id: model.id },
					uses: Default::default(),
				};
				state.register_agent(by, agent, now)?;
				let new = NewWorkspace {
					label: "Payroll".into(),
					slug: None,
					access_mode: WorkspaceAccessMode::Restricted,
					dreaming_enabled: None,
					network: None,
					member_ids: BTreeSet::new(),
					history_disclosure_accepted: true,
				};
				Ok(state.create_workspace(by, new, now)?.id)
			})
			.await
			.unwrap();
			// Something waits in each of them.
			store
				.transact(outside, id, |state, now| {
					let run = start(state, by);
					state.leave(run, Leave::Retire, now)
				})
				.await
				.unwrap();
			restricted.push(id);
		}
		for tenant in [first, second] {
			store
				.transact_tenant(outside, tenant, |state, now| {
					let person = state.tenant.owner_identity_id;
					let draft = crate::registry::ConnectionDraft {
						name: "Lost".into(),
						provider: "github".into(),
						destinations: Some(["api.github.com".into()].into()),
						operations: Some(["issues.create".into()].into()),
						workspace_scope: None,
					};
					let (id, _) = state.draft_connection(person, draft, now)?;
					let connection = state.registry.connections.get_mut(&id).expect("drafted");
					connection.state = ConnectionState::NeedsReconnection;
					connection.updated_at = now + Duration::minutes(1);
					Ok(())
				})
				.await
				.unwrap();
		}

		let seen = async |outside: &mut OutsideTx, person| {
			let found = inbox(outside, &store, &store, person).await.unwrap();
			assert_eq!(found.total, found.items.len());
			found
				.items
				.into_iter()
				.map(|item| (item.kind, item.tenant_id, item.workspace_label))
				.collect::<Vec<_>>()
		};
		let example = Some("Example".to_owned());
		assert_eq!(
			seen(outside, person).await,
			[
				(InboxItemKind::ConnectionReconnect, second, None),
				(InboxItemKind::Consent, first, example.clone()),
			],
			"the newest first"
		);
		store
			.transact(outside, restricted[1], |state, now| {
				state.join(person, true, now)
			})
			.await
			.unwrap();
		let joined = seen(outside, person).await;
		assert!(joined.contains(&(
			InboxItemKind::LimitReached,
			second,
			Some("Payroll".to_owned())
		)));
		assert_eq!(joined.len(), 3);
		assert_eq!(
			seen(outside, owner).await.len(),
			3,
			"a Connection, a consent and the Task in the Workspace they made"
		);
		assert_eq!(store.tenant(first).unwrap().tenant.kind, TenantKind::Shared);
		assert!(seen(outside, Uuid::new_v4().into()).await.is_empty());
	})
	.await;
}

#[test]
fn independent_work_survives_its_origin_for_the_requester_alone() {
	let mut work = Work::new();
	let task = work.run.task_id;
	let owner = work.state.tenant.owner_identity_id;
	let before = work.state.tasks.len();
	let id = work
		.state
		.propose_task(
			work.run,
			"New work".into(),
			String::from("Review invoices").try_into().unwrap(),
			"An invoice arrived".into(),
			NOW,
		)
		.unwrap();
	assert_eq!(before, work.state.tasks.len());
	work.state.stop_task(task, work.requester, NOW).unwrap();
	for by in [owner, work.peer] {
		assert!(work.state.pending_task(by, task, id).is_err());
		assert!(
			!work
				.state
				.attention(by, NOW)
				.unwrap()
				.iter()
				.any(|item| item.id == id)
		);
	}
	assert!(work.state.pending_task(work.requester, task, id).is_ok());
	assert!(
		work.state
			.attention(work.requester, NOW)
			.unwrap()
			.iter()
			.any(|item| item.id == id && item.kind == InboxItemKind::TaskProposal)
	);
}
