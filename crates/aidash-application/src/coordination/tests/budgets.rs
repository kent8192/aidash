//! What the Tenant, the Workspace and the Task allow, and what raising one of them sets going.
use super::*;
use crate::{
	ports::TenantRepository,
	tenants::{NewWorkspace, TenantSettings, change_tenant},
	test_support::add_person,
	workspaces::Settings,
};
use aidash_domain::{TenantRole, WorkspaceAccessMode, WorkspaceId};
use rstest::rstest;

#[derive(Clone, Copy)]
enum Level {
	Tenant,
	Workspace,
	Task,
}

fn of_workspace(limit: Option<i64>) -> Settings {
	Settings {
		monthly_budget_nanocredits: Some(limit),
		..Settings::default()
	}
}

fn of_tenant(limit: Option<i64>) -> TenantSettings {
	TenantSettings {
		monthly_budget_nanocredits: Some(limit),
		..TenantSettings::default()
	}
}

/// Set one Budget around the Task and leave the others open.
fn limit(ws: &mut WorkspaceState, task: TaskId, level: Level, amount: Option<i64>) {
	let owner = ws.tenant.owner_identity_id;
	match level {
		Level::Tenant => in_tenant(ws, NOW, |tenant| {
			tenant.change_settings(owner, of_tenant(amount), NOW)
		}),
		Level::Workspace => ws.change_settings(owner, of_workspace(amount), NOW),
		Level::Task => ws.change_task_budget(task, owner, amount, NOW),
	}
	.unwrap();
}

/// Every Budget around a call has to have room, and each keeps the judge's part from participants.
#[rstest]
#[case::tenant(&[Level::Tenant], "Tenant")]
#[case::workspace(&[Level::Workspace], "Workspace")]
#[case::task(&[Level::Task], "Task")]
#[case::the_outermost_is_named(&[Level::Task, Level::Workspace, Level::Tenant], "Tenant")]
fn a_call_needs_room_in_each_budget_around_it(#[case] levels: &[Level], #[case] named: &str) {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, task) = (runs[0], runs[0].task_id);
	ws.task_mut(task).unwrap().task.judge_headroom_nanocredits = 4;
	ws.submit(auth, submit("draft"), NOW).unwrap();
	let judge = judge(&mut ws, task);
	for level in levels {
		limit(&mut ws, task, *level, Some(10));
	}
	let refused = charge(&ws, auth, Purpose::Participant, 7);
	let error = ws.reserve(refused, NOW).unwrap_err();
	assert!(matches!(error, Error::BudgetExhausted { stop: false, .. }));
	assert!(
		error.words().contains(&format!("The {named}'s Budget")),
		"{}",
		error.words()
	);
	let paid = charge(&ws, auth, Purpose::Participant, 6);
	ws.reserve(paid, NOW).unwrap();
	let judgment = charge(&ws, judge, Purpose::GoalJudge, 4);
	ws.reserve(judgment, NOW).unwrap();
	let nothing_left = charge(&ws, judge, Purpose::GoalJudge, 1);
	assert!(ws.reserve(nothing_left, NOW).is_err());
}

/// A Task may keep more for its judges than its Workspace has. The other Workspaces are not to pay
/// for that.
#[test]
fn a_workspace_keeps_no_more_of_the_tenants_budget_for_judges_than_it_could_spend() {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, task) = (runs[0], runs[0].task_id);
	ws.task_mut(task).unwrap().task.judge_headroom_nanocredits = 3;
	let shares = |ws: &WorkspaceState| {
		(
			ws.spending(NOW).judge_headroom_nanocredits,
			ws.tenant_share(NOW).judge_headroom_nanocredits,
		)
	};
	assert_eq!(shares(&ws), (3, 3));
	limit(&mut ws, task, Level::Workspace, Some(10));
	let paid = charge(&ws, auth, Purpose::Participant, 6);
	ws.reserve(paid.clone(), NOW).unwrap();
	assert_eq!(shares(&ws), (3, 3));
	ws.task_mut(task).unwrap().task.judge_headroom_nanocredits = 1_000;
	assert_eq!(shares(&ws), (1_000, 4));
	ws.settle(paid.attempt_id, 9, NOW).unwrap();
	assert_eq!(shares(&ws), (1_000, 1));
	limit(&mut ws, task, Level::Workspace, Some(5));
	assert_eq!(shares(&ws), (1_000, 0), "it has spent more than it now may");
}

/// A second Workspace of the same Tenant with a Task at work, beside the one of `participants`.
async fn beside(
	outside: &mut OutsideTx,
	store: &MemoryRepository,
	ws: &WorkspaceState,
) -> (WorkspaceId, RunAuthority) {
	let (owner, tenant) = (ws.tenant.owner_identity_id, ws.tenant.id);
	let id = change_tenant(outside, store, tenant, |state, now| {
		let new = NewWorkspace {
			label: "Second".into(),
			slug: None,
			access_mode: WorkspaceAccessMode::Open,
			dreaming_enabled: None,
			monthly_budget_nanocredits: None,
			member_ids: BTreeSet::new(),
			history_disclosure_accepted: true,
		};
		Ok(state.create_workspace(owner, new, now)?.id)
	})
	.await
	.unwrap();
	let auth = store
		.transact(outside, id, |state, now| {
			let new = task_of(state, owner);
			let task = state.start_task(new, &[], now)?;
			state.task_mut(task)?.task.judge_headroom_nanocredits = 0;
			let run = *state.tasks[&task].runs.keys().next().unwrap();
			state.acquire(task, run, "second", Duration::hours(1), now)
		})
		.await
		.unwrap();
	(id, auth)
}

