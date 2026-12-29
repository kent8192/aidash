use super::*;
use crate::test_support::{MemoryRepository, participants};
use std::sync::Mutex;

#[derive(Default)]
struct Directory(Mutex<Vec<WorkspaceState>>);

#[async_trait]
impl WorkspaceDirectory for Directory {
	async fn identity_workspaces(
		&self,
		_: &mut OutsideTx,
		person: IdentityId,
	) -> Result<Vec<(Workspace, Membership)>> {
		Ok(self
			.0
			.lock()
			.unwrap()
			.iter()
			.filter_map(|s| {
				s.members
					.get(&person)
					.map(|m| (s.workspace.clone(), m.clone()))
			})
			.collect())
	}

	async fn invitation_workspace(
		&self,
		_: &mut OutsideTx,
		hash: [u8; 32],
	) -> Result<Option<WorkspaceId>> {
		Ok(self
			.0
			.lock()
			.unwrap()
			.iter()
			.find(|s| s.invitations.values().any(|v| v.token_hash == hash))
			.map(|s| s.workspace.id))
	}

	async fn create(
		&self,
		_: &mut OutsideTx,
		workspace: Workspace,
		owner: Membership,
	) -> Result<Workspace> {
		assert_eq!(owner, workspace.owner_membership());
		self.0
			.lock()
			.unwrap()
			.push(WorkspaceState::new(workspace.clone()));
		Ok(workspace)
	}

	async fn delete_owned(
		&self,
		_: &mut OutsideTx,
		id: WorkspaceId,
		owner: IdentityId,
	) -> Result<()> {
		let mut rows = self.0.lock().unwrap();
		let index = rows.iter().position(|s| s.workspace.id == id).unwrap();
		assert_eq!(rows[index].workspace.owner_identity_id, owner);
		rows.remove(index);
		Ok(())
	}
}

#[tokio::test]
async fn login_keeps_a_private_workspace_beside_shared_memberships() {
	OutsideTx::test_root(async |outside| {
		let now = DateTime::UNIX_EPOCH;
		let store = Directory::default();
		let alice = Uuid::new_v4().into();
		let bob = Uuid::new_v4().into();
		let team = create_shared(
			outside,
			&store,
			alice,
			WorkspaceSlug::parse("team").unwrap(),
			"Team".into(),
			now,
		)
		.await
		.unwrap();
		let home = first_login(outside, &store, alice, now).await.unwrap();
		assert!(home.dreaming_enabled && !team.dreaming_enabled);
		assert!(
			WorkspaceState::new(home.clone())
				.invite(alice, "bob".into(), true, now)
				.is_err()
		);
		assert_eq!(
			first_login(outside, &store, alice, now).await.unwrap().id,
			home.id
		);
		assert_ne!(
			first_login(outside, &store, bob, now).await.unwrap().id,
			home.id
		);
		assert!(
			delete_workspace(outside, &store, bob, team.id)
				.await
				.is_err()
		);
		delete_workspace(outside, &store, alice, team.id)
			.await
			.unwrap();
		assert_eq!(
			store
				.identity_workspaces(outside, alice)
				.await
				.unwrap()
				.len(),
			1
		);
	})
	.await;
}

#[test]
fn disclosure_binds_both_people_and_transfer_revokes_pending_invitations() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, _) = participants(1, now);
	let owner = state.workspace.owner_identity_id;
	let member = Uuid::new_v4().into();
	assert!(state.invite(owner, "member".into(), false, now).is_err());
	let (_, token) = state.invite(owner, "member".into(), true, now).unwrap();
	assert!(
		state
			.accept_invitation(member, "member", &token, false, now)
			.is_err()
	);
	assert!(
		state
			.accept_invitation(member, "other", &token, true, now)
			.is_err()
	);
	assert!(state.access(member).is_err());
	state
		.accept_invitation(member, "member", &token, true, now)
		.unwrap();
	assert!(!state.access(member).unwrap().is_owner());
	assert!(
		state
			.change_settings(
				member,
				Settings {
					dreaming_enabled: Some(true),
					..Default::default()
				},
				now
			)
			.is_err()
	);
	let (_, still_pending) = state.invite(owner, "next".into(), true, now).unwrap();
	state.transfer_ownership(owner, member, now).unwrap();
	assert!(state.access(member).unwrap().is_owner());
	assert!(!state.access(owner).unwrap().is_owner());
	state.transfer_ownership(member, owner, now).unwrap();
	assert!(
		state
			.accept_invitation(Uuid::new_v4().into(), "next", &still_pending, true, now)
			.is_err()
	);
	state.remove_member(owner, member, now).unwrap();
	assert!(
		state
			.accept_invitation(member, "member", &token, true, now)
			.is_err()
	);
}

#[tokio::test]
async fn an_invitation_lookup_cannot_override_expiry_or_a_prior_acceptance() {
	OutsideTx::test_root(async |outside| {
		let now = DateTime::UNIX_EPOCH;
		let (mut state, _) = participants(1, now);
		let owner = state.workspace.owner_identity_id;
		let member = Uuid::new_v4().into();
		let (id, token) = state.invite(owner, "member".into(), true, now).unwrap();
		let expiry = state.invitations[&id].invitation.expires_at;
		let directory = Directory(Mutex::new(vec![state.clone()]));
		let repository = MemoryRepository::new(state.clone());
		let joined = join_workspace(
			outside,
			&directory,
			&repository,
			member,
			"member",
			&token,
			true,
		)
		.await
		.unwrap();
		assert_eq!(joined, state.workspace.id);
		assert!(repository.snapshot().access(member).is_ok());
		assert!(
			join_workspace(
				outside,
				&directory,
				&repository,
				Uuid::new_v4().into(),
				"member",
				&token,
				true
			)
			.await
			.is_err()
		);
		let expired = MemoryRepository::new(state);
		expired.set_time(expiry);
		assert!(
			join_workspace(
				outside, &directory, &expired, member, "member", &token, true
			)
			.await
			.is_err()
		);
		assert!(expired.snapshot().access(member).is_err());
	})
	.await;
}
