use super::*;
use crate::{
	OutsideTx,
	tenants::{NewWorkspace, TenantDirectory},
	test_support::{MemoryRepository, add_person, in_tenant, participants},
};
use aidash_domain::{
	ForbiddenReason, TaskStatus, TenantRole,
	duties::{Definition, DutyStatus},
	identity::Principal,
	task::{GoalText, NewTask, TaskLimits},
};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn mode(access_mode: WorkspaceAccessMode) -> Settings {
	Settings {
		access_mode: Some(access_mode),
		..Settings::default()
	}
}

/// A Task and an enabled Duty of `person`.
fn give_work(
	state: &mut WorkspaceState,
	person: IdentityId,
) -> (TaskId, aidash_domain::ids::DutyId) {
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester: person,
		title: "Read the report".into(),
		goal: GoalText::parse("List the missing pages").unwrap(),
		limits: TaskLimits::default(),
		duty_event_id: None,
	};
	let task = state.start_task(task, &[], NOW).unwrap();
	let definition: Definition = serde_json::from_value(json!({
		"title": "Mail", "goal": "Read new mail",
		"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger": {"trigger_kind": "webhook", "trigger_config": {}}
	}))
	.unwrap();
	let duty = state
		.draft_duty(Principal::Person(person), definition.clone(), NOW)
		.unwrap();
	state.enable_duty(person, duty, &definition, NOW).unwrap();
	(task, duty)
}

/// An administrator knows of every Workspace of the Tenant, and reads none that they are not in.
#[tokio::test]
async fn an_administrator_outside_a_restricted_workspace_sets_it_up_and_joins_to_read_it() {
	OutsideTx::test_root(async |outside| {
		let (mut open, _) = participants(1, NOW);
		let owner = open.tenant.owner_identity_id;
		let administrator = add_person(&mut open, TenantRole::Administrator, NOW);
		let member = add_person(&mut open, TenantRole::Member, NOW);
		let tenant = open.tenant.id;
		let store = MemoryRepository::new(open);
		let payroll = crate::tenants::change_tenant(outside, &store, tenant, |state, now| {
			let new = NewWorkspace {
				label: "Payroll".into(),
				slug: None,
				access_mode: WorkspaceAccessMode::Restricted,
				dreaming_enabled: None,
				network: None,
				member_ids: BTreeSet::new(),
				history_disclosure_accepted: true,
			};
			Ok(state.create_workspace(owner, new, now)?.id)
		})
		.await
		.unwrap();

		for (person, expected) in [
			(owner, vec![("Example", true), ("Payroll", true)]),
			(administrator, vec![("Example", true), ("Payroll", false)]),
			(member, vec![("Example", true)]),
		] {
			let known = store
				.tenant_workspaces(outside, tenant, person)
				.await
				.unwrap();
			let mut known: Vec<_> = known
				.iter()
				.map(|(workspace, is_in)| (workspace.label.as_str(), *is_in))
				.collect();
			known.sort_unstable();
			assert_eq!(known, expected);
		}

		let mut state = store.workspace(payroll).unwrap();
		let renamed = Settings {
			label: Some("Salaries".into()),
			..Settings::default()
		};
		state.change_settings(administrator, renamed, NOW).unwrap();
		for (person, reason) in [
			(administrator, ForbiddenReason::NotGranted),
			(member, ForbiddenReason::NotVisible),
		] {
			let refusal = state.access(person).unwrap_err();
			assert!(
				matches!(refusal, Error::ForbiddenBecause(because) if because == reason),
				"{refusal:?}"
			);
		}
		assert!(
			state
				.change_settings(administrator, mode(WorkspaceAccessMode::Open), NOW)
				.is_err(),
			"opening it would show it to somebody who has not joined"
		);

		assert!(state.join(member, true, NOW).is_err());
		assert!(state.join(administrator, false, NOW).is_err());
		let joined = state.join(administrator, true, NOW).unwrap();
		assert!(joined.admin_self_join && joined.history_disclosure_accepted);
		assert!(state.access(administrator).is_ok());
		state
			.change_settings(administrator, mode(WorkspaceAccessMode::Open), NOW)
			.unwrap();
		assert!(state.access(member).is_ok());
	})
	.await;
}

#[test]
fn whoever_closes_a_workspace_stays_in_it_and_the_work_of_the_others_ends() {
	let (mut state, runs) = participants(1, NOW);
	let owner = state.tenant.owner_identity_id;
	let member = add_person(&mut state, TenantRole::Member, NOW);
	let (task, duty) = give_work(&mut state, member);

	assert!(
		state
			.change_settings(member, mode(WorkspaceAccessMode::Restricted), NOW)
			.is_err()
	);
	state
		.change_settings(owner, mode(WorkspaceAccessMode::Restricted), NOW)
		.unwrap();
	assert!(state.members[&owner].admin_self_join);
	assert!(state.access(member).is_err());
	assert_eq!(state.tasks[&task].task.status, TaskStatus::Failed);
	let left = &state.duties.duties[&duty];
	assert_eq!(left.status, DutyStatus::Stopped);
	assert_eq!(left.requester_identity_id, None);
	assert_eq!(
		state.tasks[&runs[0].task_id].task.status,
		TaskStatus::Active
	);
}

/// Somebody is let into a Restricted Workspace, and out of it, by an administrator.
#[rstest]
#[case::by_an_administrator(false)]
#[case::by_themselves(true)]
fn a_member_who_is_taken_out_ends_with_their_work_here(#[case] leaves: bool) {
	let (mut state, _) = participants(1, NOW);
	let owner = state.tenant.owner_identity_id;
	let member = add_person(&mut state, TenantRole::Member, NOW);
	let peer = add_person(&mut state, TenantRole::Member, NOW);
	state
		.change_settings(owner, mode(WorkspaceAccessMode::Restricted), NOW)
		.unwrap();
	assert!(state.add_member(peer, member, true, NOW).is_err());
	assert!(state.add_member(owner, member, false, NOW).is_err());
	assert!(
		state
			.add_member(owner, Uuid::new_v4().into(), true, NOW)
			.is_err(),
		"somebody from outside the Tenant"
	);
	let added = state.add_member(owner, member, true, NOW).unwrap();
	assert_eq!((added.added_by, added.admin_self_join), (owner, false));
	state.add_member(owner, peer, true, NOW).unwrap();

	let (task, duty) = give_work(&mut state, member);
	assert!(state.remove_member(peer, member, NOW).is_err());
	let by = if leaves { member } else { owner };
	state.remove_member(by, member, NOW).unwrap();
	assert!(state.access(member).is_err());
	assert!(state.tenant_access(member).is_ok());
	assert_eq!(state.tasks[&task].task.status, TaskStatus::Failed);
	assert_eq!(state.duties.duties[&duty].status, DutyStatus::Stopped);
}

#[test]
fn settling_a_workspace_after_its_tenant_changed_can_be_repeated() {
	let (mut state, _) = participants(1, NOW);
	let owner = state.tenant.owner_identity_id;
	let member = add_person(&mut state, TenantRole::Member, NOW);
	let (task, duty) = give_work(&mut state, member);
	in_tenant(&mut state, NOW, |tenant| {
		tenant.remove_member(owner, member, NOW)
	})
	.unwrap();
	let ended = (
		state.tasks[&task].task.clone(),
		state.duties.duties[&duty].clone(),
	);
	state
		.apply_tenant_changes(NOW + chrono::Duration::hours(1))
		.unwrap();
	assert_eq!(state.tasks[&task].task, ended.0);
	assert_eq!(state.duties.duties[&duty], ended.1);
}
