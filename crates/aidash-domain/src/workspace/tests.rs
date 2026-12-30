use super::*;
use crate::tenant::Tenant;
use crate::tenant::fixtures::{access, membership, owner_of, person, tenant, workspace};
use rstest::rstest;

const OWNER: IdentityId = person(1);
const ADMINISTRATOR: IdentityId = person(2);
const MEMBER: IdentityId = person(3);
const STRANGER: IdentityId = person(4);
const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn shared() -> Tenant {
	tenant(1, TenantKind::Shared, OWNER)
}

fn restricted(tenant: &Tenant) -> Workspace {
	Workspace {
		access_mode: WorkspaceAccessMode::Restricted,
		..workspace(10, tenant)
	}
}

fn because<T>(outcome: Result<T>) -> Option<ForbiddenReason> {
	outcome.err().and_then(|error| error.forbidden_reason())
}

fn disclosed(by: IdentityId) -> HistoryDisclosure {
	HistoryDisclosure::accept(true, by, NOW).unwrap()
}

#[rstest]
#[case::personal(TenantKind::Personal, true)]
#[case::shared(TenantKind::Shared, false)]
fn dreaming_starts_on_only_in_a_personal_tenant(#[case] kind: TenantKind, #[case] enabled: bool) {
	let workspace = workspace(10, &tenant(1, kind, OWNER));
	assert_eq!(workspace.dreaming_enabled, enabled);
}

#[rstest]
#[case(TenantRole::Owner, None)]
#[case(TenantRole::Administrator, None)]
#[case(TenantRole::Member, Some(ForbiddenReason::AdministratorOnly))]
fn administrators_make_and_set_workspaces_without_being_in_them(
	#[case] role: TenantRole,
	#[case] refusal: Option<ForbiddenReason>,
) {
	let shared = shared();
	let by = access(&shared, ADMINISTRATOR, role);
	let mut workspace = restricted(&shared);
	let slug = workspace.slug.clone();
	assert_eq!(
		because(Workspace::new(workspace.id, by, slug, "Team", NOW)),
		refusal
	);
	assert_eq!(because(workspace.rename(by, "Team", NOW)), refusal);
	assert_eq!(because(workspace.set_dreaming(by, true, NOW)), refusal);
	let none = AllowedHosts::none();
	assert_eq!(workspace.network, AllowedHosts::default());
	assert_eq!(
		because(workspace.set_network(by, none.clone(), NOW)),
		refusal
	);
	assert_eq!(workspace.network == none, refusal.is_none());
	assert_eq!(
		because(workspace.set_access_mode(by, None, WorkspaceAccessMode::Restricted, NOW)),
		refusal
	);
	assert_eq!(workspace.dreaming_enabled, refusal.is_none());
}

/// Whichever mode it has, a Workspace of a Personal Tenant is its person's alone.
#[rstest]
fn a_workspace_of_a_personal_tenant_takes_nobody_in(
	#[values(WorkspaceAccessMode::Open, WorkspaceAccessMode::Restricted)] mode: WorkspaceAccessMode,
) {
	let personal = tenant(1, TenantKind::Personal, OWNER);
	let owner = owner_of(&personal);
	let workspace = Workspace {
		access_mode: mode,
		..workspace(10, &personal)
	};
	assert!(Access::read(&workspace, owner, None).is_ok());
	let someone = membership(&personal, STRANGER, TenantRole::Member);
	assert!(matches!(
		workspace.add_member(owner, &someone, disclosed(OWNER), NOW),
		Err(Error::Invalid(_))
	));
}

/// An Open Workspace is every Tenant Member's. In a Restricted one a role shows nothing of what is
/// inside, and only an Administrator learns that it exists.
#[rstest]
#[case(TenantRole::Owner, ForbiddenReason::NotGranted)]
#[case(TenantRole::Administrator, ForbiddenReason::NotGranted)]
#[case(TenantRole::Member, ForbiddenReason::NotVisible)]
fn a_restricted_workspace_shows_nobody_anything_for_their_role(
	#[case] role: TenantRole,
	#[case] refusal: ForbiddenReason,
) {
	let shared = shared();
	let person = access(&shared, MEMBER, role);
	assert!(Access::read(&workspace(10, &shared), person, None).is_ok());

	let restricted = restricted(&shared);
	assert_eq!(
		because(Access::read(&restricted, person, None)),
		Some(refusal)
	);
	let added = restricted
		.add_member(
			owner_of(&shared),
			&membership(&shared, MEMBER, role),
			disclosed(OWNER),
			NOW,
		)
		.unwrap();
	assert_eq!((added.added_by, added.admin_self_join), (OWNER, false));
	let inside = Access::read(&restricted, person, Some(&added)).unwrap();
	assert_eq!(
		(inside.workspace_id(), inside.identity_id(), inside.role()),
		(restricted.id, MEMBER, role)
	);
}

