use super::*;
use crate::{
	coordination::WorkspaceState,
	test_support::{MemoryRepository, keyless_model, tenant},
};
use aidash_domain::{
	AgentEngine, RunPhase, TaskId, TaskStatus,
	task::{GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use chrono::Duration;
use rstest::rstest;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn somebody() -> IdentityId {
	Uuid::new_v4().into()
}

fn workspace(label: &str, access_mode: WorkspaceAccessMode) -> NewWorkspace {
	NewWorkspace {
		label: label.into(),
		slug: None,
		access_mode,
		dreaming_enabled: None,
		network: None,
		member_ids: BTreeSet::new(),
		history_disclosure_accepted: true,
	}
}

/// A Tenant and its Owner, with the Workspace `Open`.
fn founded(kind: TenantKind) -> (TenantState, IdentityId) {
	let owner = somebody();
	let mut state = TenantState::new(tenant(Uuid::new_v4().into(), kind, owner, NOW));
	state
		.create_workspace(owner, workspace("Open", WorkspaceAccessMode::Open), NOW)
		.unwrap();
	(state, owner)
}

fn enlist(state: &mut TenantState, role: TenantRole) -> IdentityId {
	let person = somebody();
	state.members.insert(
		person,
		TenantMembership {
			tenant_id: state.tenant.id,
			identity_id: person,
			role,
			joined_at: NOW,
		},
	);
	person
}

fn called(label: &str) -> NewTenant {
	NewTenant {
		label: label.into(),
		slug: None,
	}
}

#[tokio::test]
async fn login_keeps_a_personal_tenant_beside_shared_ones() {
	OutsideTx::test_root(async |outside| {
		let store = MemoryRepository::empty(NOW);
		let (alice, bob) = (somebody(), somebody());
		let (acme, general) = create_shared(outside, &store, alice, called("Acme"), NOW)
			.await
			.unwrap();
		assert_eq!(acme.kind, TenantKind::Shared);
		assert_eq!(general.access_mode, WorkspaceAccessMode::Open);

		let (home, first) = first_login(outside, &store, alice, NOW).await.unwrap();
		assert_eq!(home.kind, TenantKind::Personal);
		assert!(first.dreaming_enabled && !general.dreaming_enabled);
		let again = first_login(outside, &store, alice, NOW).await.unwrap();
		assert_eq!((again.0.id, again.1.id), (home.id, first.id));
		let (other, _) = first_login(outside, &store, bob, NOW).await.unwrap();
		assert_ne!(other.id, home.id);
		assert_ne!(other.slug, home.slug);

		assert_eq!(
			store.identity_tenants(outside, alice).await.unwrap().len(),
			2
		);
		assert_eq!(store.identity_tenants(outside, bob).await.unwrap().len(), 1);
	})
	.await;
}

#[tokio::test]
async fn an_owner_deletes_a_shared_tenant_and_nobody_a_personal_one() {
	OutsideTx::test_root(async |outside| {
		let (mut state, owner) = founded(TenantKind::Shared);
		let administrator = enlist(&mut state, TenantRole::Administrator);
		let (acme, open) = (state.tenant.id, *state.workspaces.keys().next().unwrap());
		let store = MemoryRepository::of_tenant(state);
		let (home, first) = first_login(outside, &store, owner, NOW).await.unwrap();

		for (person, id) in [(administrator, acme), (somebody(), acme), (owner, home.id)] {
			assert!(
				delete_tenant(outside, &store, &store, person, id)
					.await
					.is_err()
			);
		}
		assert_eq!(store.exclusive_transactions(), 0);
		delete_tenant(outside, &store, &store, owner, acme)
			.await
			.unwrap();
		assert!(matches!(store.workspace(open), Err(Error::NotFound(_))));
		assert!(store.workspace(first.id).is_ok());
	})
	.await;
}

#[tokio::test]
async fn a_personal_tenant_has_several_workspaces_and_keeps_the_last_one() {
	OutsideTx::test_root(async |outside| {
		let (mut state, owner) = founded(TenantKind::Personal);
		assert!(
			state
				.create_workspace(
					owner,
					workspace("Closed", WorkspaceAccessMode::Restricted),
					NOW
				)
				.is_err(),
			"a Personal Tenant has nobody to keep out"
		);
		let open = *state.workspaces.keys().next().unwrap();
		let second = state
			.create_workspace(owner, workspace("Second", WorkspaceAccessMode::Open), NOW)
			.unwrap()
			.id;
		let store = MemoryRepository::of_tenant(state);

		assert!(
			delete_workspace(outside, &store, &store, somebody(), open)
				.await
				.is_err()
		);
		assert_eq!(store.exclusive_transactions(), 0);
		delete_workspace(outside, &store, &store, owner, open)
			.await
			.unwrap();
		assert!(matches!(
			delete_workspace(outside, &store, &store, owner, second).await,
			Err(Error::Conflict(_))
		));
		assert!(store.workspace(second).is_ok());
	})
	.await;
}

#[test]
fn whoever_makes_a_restricted_workspace_is_in_it_with_those_they_name() {
	let (mut state, owner) = founded(TenantKind::Shared);
	let member = enlist(&mut state, TenantRole::Member);
	let closed = |member_ids: &[IdentityId]| NewWorkspace {
		member_ids: member_ids.iter().copied().collect(),
		..workspace("Payroll", WorkspaceAccessMode::Restricted)
	};

	assert!(
		state
			.create_workspace(member, workspace("Mine", WorkspaceAccessMode::Open), NOW)
			.is_err()
	);
	assert!(
		state
			.clone()
			.create_workspace(owner, closed(&[somebody()]), NOW)
			.is_err(),
		"somebody from outside the Tenant"
	);
	let unaware = NewWorkspace {
		history_disclosure_accepted: false,
		..closed(&[member])
	};
	assert!(state.clone().create_workspace(owner, unaware, NOW).is_err());

	let made = state
		.create_workspace(owner, closed(&[member]), NOW)
		.unwrap();
	assert_eq!(made.access_mode, WorkspaceAccessMode::Restricted);
	let joined: Vec<_> = state
		.joined
		.iter()
		.map(|m| (m.workspace_id, m.identity_id, m.added_by, m.admin_self_join))
		.collect();
	assert_eq!(
		joined,
		[
			(made.id, owner, owner, true),
			(made.id, member, owner, false)
		]
	);
}

#[test]
fn workspaces_of_one_name_get_slugs_of_their_own() {
	let (mut state, owner) = founded(TenantKind::Shared);
	let mut slugs = Vec::new();
	for label in ["Q1 Launch!", "Q1 launch", "日本語"] {
		let made = state
			.create_workspace(owner, workspace(label, WorkspaceAccessMode::Open), NOW)
			.unwrap();
		slugs.push(made.slug.as_str().to_owned());
	}
	assert_eq!(slugs, ["q1-launch", "q1-launch-2", "workspace"]);
	let taken = NewWorkspace {
		slug: Some(WorkspaceSlug::parse("q1-launch").unwrap()),
		..workspace("Other", WorkspaceAccessMode::Open)
	};
	assert!(matches!(
		state.create_workspace(owner, taken, NOW),
		Err(Error::Conflict(_))
	));
}

/// Owners settle who administrates and what happens to the Tenant. Administrators settle the rest.
#[rstest]
#[case::owner(TenantRole::Owner, [true, true, true])]
#[case::administrator(TenantRole::Administrator, [true, false, false])]
#[case::member(TenantRole::Member, [false, false, false])]
fn a_role_settles_what_somebody_may_do_in_the_tenant(
	#[case] role: TenantRole,
	#[case] may: [bool; 3],
) {
	let (mut state, _) = founded(TenantKind::Shared);
	let (person, other) = (
		enlist(&mut state, role),
		enlist(&mut state, TenantRole::Member),
	);
	let none = BTreeSet::new();
	let renamed = TenantSettings {
		label: Some("Ours".into()),
		mcp_clients_enabled: None,
		separate_image_approver: None,
	};
	let toggle_mcp = TenantSettings {
		label: None,
		mcp_clients_enabled: Some(false),
		separate_image_approver: None,
	};
	let everyday = [
		state.clone().change_settings(person, renamed, NOW).is_ok(),
		state
			.clone()
			.change_settings(person, toggle_mcp, NOW)
			.is_ok(),
		state
			.clone()
			.create_workspace(person, workspace("New", WorkspaceAccessMode::Open), NOW)
			.is_ok(),
		state
			.clone()
			.invite(person, InvitedRole::Member, &none, true, NOW)
			.is_ok(),
	];
	assert_eq!(everyday, [may[0]; 4]);
	let (mut personal, personal_owner) = founded(TenantKind::Personal);
	assert!(matches!(
		personal.change_settings(
			personal_owner,
			TenantSettings {
				label: None,
				mcp_clients_enabled: Some(false),
				separate_image_approver: None,
			},
			NOW,
		),
		Err(Error::Domain(_))
	));
	let administrates = [
		state
			.clone()
			.invite(person, InvitedRole::Administrator, &none, true, NOW)
			.is_ok(),
		state
			.clone()
			.assign_role(person, other, TenantRole::Administrator, NOW)
			.is_ok(),
	];
	assert_eq!(administrates, [may[1]; 2]);
	assert_eq!(state.require_deletion(person).is_ok(), may[2]);
}

#[test]
fn disclosure_binds_both_people_and_a_lost_role_withdraws_its_invitations() {
	let (mut state, owner) = founded(TenantKind::Shared);
	let (member, none) = (somebody(), BTreeSet::new());
	assert!(
		state
			.invite(owner, InvitedRole::Member, &none, false, NOW)
			.is_err()
	);
	let (_, token) = state
		.invite(owner, InvitedRole::Member, &none, true, NOW)
		.unwrap();
	assert!(state.accept_invitation(member, &token, false, NOW).is_err());
	assert!(state.access(member).is_err());
	state.accept_invitation(member, &token, true, NOW).unwrap();
	assert_eq!(state.access(member).unwrap().role(), TenantRole::Member);

	let administrator = TenantRole::Administrator;
	state
		.assign_role(owner, member, administrator, NOW)
		.unwrap();
	let (_, pending) = state
		.invite(member, InvitedRole::Member, &none, true, NOW)
		.unwrap();
	state
		.assign_role(owner, member, TenantRole::Member, NOW)
		.unwrap();
	state
		.assign_role(owner, member, administrator, NOW)
		.unwrap();
	assert!(
		state
			.accept_invitation(somebody(), &pending, true, NOW)
			.is_err(),
		"a role that comes back brings no invitation back"
	);

	state.remove_member(owner, member, NOW).unwrap();
	assert!(state.accept_invitation(member, &token, true, NOW).is_err());
	assert!(state.access(member).is_err());
}

#[tokio::test]
async fn an_invitation_lookup_cannot_override_expiry_or_a_prior_acceptance() {
	OutsideTx::test_root(async |outside| {
		let (mut state, owner) = founded(TenantKind::Shared);
		let payroll = state
			.create_workspace(
				owner,
				workspace("Payroll", WorkspaceAccessMode::Restricted),
				NOW,
			)
			.unwrap()
			.id;
		let (id, token) = state
			.invite(owner, InvitedRole::Member, &[payroll].into(), true, NOW)
			.unwrap();
		let expires_at = state.invitations[&id].invitation.expires_at;
		let (acme, member) = (state.tenant.id, somebody());
		let expired = MemoryRepository::of_tenant(state.clone());
		let store = MemoryRepository::of_tenant(state);

		let shown = preview_invitation(outside, &store, &store, &token)
			.await
			.unwrap();
		assert_eq!(shown.workspace_labels, ["Payroll"]);
		assert_eq!((shown.role, shown.invited_by), (InvitedRole::Member, owner));
		let joined = accept_invitation(outside, &store, &store, member, &token, true)
			.await
			.unwrap();
		assert_eq!(joined, (acme, Some(payroll)));
		assert!(store.workspace(payroll).unwrap().access(member).is_ok());
		assert!(
			accept_invitation(outside, &store, &store, somebody(), &token, true)
				.await
				.is_err()
		);
		assert!(matches!(
			preview_invitation(outside, &store, &store, &token).await,
			Err(Error::Domain(_) | Error::Conflict(_))
		));

		expired.set_time(expires_at);
		assert!(
			accept_invitation(outside, &expired, &expired, member, &token, true)
				.await
				.is_err()
		);
		assert!(expired.tenant(acme).unwrap().access(member).is_err());
		let unknown = SecretString::from("unknown");
		assert!(matches!(
			preview_invitation(outside, &store, &store, &unknown).await,
			Err(Error::NotFound(_))
		));
	})
	.await;
}

/// Start a Task of `person` in `workspace`, with the Agents of the Tenant.
async fn start(
	outside: &mut OutsideTx,
	store: &MemoryRepository,
	workspace: WorkspaceId,
	person: IdentityId,
) -> TaskId {
	let new = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: workspace,
		requester: person,
		title: "Read the report".into(),
		goal: GoalText::parse("List the missing pages").unwrap(),
		limits: TaskLimits::default(),
		duty_event_id: None,
	};
	store
		.transact(outside, workspace, |state: &mut WorkspaceState, now| {
			state.start_task(new, &[], now)
		})
		.await
		.unwrap()
}

#[tokio::test]
async fn somebody_who_leaves_the_tenant_leaves_no_work_behind_in_its_workspaces() {
	OutsideTx::test_root(async |outside| {
		let (mut state, owner) = founded(TenantKind::Shared);
		let member = enlist(&mut state, TenantRole::Member);
		let closed = NewWorkspace {
			member_ids: [member].into(),
			..workspace("Payroll", WorkspaceAccessMode::Restricted)
		};
		state.create_workspace(owner, closed, NOW).unwrap();
		let model = state
			.register_model(owner, "Local".into(), keyless_model(), None, NOW)
			.unwrap();
		let reader = NewSpecialist {
			agent: aidash_domain::task::AgentRef {
				agent_id: "reader".into(),
				agent_version: "1".into(),
			},
			name: "Reader".into(),
			instructions: "Check the pages.".into(),
			engine: AgentEngine::InternalModel { model_id: model.id },
			uses: Default::default(),
		};
		state.register_agent(owner, reader, NOW).unwrap();
		let (acme, workspaces) = (
			state.tenant.id,
			state.workspaces.keys().copied().collect::<Vec<_>>(),
		);
		let store = MemoryRepository::of_tenant(state);
		let mut tasks = Vec::new();
		for id in &workspaces {
			let of_member = start(outside, &store, *id, member).await;
			tasks.push((*id, of_member, start(outside, &store, *id, owner).await));
		}

		let later = NOW + Duration::minutes(1);
		store.set_time(later);
		change_tenant(outside, &store, acme, |state, now| {
			state.remove_member(owner, member, now)
		})
		.await
		.unwrap();
		for (id, of_member, of_owner) in tasks {
			let state = store.workspace(id).unwrap();
			assert!(state.access(member).is_err());
			assert!(!state.members.contains_key(&member));
			let ended = state.task(of_member).unwrap();
			assert_eq!(ended.task.status, TaskStatus::Failed);
			assert!(ended.runs.values().all(|run| run.phase.has_ended()));
			let goes_on = state.task(of_owner).unwrap();
			assert_eq!(goes_on.task.status, TaskStatus::Active);
			assert!(goes_on.runs.values().all(|r| r.phase == RunPhase::Ready));
		}
	})
	.await;
}
