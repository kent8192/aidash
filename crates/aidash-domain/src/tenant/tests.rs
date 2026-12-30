use super::fixtures::{access, membership, owner_of, person, tenant, workspace};
use super::*;
use crate::ids::InvitationId;
use crate::workspace::{Access, HistoryDisclosure, Workspace, WorkspaceAccessMode};
use rstest::rstest;
use uuid::Uuid;

const OWNER: IdentityId = person(1);
const ADMINISTRATOR: IdentityId = person(2);
const MEMBER: IdentityId = person(3);
const STRANGER: IdentityId = person(4);
const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn shared() -> Tenant {
	tenant(1, TenantKind::Shared, OWNER)
}

fn personal() -> Tenant {
	tenant(2, TenantKind::Personal, OWNER)
}

fn because<T>(outcome: Result<T>) -> Option<ForbiddenReason> {
	outcome.err().and_then(|error| error.forbidden_reason())
}

fn disclosed(by: IdentityId) -> HistoryDisclosure {
	HistoryDisclosure::accept(true, by, NOW).unwrap()
}

fn invite(
	tenant: &Tenant,
	by: TenantAccess,
	role: InvitedRole,
	workspaces: &[Workspace],
) -> Result<TenantInvitation> {
	let id = InvitationId::new(Uuid::from_u128(9));
	tenant.invite(by, id, role, workspaces, disclosed(by.identity_id()), NOW)
}

#[rstest]
fn a_personal_tenant_has_nobody_but_its_person(
	#[values(TenantRole::Owner, TenantRole::Administrator, TenantRole::Member)] role: TenantRole,
) {
	let personal = personal();
	let read = |person| TenantAccess::read(&personal, Some(&membership(&personal, person, role)));
	assert_eq!(read(OWNER).unwrap().role(), TenantRole::Owner);
	assert_eq!(because(read(STRANGER)), Some(ForbiddenReason::NotVisible));
}

#[test]
fn a_tenant_one_does_not_belong_to_reads_as_absent() {
	let here = shared();
	let elsewhere = tenant(3, TenantKind::Shared, OWNER);
	for row in [None, Some(elsewhere.owner_membership())] {
		assert_eq!(
			because(TenantAccess::read(&here, row.as_ref())),
			Some(ForbiddenReason::NotVisible)
		);
	}
	// Owning one Tenant gives no authority in another.
	let owner = owner_of(&elsewhere);
	for refused in [
		owner.require_owner(here.id),
		owner.require_administrator(here.id),
	] {
		assert_eq!(because(refused), Some(ForbiddenReason::WrongScope));
	}
}

#[rstest]
#[case(TenantRole::Owner, None, None)]
#[case(TenantRole::Administrator, Some(ForbiddenReason::OwnerOnly), None)]
#[case(
	TenantRole::Member,
	Some(ForbiddenReason::OwnerOnly),
	Some(ForbiddenReason::AdministratorOnly)
)]
fn an_owner_does_all_that_an_administrator_does(
	#[case] role: TenantRole,
	#[case] an_owners_work: Option<ForbiddenReason>,
	#[case] an_administrators_work: Option<ForbiddenReason>,
) {
	let mut shared = shared();
	let by = access(&shared, MEMBER, role);
	assert_eq!(because(by.require_owner(shared.id)), an_owners_work);
	assert_eq!(
		because(shared.rename(by, "Ours", NOW)),
		an_administrators_work
	);
	assert_eq!(
		because(shared.set_monthly_budget(by, Some(5), NOW)),
		an_administrators_work
	);
	assert_eq!(
		shared.monthly_budget_nanocredits,
		an_administrators_work.is_none().then_some(5)
	);
	assert!(shared.set_monthly_budget(by, Some(-1), NOW).is_err());
}

#[test]
fn a_shared_tenant_always_keeps_an_owner() {
	let mut shared = shared();
	let owner = owner_of(&shared);
	let mut members = [
		shared.owner_membership(),
		membership(&shared, ADMINISTRATOR, TenantRole::Administrator),
	];
	let no_owner = Err(Error::Conflict("a Tenant keeps at least one Owner".into()));
	let leave = |members: &[TenantMembership], shared: &mut Tenant| {
		let demoted = shared.assign_role(owner, members, OWNER, TenantRole::Member, NOW);
		let removed = shared.remove_member(owner, members, OWNER, NOW);
		(demoted.map(|member| member.role), removed)
	};
	assert_eq!(
		leave(&members, &mut shared),
		(no_owner.clone().map(|()| TenantRole::Member), no_owner)
	);

	// With a second Owner in place the first may go. The Tenant then names the one who stays.
	members[1] = shared
		.assign_role(owner, &members, ADMINISTRATOR, TenantRole::Owner, NOW)
		.unwrap();
	assert_eq!(shared.owner_identity_id, OWNER);
	assert_eq!(
		leave(&members, &mut shared),
		(Ok(TenantRole::Member), Ok(()))
	);
	assert_eq!(shared.owner_identity_id, ADMINISTRATOR);
}

