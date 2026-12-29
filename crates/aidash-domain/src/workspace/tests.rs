use super::*;
use rstest::rstest;
use uuid::Uuid;

const OWNER: IdentityId = IdentityId::new(Uuid::from_u128(1));
const MEMBER: IdentityId = IdentityId::new(Uuid::from_u128(2));
const STRANGER: IdentityId = IdentityId::new(Uuid::from_u128(3));

fn now() -> DateTime<Utc> {
	DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

fn workspace(id: u128, kind: WorkspaceKind) -> Workspace {
	Workspace::new(
		WorkspaceId::new(Uuid::from_u128(id)),
		kind,
		OWNER,
		WorkspaceSlug::parse("team").unwrap(),
		"Team",
		now(),
	)
	.unwrap()
}

fn member_of(workspace: &Workspace, identity: IdentityId) -> Membership {
	Membership {
		workspace_id: workspace.id,
		identity_id: identity,
		role: WorkspaceRole::Member,
		joined_at: now(),
	}
}

fn owner_of(workspace: &Workspace) -> Access {
	Access::read(workspace, Some(&workspace.owner_membership())).unwrap()
}

fn disclosed(by: IdentityId) -> HistoryDisclosure {
	HistoryDisclosure::accept(true, by, now()).unwrap()
}

fn invitation(workspace: &Workspace) -> Invitation {
	workspace
		.invite(
			owner_of(workspace),
			InvitationId::new(Uuid::from_u128(9)),
			disclosed(OWNER),
			now(),
		)
		.unwrap()
}

#[rstest]
#[case::personal(WorkspaceKind::Personal, true)]
#[case::shared(WorkspaceKind::Shared, false)]
fn dreaming_starts_on_only_in_a_personal_workspace(
	#[case] kind: WorkspaceKind,
	#[case] enabled: bool,
) {
	assert_eq!(workspace(1, kind).dreaming_enabled, enabled);
}

#[test]
fn only_the_owner_turns_dreaming_on_in_a_shared_workspace() {
	let mut shared = workspace(1, WorkspaceKind::Shared);
	let member = Access::read(&shared, Some(&member_of(&shared, MEMBER))).unwrap();

	assert_eq!(
		shared.set_dreaming(member, true, now()).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::OwnerOnly)
	);
	assert!(!shared.dreaming_enabled);

	shared.set_dreaming(owner_of(&shared), true, now()).unwrap();
	assert!(shared.dreaming_enabled);
}

#[test]
fn a_personal_workspace_admits_nobody_but_its_person() {
	let personal = workspace(1, WorkspaceKind::Personal);

	assert!(matches!(
		personal.invite(
			owner_of(&personal),
			InvitationId::new(Uuid::from_u128(9)),
			disclosed(OWNER),
			now()
		),
		Err(Error::Invalid(_))
	));
	// A stray row opens nothing either.
	assert_eq!(
		Access::read(&personal, Some(&member_of(&personal, MEMBER))).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::NotVisible)
	);
}

#[test]
fn a_workspace_one_does_not_belong_to_reads_as_absent() {
	let (first, second) = (
		workspace(1, WorkspaceKind::Shared),
		workspace(2, WorkspaceKind::Shared),
	);
	for membership in [None, Some(member_of(&second, STRANGER))] {
		assert_eq!(
			Access::read(&first, membership.as_ref()).unwrap_err(),
			Error::ForbiddenBecause(ForbiddenReason::NotVisible)
		);
	}
	// Owning one Workspace gives no authority in another.
	assert_eq!(
		owner_of(&first).require_owner(second.id).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::WrongScope)
	);
}

