use super::*;
use aidash_domain::ForbiddenReason;
use chrono::{Duration, TimeZone};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Default)]
struct Memory {
	person: String,
	deny_node: bool,
	deny_create: bool,
	deny_references: bool,
	node_people: Vec<String>,
	spaces: BTreeMap<Uuid, ScratchSpace>,
	binding: Option<(Uuid, String)>,
	bound_run: Option<Uuid>,
	cleared: Vec<Uuid>,
	stopped_duties_for: Vec<Uuid>,
	read_loads: usize,
	locked_loads: usize,
	runtime_hosts: Vec<HostAllowlist>,
	runtime_settings: Vec<ScratchSettings>,
	ceilings: Option<ScratchCeilings>,
}

#[async_trait]
impl ScratchScope for Memory {
	fn person(&self) -> &str {
		&self.person
	}
	async fn default_space(&mut self, node: &NodeName) -> Result<ScratchSpaceId> {
		self.spaces
			.values()
			.find(|space| space.is_default && &space.node == node)
			.map(|space| space.id)
			.ok_or_else(|| Error::NotFound("Node Scratch Space".into()))
	}
	async fn require_node_admin(&mut self, _: &NodeName) -> Result<()> {
		if self.person == "alice" {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}

	async fn require_node_use(&mut self, _: &NodeName, person: &str) -> Result<()> {
		self.node_people.push(person.to_owned());
		if self.deny_node {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn require_create(&mut self, _: &NodeName) -> Result<()> {
		if self.deny_create {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn limits(&mut self, _: &NodeName) -> Result<(ScratchCeilings, HostAllowlist)> {
		Ok((
			self.ceilings.clone().unwrap_or_default(),
			HostAllowlist::Hosts(BTreeSet::from(["example.com".into()])),
		))
	}
	async fn validate_references(
		&mut self,
		_: &NodeName,
		settings: &ScratchSettings,
	) -> Result<()> {
		if (self.deny_references && !settings.external_services.is_empty())
			|| settings.external_services.iter().any(|id| id != "approved")
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	async fn validate_runtime(&mut self, _: &NodeName, settings: &ScratchSettings) -> Result<()> {
		self.runtime_hosts.push(settings.allowed_hosts.clone());
		self.runtime_settings.push(settings.clone());
		Ok(())
	}
	async fn validate_owner(&mut self, person: &str) -> Result<()> {
		self.validate_members(&BTreeSet::from([person.to_owned()]))
			.await
	}
	async fn validate_members(&mut self, members: &BTreeSet<String>) -> Result<()> {
		if members
			.iter()
			.any(|member| member != "alice" && member != "bob")
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	async fn insert(&mut self, space: &ScratchSpace) -> Result<()> {
		self.spaces.insert(space.id, space.clone());
		Ok(())
	}
	async fn load_for_update(&mut self, id: Uuid) -> Result<ScratchSpace> {
		self.locked_loads += 1;
		self.spaces
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("space".into()))
	}
	async fn load(&mut self, id: Uuid) -> Result<ScratchSpace> {
		self.read_loads += 1;
		self.spaces
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("space".into()))
	}
	async fn list(&mut self, node: &NodeName) -> Result<Vec<ScratchSpace>> {
		Ok(self
			.spaces
			.values()
			.filter(|space| &space.node == node)
			.cloned()
			.collect())
	}
	async fn save(&mut self, space: &ScratchSpace) -> Result<()> {
		self.spaces.insert(space.id, space.clone());
		Ok(())
	}
	async fn touch(&mut self, id: Uuid, now: DateTime<Utc>) -> Result<()> {
		let space = self.spaces.get_mut(&id).unwrap();
		if space.last_used_at < now - Duration::minutes(1) {
			space.last_used_at = now;
		}
		Ok(())
	}
	async fn delete(&mut self, id: Uuid) -> Result<()> {
		self.spaces.remove(&id);
		Ok(())
	}
	async fn stop_duties(&mut self, space: &ScratchSpace) -> Result<()> {
		assert_eq!(space.state, ScratchState::Deleted);
		self.stopped_duties_for.push(space.id);
		Ok(())
	}
	async fn clear_contents(&mut self, id: Uuid) -> Result<()> {
		self.cleared.push(id);
		self.spaces.get_mut(&id).unwrap().wipe_generation += 1;
		Ok(())
	}
	async fn run_binding(&mut self, run: &Run) -> Result<(Uuid, String)> {
		self.bound_run = Some(run.id);
		self.binding
			.clone()
			.ok_or_else(|| Error::NotFound("binding".into()))
	}
}

#[tokio::test]
async fn reads_do_not_lock_but_settings_updates_do() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	create(&mut scope, &space).await.unwrap();
	read(&mut scope, space.id, now).await.unwrap();
	assert_eq!((scope.read_loads, scope.locked_loads), (1, 0));
	update_settings(&mut scope, space.id, now, 0, space.settings)
		.await
		.unwrap();
	assert_eq!((scope.read_loads, scope.locked_loads), (1, 1));
}

fn space(now: DateTime<Utc>) -> ScratchSpace {
	ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		name: "Project".into(),
		creator: "alice".into(),
		members: BTreeSet::new(),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings {
			allowed_hosts: HostAllowlist::Hosts(BTreeSet::new()),
			..ScratchSettings::default()
		},
		created_at: now,
		last_used_at: now,
	}
}

#[tokio::test]
async fn membership_and_policy_bound_settings_control_mutations() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	let id = space.id;
	scope.person = "mallory".into();
	assert!(create(&mut scope, &space).await.is_err());
	scope.person = "alice".into();
	create(&mut scope, &space).await.unwrap();
	scope.deny_node = true;
	assert!(matches!(
		read(&mut scope, id, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	scope.deny_node = false;
	scope.person = "bob".into();
	assert!(matches!(
		read(&mut scope, id, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	scope.person = "alice".into();
	assert!(matches!(
		add_member(&mut scope, id, now, "outsider").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	add_member(&mut scope, id, now, "bob").await.unwrap();
	scope.person = "bob".into();
	let mut approved = space.settings.clone();
	approved.allowed_hosts = HostAllowlist::Hosts(BTreeSet::from(["example.com".into()]));
	approved.external_services.insert("approved".into());
	update_settings(&mut scope, id, now, 0, approved)
		.await
		.unwrap();
	assert_eq!(
		scope.spaces[&id].settings.external_services,
		BTreeSet::from(["approved".into()])
	);
	let mut settings = space.settings.clone();
	settings.allowed_hosts = HostAllowlist::Hosts(BTreeSet::from(["outside.example".into()]));
	assert!(
		update_settings(&mut scope, id, now, 1, settings)
			.await
			.is_err()
	);
	let mut settings = space.settings.clone();
	settings.external_services.insert("unapproved".into());
	assert!(matches!(
		update_settings(&mut scope, id, now, 1, settings).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		scope.spaces[&id].settings.external_services,
		BTreeSet::from(["approved".into()])
	);
	scope.person = "alice".into();
	remove_member(&mut scope, id, now, "bob").await.unwrap();
	scope.person = "bob".into();
	assert!(matches!(
		read(&mut scope, id, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	scope.person = "alice".into();
	clear(&mut scope, id, now).await.unwrap();
	assert_eq!(scope.cleared, vec![id]);
	assert_eq!(scope.spaces[&id].wipe_generation, 1);
	assert!(read(&mut scope, id, now).await.is_ok());
}

#[tokio::test]
async fn only_the_named_space_creator_can_clear_or_delete() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	let id = space.id;
	create(&mut scope, &space).await.unwrap();
	add_member(&mut scope, id, now, "bob").await.unwrap();
	scope.person = "bob".into();
	let later = now + Duration::days(15);
	assert!(matches!(
		clear(&mut scope, id, later).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert!(matches!(
		delete(&mut scope, id, later).await,
		Err(Error::ForbiddenBecause(_))
	));
	scope.person = "alice".into();
	clear(&mut scope, id, later).await.unwrap();
	assert!(read(&mut scope, id, later).await.is_ok());
	assert_eq!(scope.cleared, vec![id]);
	// Clearing keeps the space in use, so it stops no Duty (#1377).
	assert!(scope.stopped_duties_for.is_empty());
	delete(&mut scope, id, later + Duration::days(15))
		.await
		.unwrap();
	assert!(
		read(&mut scope, id, later + Duration::days(15))
			.await
			.is_err()
	);
	assert_eq!(scope.cleared, vec![id, id]);
	assert_eq!(scope.stopped_duties_for, vec![id]);
}

#[tokio::test]
async fn stale_settings_revision_does_not_overwrite_another_members_edit() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	create(&mut scope, &space).await.unwrap();
	let mut first = space.settings.clone();
	first.cpu_millis = 2000;
	update_settings(&mut scope, space.id, now, 0, first)
		.await
		.unwrap();
	assert!(matches!(
		update_settings(&mut scope, space.id, now, 0, space.settings).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(scope.spaces[&space.id].settings.cpu_millis, 2000);
}

#[tokio::test]
async fn run_requires_starter_authority_and_receiving_node() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	let id = space.id;
	create(&mut scope, &space).await.unwrap();
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	scope.person = "agent:worker".into();
	scope.binding = Some((id, "mallory".into()));
	assert!(matches!(
		scratch_space_for_run(&mut scope, &run, now).await,
		Err(Error::ForbiddenBecause(_))
	));
	scope.binding = Some((id, "alice".into()));
	run.node = NodeName::derived("remote");
	assert!(matches!(
		scratch_space_for_run(&mut scope, &run, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	run.node = space.node;
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now + Duration::days(1))
			.await
			.unwrap(),
		id
	);
	assert_eq!(scope.spaces[&id].last_used_at, now + Duration::days(1));
	assert_eq!(scope.node_people.last().map(String::as_str), Some("alice"));
	// A later operator revocation is checked again before the next Run.
	scope.spaces.get_mut(&id).unwrap().settings.docker_enabled = true;
	assert!(
		scratch_space_for_run(&mut scope, &run, now + Duration::days(1))
			.await
			.is_err()
	);
}

#[tokio::test]
async fn removing_a_conversation_starter_revokes_their_runs() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	create(&mut scope, &space).await.unwrap();
	add_member(&mut scope, space.id, now, "bob").await.unwrap();
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "bob".into()));
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now).await.unwrap(),
		space.id
	);
	remove_member(&mut scope, space.id, now, "bob")
		.await
		.unwrap();
	assert!(matches!(
		scratch_space_for_run(&mut scope, &run, now).await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[tokio::test]
async fn listing_shows_only_spaces_available_to_the_person_on_that_node() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let shared = space(now);
	let mut private = space(now);
	private.name = "Private".into();
	let mut remote = space(now);
	remote.node = NodeName::derived("remote");
	create(&mut scope, &shared).await.unwrap();
	create(&mut scope, &private).await.unwrap();
	create(&mut scope, &remote).await.unwrap();
	add_member(&mut scope, shared.id, now, "bob").await.unwrap();
	add_member(&mut scope, remote.id, now, "bob").await.unwrap();
	scope.person = "bob".into();
	let visible = list(&mut scope, &shared.node, now).await.unwrap();
	assert_eq!(
		visible.iter().map(|value| value.id).collect::<Vec<_>>(),
		vec![shared.id]
	);
}

#[tokio::test]
async fn threads_reuse_the_node_default_and_may_choose_a_named_space() {
	let now = Utc::now();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let named = space(now);
	create(&mut scope, &named).await.unwrap();
	let mut default = space(now);
	default.is_default = true;
	default.creator.clear();
	scope.spaces.insert(default.id, default.clone());
	scope.deny_create = true;
	for person in ["alice", "bob"] {
		scope.person = person.into();
		assert_eq!(
			select_for_thread(&mut scope, &named.node, None, now)
				.await
				.unwrap(),
			default.id
		);
	}
	assert!(matches!(
		select_for_thread(&mut scope, &named.node, Some(named.id), now).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert!(matches!(
		clear(&mut scope, default.id, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	scope.person = "alice".into();
	assert_eq!(
		select_for_thread(&mut scope, &named.node, Some(named.id), now)
			.await
			.unwrap(),
		named.id
	);
	assert!(matches!(
		select_for_thread(&mut scope, &NodeName::derived("other"), Some(named.id), now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	// Everyone may see the default space, so a member list change is a state refusal.
	assert!(matches!(
		add_member(&mut scope, default.id, now, "bob").await,
		Err(Error::Conflict(_))
	));
	assert!(matches!(
		remove_member(&mut scope, default.id, now, "bob").await,
		Err(Error::Conflict(_))
	));
	clear(&mut scope, default.id, now).await.unwrap();
	assert_eq!(scope.cleared, [default.id]);
	assert!(matches!(
		delete(&mut scope, default.id, now).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
}

#[tokio::test]
async fn agents_cannot_create_a_space_as_the_owner() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "agent:worker".into(),
		..Default::default()
	};
	let mut space = space(now);
	space.creator = scope.person.clone();
	assert!(matches!(
		create(&mut scope, &space).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert!(scope.spaces.is_empty());
}

#[tokio::test]
async fn members_can_use_services_already_shared_with_the_space() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let mut space = space(now);
	space.settings.external_services.insert("approved".into());
	create(&mut scope, &space).await.unwrap();
	add_member(&mut scope, space.id, now, "bob").await.unwrap();
	scope.person = "bob".into();
	scope.deny_references = true;
	assert_eq!(
		select_for_thread(&mut scope, &space.node, Some(space.id), now)
			.await
			.unwrap(),
		space.id
	);
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "bob".into()));
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now).await.unwrap(),
		space.id
	);
	update_settings(&mut scope, space.id, now, 0, space.settings.clone())
		.await
		.unwrap();
	let mut expanded = space.settings;
	expanded.external_services.insert("another-service".into());
	assert!(matches!(
		update_settings(&mut scope, space.id, now, 1, expanded).await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[tokio::test]
async fn run_admission_preserves_contents_after_long_inactivity() {
	let now = Utc::now();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	create(&mut scope, &space).await.unwrap();
	let later = now + Duration::days(365);
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "alice".into()));
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, later)
			.await
			.unwrap(),
		space.id
	);
	assert_eq!(scope.spaces[&space.id].wipe_generation, 0);
	assert!(scope.cleared.is_empty());
}

#[tokio::test]
async fn runtime_hosts_follow_a_narrowed_tenant_policy() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let mut space = space(now);
	create(&mut scope, &space).await.unwrap();
	space.settings.allowed_hosts = HostAllowlist::Hosts(BTreeSet::from([
		"example.com".into(),
		"withdrawn.example".into(),
	]));
	scope.spaces.insert(space.id, space.clone());
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "alice".into()));
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now).await.unwrap(),
		space.id
	);
	assert_eq!(
		scope.runtime_hosts.last(),
		Some(&HostAllowlist::Hosts(BTreeSet::from(
			["example.com".into()]
		)))
	);
	assert_eq!(
		scope.spaces[&space.id].settings.allowed_hosts,
		space.settings.allowed_hosts
	);
	scope
		.spaces
		.get_mut(&space.id)
		.unwrap()
		.settings
		.allowed_hosts = HostAllowlist::All;
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now).await.unwrap(),
		space.id
	);
	assert_eq!(
		scope.runtime_hosts.last(),
		Some(&HostAllowlist::Hosts(BTreeSet::from(
			["example.com".into()]
		)))
	);
	assert_eq!(
		scope.spaces[&space.id].settings.allowed_hosts,
		HostAllowlist::All
	);
}

#[tokio::test]
async fn existing_default_settings_follow_reduced_resource_ceilings() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let mut space = space(now);
	space.settings.daily_sent_bytes = Some(100 * 1024 * 1024 * 1024);
	space.settings.daily_received_bytes = Some(100 * 1024 * 1024 * 1024);
	create(&mut scope, &space).await.unwrap();
	let ceilings = ScratchCeilings {
		capacity_bytes: Some(50 * 1024 * 1024 * 1024),
		cpu_millis: 2000,
		memory_bytes: 8 * 1024 * 1024 * 1024,
		daily_sent_bytes: 10 * 1024 * 1024 * 1024,
		daily_received_bytes: 20 * 1024 * 1024 * 1024,
		..ScratchCeilings::default()
	};
	scope.ceilings = Some(ceilings.clone());
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "alice".into()));
	assert_eq!(
		scratch_space_for_run(&mut scope, &run, now).await.unwrap(),
		space.id
	);
	let settings = scope.runtime_settings.last().unwrap();
	assert_eq!(
		(
			settings.capacity_bytes,
			settings.cpu_millis,
			settings.memory_bytes,
			settings.daily_sent_bytes,
			settings.daily_received_bytes
		),
		(
			// A lowered capacity ceiling never shrinks an existing volume (#1168).
			space.settings.capacity_bytes,
			ceilings.cpu_millis,
			ceilings.memory_bytes,
			Some(ceilings.daily_sent_bytes),
			Some(ceilings.daily_received_bytes)
		)
	);
	assert_eq!(scope.spaces[&space.id].settings, space.settings);
}

#[tokio::test]
async fn disabled_existing_member_does_not_block_new_member() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let mut space = space(now);
	space.members.insert("disabled".into());
	let id = space.id;
	scope.spaces.insert(id, space);
	add_member(&mut scope, id, now, "bob").await.unwrap();
	assert!(scope.spaces[&id].members.contains("bob"));
}

#[tokio::test]
async fn fresh_run_admission_does_not_lock_the_space() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let space = space(now);
	create(&mut scope, &space).await.unwrap();
	let mut run =
		crate::test_support::run_of(crate::test_support::snapshot("aidash://local", "agent"));
	run.node = space.node.clone();
	scope.binding = Some((space.id, "alice".into()));
	scratch_space_for_run(&mut scope, &run, now).await.unwrap();
	assert_eq!(scope.locked_loads, 0);
}

#[tokio::test]
async fn default_space_refuses_fold_verification_while_named_space_accepts_it() {
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut scope = Memory {
		person: "alice".into(),
		..Default::default()
	};
	let mut default_space = space(now);
	default_space.is_default = true;
	let default_id = default_space.id;
	scope.spaces.insert(default_id, default_space.clone());

	let mut named_space = space(now);
	named_space.is_default = false;
	let named_id = named_space.id;
	scope.spaces.insert(named_id, named_space.clone());

	let policy = aidash_domain::scratch::FoldVerificationPolicy {
		command: Some("pytest".into()),
		integration_criteria: Some("Consistent totals.".into()),
	};

	let mut default_update = default_space.settings;
	default_update.fold_verification = Some(policy.clone());
	assert!(
		update_settings(&mut scope, default_id, now, 0, default_update)
			.await
			.is_err()
	);

	let mut named_update = named_space.settings;
	named_update.fold_verification = Some(policy);
	named_update.completion_review = true;
	update_settings(&mut scope, named_id, now, 0, named_update)
		.await
		.unwrap();
	assert!(scope.spaces[&named_id].settings.completion_review);
	assert!(scope.spaces[&named_id].settings.fold_verification.is_some());
}