#[test]
fn only_an_owner_assigns_roles_and_only_to_people_of_the_tenant() {
	let mut shared = shared();
	let members = [
		shared.owner_membership(),
		membership(&shared, ADMINISTRATOR, TenantRole::Administrator),
		membership(
			&tenant(3, TenantKind::Shared, STRANGER),
			STRANGER,
			TenantRole::Member,
		),
	];
	let administrator = access(&shared, ADMINISTRATOR, TenantRole::Administrator);
	assert_eq!(
		because(shared.assign_role(
			administrator,
			&members,
			ADMINISTRATOR,
			TenantRole::Owner,
			NOW
		)),
		Some(ForbiddenReason::OwnerOnly)
	);
	let owner = owner_of(&shared);
	assert_eq!(
		because(shared.assign_role(owner, &members, STRANGER, TenantRole::Member, NOW)),
		Some(ForbiddenReason::NotVisible)
	);
}

#[rstest]
#[case(TenantRole::Owner, TenantRole::Owner, None)]
#[case(TenantRole::Owner, TenantRole::Member, None)]
#[case(TenantRole::Administrator, TenantRole::Member, None)]
#[case(
	TenantRole::Administrator,
	TenantRole::Administrator,
	Some(ForbiddenReason::OwnerOnly)
)]
#[case(
	TenantRole::Member,
	TenantRole::Member,
	Some(ForbiddenReason::AdministratorOnly)
)]
fn everyone_may_leave_and_nobody_removes_their_equals_but_an_owner(
	#[case] role: TenantRole,
	#[case] others_role: TenantRole,
	#[case] refusal: Option<ForbiddenReason>,
) {
	let mut shared = shared();
	let members = [
		shared.owner_membership(),
		membership(&shared, ADMINISTRATOR, role),
		membership(&shared, MEMBER, others_role),
	];
	let by = access(&shared, ADMINISTRATOR, role);
	assert_eq!(
		because(shared.remove_member(by, &members, MEMBER, NOW)),
		refusal
	);
	assert_eq!(
		shared.remove_member(by, &members, ADMINISTRATOR, NOW),
		Ok(())
	);
}

#[test]
fn a_personal_tenant_takes_nobody_in_and_stays_with_its_person() {
	let mut personal = personal();
	let owner = owner_of(&personal);
	let members = [personal.owner_membership()];
	assert!(matches!(
		invite(&personal, owner, InvitedRole::Member, &[]),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		personal.assign_role(owner, &members, OWNER, TenantRole::Member, NOW),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		personal.remove_member(owner, &members, OWNER, NOW),
		Err(Error::Invalid(_))
	));

	// Nor does an invitation to somewhere else open it.
	let shared = shared();
	let mut invitation = invite(&shared, owner_of(&shared), InvitedRole::Member, &[]).unwrap();
	invitation.tenant_id = personal.id;
	assert!(matches!(
		invitation.accept(&personal, Some(owner), None, &[], disclosed(STRANGER), NOW),
		Err(Error::Invalid(_))
	));
	assert_eq!(invitation.accepted, None);
}

#[test]
fn both_sides_accept_the_history_disclosure_before_anyone_joins() {
	assert!(HistoryDisclosure::accept(false, OWNER, NOW).is_err());
	let shared = shared();
	let owner = owner_of(&shared);
	let id = InvitationId::new(Uuid::from_u128(9));
	let in_anothers_name = disclosed(STRANGER);
	assert!(matches!(
		shared.invite(owner, id, InvitedRole::Member, &[], in_anothers_name, NOW),
		Err(Error::Invalid(_))
	));

	let mut invitation = invite(&shared, owner, InvitedRole::Member, &[]).unwrap();
	assert_eq!(invitation.inviter_disclosure, disclosed(OWNER));
	let joined = invitation
		.accept(&shared, Some(owner), None, &[], disclosed(MEMBER), NOW)
		.unwrap();
	assert_eq!(
		joined.membership,
		membership(&shared, MEMBER, TenantRole::Member)
	);
	assert_eq!(invitation.accepted, Some(disclosed(MEMBER)));
}