#[test]
fn both_sides_accept_the_history_disclosure_before_anyone_joins() {
	assert!(HistoryDisclosure::accept(false, OWNER, now()).is_err());
	let shared = workspace(1, WorkspaceKind::Shared);
	let invite = |by| {
		shared.invite(
			owner_of(&shared),
			InvitationId::new(Uuid::from_u128(9)),
			by,
			now(),
		)
	};
	assert!(invite(disclosed(STRANGER)).is_err());

	let mut invitation = invitation(&shared);
	assert!(
		invitation
			.accept(&shared, MEMBER, None, disclosed(OWNER), now())
			.is_err(),
		"the Owner cannot accept it for the invitee"
	);
	let joined = invitation
		.accept(&shared, MEMBER, None, disclosed(MEMBER), now())
		.unwrap();
	assert_eq!(joined, member_of(&shared, MEMBER));
	assert_eq!(invitation.accepted.unwrap().accepted_by(), MEMBER);
}

#[test]
fn an_invitation_serves_one_person_until_it_expires() {
	let shared = workspace(1, WorkspaceKind::Shared);
	let accept = |invitation: &mut Invitation, who, at| {
		invitation.accept(&shared, who, None, disclosed(who), at)
	};

	let mut used = invitation(&shared);
	accept(&mut used, MEMBER, now()).unwrap();
	assert!(accept(&mut used, STRANGER, now()).is_err());
	assert!(used.revoke(owner_of(&shared), now()).is_err());

	let mut expired = invitation(&shared);
	assert!(accept(&mut expired, MEMBER, now() + INVITATION_LIFETIME).is_err());

	let mut revoked = invitation(&shared);
	revoked.revoke(owner_of(&shared), now()).unwrap();
	assert!(accept(&mut revoked, MEMBER, now()).is_err());
}

#[test]
fn transferring_a_shared_workspace_moves_the_owners_authority() {
	let mut shared = workspace(1, WorkspaceKind::Shared);
	let mut open = invitation(&shared);
	let former = owner_of(&shared);
	let member = member_of(&shared, MEMBER);

	let change = shared.transfer_ownership(former, &member, now()).unwrap();

	assert_eq!((change.from, change.to), (OWNER, MEMBER));
	let now_owner = Access::read(&shared, Some(&member)).unwrap();
	assert!(now_owner.is_owner());
	let demoted = Access::read(&shared, Some(&member_of(&shared, OWNER))).unwrap();
	assert_eq!(demoted.role(), WorkspaceRole::Member);
	// An invitation from the former Owner no longer admits anyone.
	assert_eq!(
		open.accept(&shared, STRANGER, None, disclosed(STRANGER), now())
			.unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
	);
}

#[test]
fn a_personal_workspace_cannot_change_hands() {
	let mut personal = workspace(1, WorkspaceKind::Personal);
	let someone = member_of(&personal, MEMBER);
	assert!(
		personal
			.transfer_ownership(owner_of(&personal), &someone, now())
			.is_err()
	);
	assert_eq!(personal.owner_identity_id, OWNER);
}

#[test]
fn a_member_leaves_alone_and_only_the_owner_removes_others() {
	let shared = workspace(1, WorkspaceKind::Shared);
	let (member, other) = (member_of(&shared, MEMBER), member_of(&shared, STRANGER));
	let as_member = Access::read(&shared, Some(&member)).unwrap();

	assert!(as_member.require_removal_of(&member).is_ok());
	assert!(as_member.require_removal_of(&other).is_err());
	assert!(owner_of(&shared).require_removal_of(&other).is_ok());
	assert!(
		owner_of(&shared)
			.require_removal_of(&shared.owner_membership())
			.is_err(),
		"the Owner transfers the Workspace first"
	);
}

#[test]
fn only_the_requester_or_the_owner_answers_for_a_task() {
	let shared = workspace(1, WorkspaceKind::Shared);
	let requester = Access::read(&shared, Some(&member_of(&shared, MEMBER))).unwrap();
	let peer = Access::read(&shared, Some(&member_of(&shared, STRANGER))).unwrap();

	assert!(requester.require_requester_or_owner(MEMBER).is_ok());
	assert!(owner_of(&shared).require_requester_or_owner(MEMBER).is_ok());
	assert_eq!(
		peer.require_requester_or_owner(MEMBER).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::RequesterOrOwnerOnly)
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