#[rstest]
fn an_administrator_lets_themselves_in_on_the_record(
	#[values(TenantRole::Owner, TenantRole::Administrator)] role: TenantRole,
) {
	let shared = shared();
	let restricted = restricted(&shared);
	let administrator = access(&shared, ADMINISTRATOR, role);
	let joined = restricted
		.join(administrator, disclosed(ADMINISTRATOR), NOW)
		.unwrap();
	assert!(joined.admin_self_join && joined.history_disclosure_accepted);
	assert!(Access::read(&restricted, administrator, Some(&joined)).is_ok());

	// Adding oneself is the same by another name.
	let own_row = membership(&shared, ADMINISTRATOR, role);
	let added = restricted.add_member(administrator, &own_row, disclosed(ADMINISTRATOR), NOW);
	assert_eq!(added, Ok(joined.clone()));

	for stray in [
		WorkspaceMembership {
			history_disclosure_accepted: false,
			..joined.clone()
		},
		WorkspaceMembership {
			identity_id: STRANGER,
			..joined.clone()
		},
		WorkspaceMembership {
			workspace_id: workspace(11, &shared).id,
			..joined.clone()
		},
	] {
		assert_eq!(
			because(Access::read(&restricted, administrator, Some(&stray))),
			Some(ForbiddenReason::NotGranted)
		);
	}
}

#[test]
fn nobody_gets_in_without_an_administrator_who_accepts_the_disclosure() {
	let shared = shared();
	let restricted = restricted(&shared);
	let member = access(&shared, MEMBER, TenantRole::Member);
	assert_eq!(
		because(restricted.join(member, disclosed(MEMBER), NOW)),
		Some(ForbiddenReason::AdministratorOnly)
	);
	let owner = owner_of(&shared);
	assert!(matches!(
		restricted.join(owner, disclosed(STRANGER), NOW),
		Err(Error::Invalid(_))
	));
	let elsewhere = tenant(2, TenantKind::Shared, STRANGER);
	let outsider = membership(&elsewhere, STRANGER, TenantRole::Member);
	assert_eq!(
		because(restricted.add_member(owner, &outsider, disclosed(OWNER), NOW)),
		Some(ForbiddenReason::NotVisible)
	);
}

/// Opening a Workspace shows all of it, so the role alone must not be enough for that either.
#[test]
fn only_someone_inside_opens_a_restricted_workspace() {
	let shared = shared();
	let mut workspace = restricted(&shared);
	let owner = owner_of(&shared);
	let open = WorkspaceAccessMode::Open;
	assert_eq!(
		because(workspace.set_access_mode(owner, None, open, NOW)),
		Some(ForbiddenReason::NotGranted)
	);
	assert_eq!(workspace.access_mode, WorkspaceAccessMode::Restricted);
	let joined = workspace.join(owner, disclosed(OWNER), NOW).unwrap();
	workspace
		.set_access_mode(owner, Some(&joined), open, NOW)
		.unwrap();
	assert_eq!(workspace.access_mode, open);
}

#[test]
fn a_member_leaves_alone_and_an_administrator_removes_others() {
	let shared = shared();
	let workspace = restricted(&shared);
	let owner = owner_of(&shared);
	let add = |person| {
		let row = membership(&shared, person, TenantRole::Member);
		workspace
			.add_member(owner, &row, disclosed(OWNER), NOW)
			.unwrap()
	};
	let (own, others) = (add(MEMBER), add(STRANGER));
	let member = access(&shared, MEMBER, TenantRole::Member);
	assert_eq!(workspace.require_removal_of(member, &own), Ok(()));
	assert_eq!(
		because(workspace.require_removal_of(member, &others)),
		Some(ForbiddenReason::AdministratorOnly)
	);
	assert_eq!(workspace.require_removal_of(owner, &others), Ok(()));
	let sibling = crate::tenant::fixtures::workspace(11, &shared);
	assert_eq!(
		because(sibling.require_removal_of(owner, &others)),
		Some(ForbiddenReason::WrongScope)
	);
}

#[test]
fn access_to_one_workspace_says_nothing_about_another() {
	let shared = shared();
	let elsewhere = tenant(2, TenantKind::Shared, OWNER);
	let mut foreign = workspace(20, &elsewhere);
	let owner = owner_of(&shared);
	assert_eq!(
		because(Access::read(&foreign, owner, None)),
		Some(ForbiddenReason::NotVisible)
	);
	assert_eq!(
		because(foreign.set_dreaming(owner, true, NOW)),
		Some(ForbiddenReason::WrongScope)
	);
	assert_eq!(
		because(foreign.set_network(owner, AllowedHosts::none(), NOW)),
		Some(ForbiddenReason::WrongScope)
	);
	let inside = Access::read(&workspace(10, &shared), owner, None).unwrap();
	for refused in [
		inside.within(foreign.id),
		inside.require_administrator(workspace(11, &shared).id),
	] {
		assert_eq!(because(refused), Some(ForbiddenReason::WrongScope));
	}
}

#[test]
fn only_the_requester_or_an_administrator_answers_for_a_task() {
	let shared = shared();
	let workspace = workspace(10, &shared);
	let answer = |person, role| {
		let access = Access::read(&workspace, access(&shared, person, role), None).unwrap();
		because(access.require_requester_or_administrator(MEMBER))
	};
	assert_eq!(answer(MEMBER, TenantRole::Member), None);
	assert_eq!(answer(ADMINISTRATOR, TenantRole::Administrator), None);
	assert_eq!(
		answer(STRANGER, TenantRole::Member),
		Some(ForbiddenReason::RequesterOrAdministratorOnly)
	);
}

#[rstest]
#[case("team-1", true)]
#[case("a", true)]
#[case("", false)]
#[case("-team", false)]
#[case("team-", false)]
#[case("Team", false)]
#[case("team one", false)]
fn a_slug_is_one_url_segment(#[case] slug: &str, #[case] valid: bool) {
	assert_eq!(WorkspaceSlug::parse(slug).is_ok(), valid);
	assert_eq!(
		serde_json::from_value::<WorkspaceSlug>(slug.into()).is_ok(),
		valid
	);
}