#[test]
fn an_invitation_serves_one_person_once_until_it_expires() {
	let shared = shared();
	let owner = owner_of(&shared);
	let invited = || invite(&shared, owner, InvitedRole::Member, &[]).unwrap();
	let accept = |invitation: &mut TenantInvitation, who, current, at| {
		invitation
			.accept(&shared, Some(owner), current, &[], disclosed(who), at)
			.map(drop)
	};
	let closed = Err(Error::Conflict("the invitation is no longer open".into()));

	let mut expired = invited();
	assert_eq!(expired.require_open(NOW), Ok(()));
	assert_eq!(
		accept(&mut expired, MEMBER, None, NOW + INVITATION_LIFETIME),
		closed
	);

	let mut revoked = invited();
	revoked.revoke(owner, NOW).unwrap();
	assert_eq!(accept(&mut revoked, MEMBER, None, NOW), closed);

	let mut used = invited();
	let in_already = membership(&shared, ADMINISTRATOR, TenantRole::Administrator);
	assert_eq!(
		accept(&mut used, ADMINISTRATOR, Some(&in_already), NOW),
		Err(Error::Conflict("already in this Tenant".into()))
	);
	let last_moment = NOW + INVITATION_LIFETIME - chrono::Duration::seconds(1);
	assert_eq!(accept(&mut used, MEMBER, None, last_moment), Ok(()));
	assert_eq!(accept(&mut used, STRANGER, None, last_moment), closed);
	assert!(matches!(used.revoke(owner, NOW), Err(Error::Conflict(_))));
}

#[test]
fn an_invitation_is_worth_what_its_sender_may_give_when_it_is_used() {
	let shared = shared();
	let administrator = access(&shared, ADMINISTRATOR, TenantRole::Administrator);
	let demoted = access(&shared, ADMINISTRATOR, TenantRole::Member);
	assert_eq!(
		because(invite(
			&shared,
			administrator,
			InvitedRole::Administrator,
			&[]
		)),
		Some(ForbiddenReason::OwnerOnly)
	);
	assert_eq!(
		because(invite(&shared, demoted, InvitedRole::Member, &[])),
		Some(ForbiddenReason::AdministratorOnly)
	);

	let mut invitation = invite(&shared, administrator, InvitedRole::Member, &[]).unwrap();
	assert_eq!(
		because(invitation.revoke(demoted, NOW)),
		Some(ForbiddenReason::AdministratorOnly)
	);
	let mut accept =
		|inviter| invitation.accept(&shared, inviter, None, &[], disclosed(MEMBER), NOW);
	for inviter in [None, Some(demoted), Some(owner_of(&shared))] {
		assert_eq!(
			because(accept(inviter)),
			Some(ForbiddenReason::AuthorityChanged)
		);
	}
	assert!(accept(Some(administrator)).is_ok());

	// An Owner who has stepped down makes nobody an Administrator any more.
	let owner = access(&shared, ADMINISTRATOR, TenantRole::Owner);
	let mut invitation = invite(&shared, owner, InvitedRole::Administrator, &[]).unwrap();
	assert_eq!(
		because(invitation.accept(
			&shared,
			Some(administrator),
			None,
			&[],
			disclosed(MEMBER),
			NOW
		)),
		Some(ForbiddenReason::AuthorityChanged)
	);
}

#[test]
fn an_invitation_lets_someone_into_the_workspaces_it_names() {
	let shared = shared();
	let owner = owner_of(&shared);
	let restricted = Workspace {
		access_mode: WorkspaceAccessMode::Restricted,
		..workspace(10, &shared)
	};
	let foreign = workspace(20, &tenant(3, TenantKind::Shared, OWNER));
	assert_eq!(
		because(invite(
			&shared,
			owner,
			InvitedRole::Member,
			std::slice::from_ref(&foreign)
		)),
		Some(ForbiddenReason::WrongScope)
	);

	let named = [restricted.clone(), workspace(11, &shared)];
	let mut invitation = invite(&shared, owner, InvitedRole::Member, &named).unwrap();
	// One of the two is gone by now, and nobody was invited to the others.
	let current = [workspace(12, &shared), foreign, restricted.clone()];
	let joined = invitation
		.accept(&shared, Some(owner), None, &current, disclosed(MEMBER), NOW)
		.unwrap();
	let [inside] = &joined.workspaces[..] else {
		panic!("{:?}", joined.workspaces);
	};
	assert_eq!((inside.added_by, inside.admin_self_join), (OWNER, false));
	let member = TenantAccess::read(&shared, Some(&joined.membership)).unwrap();
	assert!(Access::read(&restricted, member, Some(inside)).is_ok());
}