#[tokio::test]
async fn workspaces_draw_on_one_budget_of_their_tenant() {
	OutsideTx::test_root(async |outside| {
		let (mut ws, runs) = participants(1, NOW);
		let auth = runs[0];
		ws.task_mut(auth.task_id)
			.unwrap()
			.task
			.judge_headroom_nanocredits = 0;
		let (first, tenant) = (ws.workspace.id, ws.tenant.id);
		let owner = ws.tenant.owner_identity_id;
		let store = MemoryRepository::new(ws.clone());
		let (second, other) = beside(outside, &store, &ws).await;
		change_tenant(outside, &store, tenant, |state, now| {
			state.change_settings(owner, of_tenant(Some(10)), now)
		})
		.await
		.unwrap();

		let paid = charge(&ws, auth, Purpose::Participant, 8);
		let attempt = paid.attempt_id;
		store
			.transact(outside, first, |state, now| {
				state.reserve(paid, now).map(drop)
			})
			.await
			.unwrap();
		let take = async |outside: &mut OutsideTx, amount| {
			let new = charge(&ws, other, Purpose::Participant, amount);
			store
				.transact(outside, second, move |state, now| {
					state.reserve(new, now).map(drop)
				})
				.await
		};
		assert!(matches!(
			take(outside, 3).await,
			Err(Error::BudgetExhausted { .. })
		));
		store
			.transact(outside, first, move |state, now| {
				state.settle(attempt, 5, now).map(drop)
			})
			.await
			.unwrap();
		take(outside, 3).await.unwrap();
		assert!(take(outside, 3).await.is_err());

		let summary = store
			.transact_tenant(outside, tenant, |state, now| Ok(state.usage_summary(now)))
			.await
			.unwrap();
		assert_eq!(
			(
				summary.month.as_str(),
				summary.budget_nanocredits,
				summary.reserved_nanocredits,
				summary.settled_nanocredits
			),
			("1970-01", Some(10), 3, 5)
		);
		assert_eq!(
			store.workspace(second).unwrap().spending(NOW),
			Spending {
				settled_nanocredits: 0,
				reserved_nanocredits: 3,
				judge_headroom_nanocredits: 0
			}
		);
	})
	.await;
}

/// Raising the Task's own Budget wakes each Run whose next call now fits, and no other.
#[test]
fn a_raised_task_budget_wakes_the_runs_whose_next_call_now_fits() {
	let (mut ws, runs) = participants(2, NOW);
	let (small, large) = (runs[0], runs[1]);
	let task = small.task_id;
	let owner = ws.tenant.owner_identity_id;
	let requester = add_person(&mut ws, TenantRole::Member, NOW);
	let peer = add_person(&mut ws, TenantRole::Member, NOW);
	{
		let task = &mut ws.task_mut(task).unwrap().task;
		task.judge_headroom_nanocredits = 0;
		task.requester_identity_id = requester;
	}
	ws.change_task_budget(task, requester, Some(5), NOW)
		.unwrap();
	ws.wait_budget(small, 7, NOW).unwrap();
	ws.wait_budget(large, 20, NOW).unwrap();
	let state = |ws: &WorkspaceState, auth: RunAuthority| {
		let run = &ws.tasks[&task].runs[&auth.run_id];
		(run.phase, run.wait_reason)
	};
	let waits = (RunPhase::WaitingForOperation, Some(WaitReason::Budget));
	assert_eq!(state(&ws, small), waits);
	assert_eq!(demand(&ws, NOW).demand_slots, 0);

	assert!(ws.change_task_budget(task, peer, Some(50), NOW).is_err());
	ws.change_task_budget(task, requester, Some(7), NOW)
		.unwrap();
	assert_eq!(state(&ws, small), (RunPhase::Ready, None));
	assert_eq!(state(&ws, large), waits);
	assert_eq!(
		ws.tasks[&task].wait_inputs[&small.run_id],
		json!({"budget_available": true})
	);
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 1);
	let next = ws
		.acquire_next("free", Duration::minutes(1), NOW)
		.unwrap()
		.unwrap();
	assert_eq!(next.run_id, small.run_id);
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 0);

	ws.change_task_budget(task, owner, None, NOW).unwrap();
	assert_eq!(state(&ws, large), (RunPhase::Ready, None));
	ws.stop_task(task, requester, NOW).unwrap();
	assert!(
		ws.change_task_budget(task, requester, Some(1), NOW)
			.is_err(),
		"the Task has ended"
	);
}

/// The Budgets around a Task report to nobody when they change. The next look finds the room.
#[test]
fn room_in_the_tenants_budget_wakes_a_waiting_run_without_a_change_in_its_workspace() {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, task) = (runs[0], runs[0].task_id);
	ws.task_mut(task).unwrap().task.judge_headroom_nanocredits = 0;
	limit(&mut ws, task, Level::Tenant, Some(6));
	ws.wait_budget(auth, 7, NOW).unwrap();
	assert_eq!(demand(&ws, NOW).demand_slots, 0);
	assert!(
		ws.acquire_next("free", Duration::minutes(1), NOW)
			.unwrap()
			.is_none()
	);
	limit(&mut ws, task, Level::Tenant, Some(7));
	assert_eq!(
		ws.tasks[&task].runs[&auth.run_id].phase,
		RunPhase::WaitingForOperation
	);
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 1);
	let next = ws
		.acquire_next("free", Duration::minutes(1), NOW)
		.unwrap()
		.unwrap();
	assert_eq!(next.run_id, auth.run_id);
	assert!(ws.tasks[&task].budget_waits.is_empty());
}
