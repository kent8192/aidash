use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::duties::{ModeChoice, Trigger, TriggerChoice};
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};

struct Fake {
	subject: String,
	credential: Uuid,
	now: DateTime<Utc>,
	/// Threads the person holds every action on.
	threads: BTreeSet<Uuid>,
	/// Actions refused everywhere.
	refused: BTreeSet<&'static str>,
	administers: bool,
	bypass: bool,
	agents: BTreeMap<String, Vec<String>>,
	people: BTreeSet<String>,
	tier: Option<u32>,
	duties: BTreeMap<Uuid, Duty>,
	ticks: Vec<Tick>,
	/// Who last set each Budget targeting a Duty.
	budgets: BTreeMap<Uuid, Vec<String>>,
	manages_budgets: bool,
	/// The Duties handed over, and to whom.
	handed_over: Vec<(Uuid, String)>,
	/// Deleted Threads, and when.
	deleted: BTreeMap<Uuid, DateTime<Utc>>,
	/// Whether a deleted Thread's Scratch Space can no longer be used.
	scratch_gone: bool,
	/// Threads opened in place of a deleted one: (deleted, new, title).
	reopened: Vec<(Uuid, Uuid, String)>,
	/// Named Scratch Spaces the Requester can no longer use, with why.
	unusable_spaces: BTreeMap<Uuid, String>,
}

impl Fake {
	fn new(subject: &str) -> Self {
		Self {
			subject: subject.into(),
			credential: Uuid::new_v4(),
			now: "2026-11-13T00:00:00Z".parse().unwrap(),
			threads: BTreeSet::new(),
			refused: BTreeSet::new(),
			administers: false,
			bypass: false,
			agents: BTreeMap::from([(
				"reporter".to_owned(),
				vec!["1.0.0".to_owned(), "1.2.0".to_owned()],
			)]),
			people: ["alice", "bob", "carol"].map(str::to_owned).into(),
			tier: None,
			duties: BTreeMap::new(),
			ticks: vec![],
			budgets: BTreeMap::new(),
			manages_budgets: false,
			handed_over: vec![],
			deleted: BTreeMap::new(),
			scratch_gone: false,
			reopened: vec![],
			unusable_spaces: BTreeMap::new(),
		}
	}

	fn acting_as(mut self, subject: &str) -> Self {
		self.subject = subject.into();
		self.credential = Uuid::new_v4();
		self
	}
}

#[async_trait]
impl DutyScope for Fake {
	fn subject(&self) -> &str {
		&self.subject
	}
	async fn requester_credential(&mut self) -> Result<Uuid> {
		Ok(self.credential)
	}
	async fn created_by(&mut self, run: Uuid, key: &str) -> Result<Option<Duty>> {
		Ok(self
			.duties
			.values()
			.find(|duty| {
				duty.created_by_run_id == Some(run) && duty.creation_key.as_deref() == Some(key)
			})
			.cloned())
	}
	fn now(&self) -> DateTime<Utc> {
		self.now
	}
	async fn require_thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		if self.threads.contains(&thread) && !self.refused.contains(action) {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
	async fn sees_thread(&mut self, thread: Uuid) -> Result<bool> {
		Ok(self.threads.contains(&thread))
	}
	async fn administers(&mut self) -> Result<bool> {
		Ok(self.administers)
	}
	async fn mode_allowed(&mut self, mode: ApprovalMode) -> Result<bool> {
		Ok(mode != ApprovalMode::Bypass || self.bypass)
	}
	async fn require_playbook(&mut self, _: &EntityRef) -> Result<()> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn require_conductor(
		&mut self,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<()> {
		selection
			.map(|_| ())
			.ok_or(aidash_domain::TaskModelRefusal::TaskModelRequired.into())
	}
	async fn require_agent(
		&mut self,
		agent: &EntityRef,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<()> {
		if self
			.agents
			.get(&agent.id)
			.is_some_and(|versions| versions.contains(&agent.version))
		{
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
	async fn newer_agent_version(&mut self, agent: &EntityRef) -> Result<Option<String>> {
		Ok(self
			.agents
			.get(&agent.id)
			.and_then(|versions| versions.last())
			.filter(|newest| **newest != agent.version)
			.cloned())
	}
	async fn is_person(&mut self, subject: &str) -> Result<bool> {
		Ok(self.people.contains(subject))
	}
	async fn tier_cap(&mut self) -> Result<Option<u32>> {
		Ok(self.tier)
	}
	async fn count(&mut self) -> Result<i64> {
		Ok(self.duties.len() as i64)
	}
	async fn open_thread(&mut self, from: Uuid, definition: &Definition) -> Result<Uuid> {
		assert!(self.threads.contains(&from));
		assert!(!definition.title.is_empty());
		// The Requester opens it, so they hold everything in it.
		let own = Uuid::new_v4();
		self.threads.insert(own);
		Ok(own)
	}
	async fn open_thread_in(&mut self, node: &NodeName, _: &Definition) -> Result<Uuid> {
		if node.as_str() == "warm-stone-ijkl9012" {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		let own = Uuid::new_v4();
		self.threads.insert(own);
		Ok(own)
	}
	async fn require_scratch_space(&mut self, duty: &Duty) -> Result<()> {
		match duty
			.definition
			.scratch_space_id
			.and_then(|space| self.unusable_spaces.get(&space))
		{
			Some(reason) => Err(Error::Invalid(reason.clone())),
			None => Ok(()),
		}
	}
	async fn thread_deleted_at(&mut self, thread: Uuid) -> Result<Option<DateTime<Utc>>> {
		Ok(self.deleted.get(&thread).copied())
	}
	async fn reopen_thread(
		&mut self,
		deleted: Uuid,
		deleted_at: DateTime<Utc>,
		definition: &Definition,
	) -> Result<Uuid> {
		assert_eq!(self.deleted.get(&deleted), Some(&deleted_at));
		if self.scratch_gone {
			return Err(Error::Invalid("the Scratch Space is gone".into()));
		}
		let own = Uuid::new_v4();
		self.threads.insert(own);
		self.reopened.push((deleted, own, definition.title.clone()));
		Ok(own)
	}
	async fn bind_replacement_thread(&mut self, duty: &Duty, deleted: Uuid) -> Result<()> {
		let stored = self
			.duties
			.get_mut(&duty.id)
			.ok_or_else(|| Error::NotFound("duty not found".into()))?;
		assert_eq!(stored.thread_id, deleted);
		stored.thread_id = duty.thread_id;
		stored.origin_thread_id = duty.origin_thread_id;
		Ok(())
	}
	async fn insert(&mut self, duty: &Duty) -> Result<()> {
		self.duties.insert(duty.id, duty.clone());
		Ok(())
	}
	async fn load_for_update(&mut self, id: Uuid) -> Result<Duty> {
		self.load(id).await
	}
	async fn load(&mut self, id: Uuid) -> Result<Duty> {
		self.duties
			.get(&id)
			.cloned()
			.ok_or_else(|| Error::NotFound("duty not found".into()))
	}
	async fn save(&mut self, duty: &Duty) -> Result<()> {
		let mut saved = duty.clone();
		saved.revision += 1;
		self.duties.insert(duty.id, saved);
		Ok(())
	}
	async fn delete(&mut self, id: Uuid) -> Result<()> {
		self.duties.remove(&id);
		Ok(())
	}
	async fn hand_over(&mut self, duty: &Duty, successor: &str) -> Result<()> {
		assert_eq!(successor, self.subject);
		// The Duty's own Thread becomes the successor's, with every action.
		if duty.origin_thread_id.is_some() && !self.deleted.contains_key(&duty.thread_id) {
			self.threads.insert(duty.thread_id);
		}
		self.handed_over.push((duty.id, successor.to_owned()));
		Ok(())
	}
	async fn budget_setters(&mut self, duty: Uuid) -> Result<Vec<String>> {
		Ok(self.budgets.get(&duty).cloned().unwrap_or_default())
	}
	async fn manages_budgets(&mut self) -> Result<bool> {
		Ok(self.manages_budgets)
	}
	async fn list(&mut self, listing: Listing) -> Result<Vec<Duty>> {
		Ok(self
			.duties
			.values()
			.filter(|duty| match listing {
				Listing::Thread(thread) => {
					duty.thread_id == thread || duty.origin_thread_id == Some(thread)
				}
				Listing::Mine => duty.requester == self.subject,
				Listing::Tenant => true,
				Listing::ScratchSpace(space) => duty.definition.scratch_space_id == Some(space),
			})
			.cloned()
			.collect())
	}
	async fn ticks(&mut self, id: Uuid, _: u32) -> Result<Vec<Tick>> {
		Ok(self
			.ticks
			.iter()
			.filter(|tick| tick.duty_id == id)
			.cloned()
			.collect())
	}
}

fn definition() -> Definition {
	Definition {
		scratch_space_id: None,
		completion_review: None,
		playbook: None,
		task_model: None,
		title: "Weekly dependency check".into(),
		mission: "List outdated dependencies.".into(),
		procedure: "1. Check every manifest.".into(),
		goal: None,
		conductor: false,
		agent: Some(EntityRef {
			id: "reporter".into(),
			version: "1.0.0".into(),
		}),
		trigger: Some(Trigger::Cron {
			expression: "0 9 * * mon".into(),
			time_zone: "Asia/Tokyo".into(),
		}),
		approval_mode: None,
		max_lateness_seconds: 3600,
		pause_after_failures: 3,
		router: None,
		watcher: None,
		router_tool: None,
		watcher_tool: None,
		allowed_script_tools: vec![],
	}
}

fn alice_in(thread: Uuid) -> Fake {
	let mut fake = Fake::new("alice");
	fake.threads.insert(thread);
	fake
}

#[rstest]
#[tokio::test]
async fn a_registered_duty_acts_as_its_requester_and_knows_its_next_time() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut scope = alice_in(thread);
	// Act
	let duty = register(&mut scope, thread, definition(), Origin::Person)
		.await
		.unwrap();
	// Assert: Monday 09:00 in Tokyo after Friday 2026-11-13 00:00 UTC.
	assert_eq!(duty.requester, "alice");
	assert_eq!(duty.credential_id, scope.credential);
	assert_eq!(
		duty.next_scheduled_at,
		Some("2026-11-16T00:00:00Z".parse().unwrap())
	);
	assert_eq!(duty.halt, None);
	assert!(scope.duties.contains_key(&duty.id));
}

#[rstest]
#[tokio::test]
async fn registering_needs_duty_create_and_task_create_in_the_thread() {
	for action in [duties::CREATE, "task.create", "thread.read"] {
		// Arrange
		let thread = Uuid::new_v4();
		let mut scope = alice_in(thread);
		scope.refused.insert(action);
		// Act
		let result = register(&mut scope, thread, definition(), Origin::Person).await;
		// Assert
		assert!(
			matches!(
				result,
				Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
			),
			"{action}"
		);
		assert!(scope.duties.is_empty());
	}
}

#[rstest]
#[tokio::test]
async fn a_duty_names_only_what_its_requester_may_use() {
	let thread = Uuid::new_v4();
	let mut unknown_agent = definition();
	unknown_agent.agent.as_mut().unwrap().version = "9.9.9".into();
	let mut bypass = definition();
	bypass.approval_mode = Some(ApprovalMode::Bypass);
	let mut negative = definition();
	negative.pause_after_failures = -1;
	for (case, expect_forbidden) in [(unknown_agent, true), (bypass, false), (negative, false)] {
		// Arrange
		let mut scope = alice_in(thread);
		// Act
		let result = register(&mut scope, thread, case, Origin::Person).await;
		// Assert
		match result {
			Err(Error::ForbiddenBecause(_)) => assert!(expect_forbidden),
			Err(Error::Invalid(_) | Error::Domain(_)) => assert!(!expect_forbidden),
			other => panic!("unexpected {other:?}"),
		}
		assert!(scope.duties.is_empty());
	}
}

/// There is no minimum interval and no count limit but a plan's (#1012).
#[rstest]
#[tokio::test]
async fn any_frequency_and_any_number_of_duties_unless_a_plan_caps_them() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut scope = alice_in(thread);
	let mut every_second = definition();
	every_second.trigger = Some(Trigger::Interval { every_seconds: 1 });
	// Act
	let frequent = register(&mut scope, thread, every_second, Origin::Person).await;
	for _ in 0..20 {
		register(&mut scope, thread, definition(), Origin::Person)
			.await
			.unwrap();
	}
	scope.tier = Some(21);
	let over_plan = register(&mut scope, thread, definition(), Origin::Person).await;
	// Assert
	assert!(frequent.is_ok(), "{frequent:?}");
	assert_eq!(scope.duties.len(), 21);
	assert!(
		matches!(over_plan, Err(Error::Domain(aidash_domain::Error::Conflict(message))) if message.starts_with("DUTY_LIMIT"))
	);
}

#[rstest]
#[tokio::test]
async fn only_the_requester_changes_it_and_a_new_trigger_counts_from_now() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	let mut bob = alice_in(thread).acting_as("bob");
	bob.duties = alice.duties.clone();
	bob.administers = true;
	let patch = Patch {
		trigger: Some(TriggerChoice::Set(Trigger::Interval {
			every_seconds: 86_400,
		})),
		approval_mode: Some(ModeChoice::DontAsk),
		..Patch::default()
	};
	// Act
	let refused = update(&mut bob, duty.id, patch.clone()).await;
	let changed = update(&mut alice, duty.id, patch).await.unwrap();
	// Assert
	assert!(refused.is_err());
	assert_eq!(
		changed.definition.approval_mode,
		Some(ApprovalMode::DontAsk)
	);
	assert_eq!(changed.anchor, alice.now);
	assert_eq!(
		changed.next_scheduled_at,
		Some("2026-11-14T00:00:00Z".parse().unwrap())
	);
}

#[rstest]
#[tokio::test]
async fn an_administrator_pauses_but_only_the_requester_resumes() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	// The administrator can see the Thread and register there too, so
	// nothing but the resume rule refuses them.
	let mut admin = alice_in(thread).acting_as("admin");
	admin.administers = true;
	admin.duties = alice.duties.clone();
	// Act
	let paused = pause(&mut admin, duty.id).await.unwrap();
	let refused = resume(&mut admin, duty.id).await;
	alice.duties = admin.duties.clone();
	let resumed = resume(&mut alice, duty.id).await.unwrap();
	// Assert
	assert_eq!(paused.halt, Some(Halt::Paused));
	assert!(
		matches!(&refused, Err(Error::Domain(aidash_domain::Error::Invalid(message)))
			if message.starts_with("only the Duty's Requester can resume it")),
		"{refused:?}"
	);
	assert_eq!(resumed.halt, None);
	assert_eq!(resumed.requester, "alice");
}

#[rstest]
#[tokio::test]
async fn a_successor_takes_a_departed_requesters_duty_over_then_resumes_it() {
	// Arrange: Alice left; the Duty stopped.
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let mut duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	duty.stop(Halt::RequesterLeft, alice.now);
	let mut admin = Fake::new("admin");
	admin.administers = true;
	admin.duties.insert(duty.id, duty.clone());
	// Act
	let named = name_successor(&mut admin, duty.id, "carol").await.unwrap();
	// Both may read the Duty's own Thread (#1008); only the successor takes
	// it over, and resuming does not (ADR 0145).
	let mut carol = alice_in(thread).acting_as("carol");
	carol.duties = admin.duties.clone();
	carol.threads.insert(duty.thread_id);
	let mut bob = alice_in(thread).acting_as("bob");
	bob.duties = admin.duties.clone();
	bob.threads.insert(duty.thread_id);
	let refused = take_over(&mut bob, duty.id).await;
	let resumed_first = resume(&mut carol, duty.id).await;
	let taken = take_over(&mut carol, duty.id).await.unwrap();
	let resumed = resume(&mut carol, duty.id).await.unwrap();
	// Assert
	assert_eq!(named.successor.as_deref(), Some("carol"));
	assert!(refused.is_err());
	assert!(resumed_first.is_err());
	assert_eq!(taken.requester, "carol");
	assert_eq!(taken.halt, Some(Halt::Paused));
	assert_eq!(taken.successor, None);
	assert_eq!(
		taken.credential_id, duty.credential_id,
		"taking over changes no credential; resuming does"
	);
	assert_eq!(resumed.credential_id, carol.credential);
	assert_eq!(resumed.halt, None);
	assert!(
		name_successor(&mut admin, duty.id, "mallory")
			.await
			.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn others_see_a_duty_only_through_its_thread() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	let mut outsider = Fake::new("bob");
	outsider.duties = alice.duties.clone();
	// Act + Assert
	assert!(matches!(
		detail(&mut outsider, duty.id).await,
		Err(Error::NotFound(_))
	));
	let shown = detail(&mut alice, duty.id).await.unwrap();
	assert!(shown.may_edit);
	assert_eq!(shown.newer_agent_version.as_deref(), Some("1.2.0"));
	assert!(matches!(
		list(&mut outsider, Listing::Tenant).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
}

#[rstest]
#[tokio::test]
async fn a_retried_agent_call_returns_the_duty_it_registered() {
	// Arrange
	let thread = Uuid::new_v4();
	let run_id = Uuid::new_v4();
	let mut scope = alice_in(thread);
	let origin = Origin::Agent {
		run_id,
		key: "call-7".into(),
	};
	// Act
	let first = register(&mut scope, thread, definition(), origin.clone())
		.await
		.unwrap();
	let again = register(&mut scope, thread, definition(), origin)
		.await
		.unwrap();
	let another = register(
		&mut scope,
		thread,
		definition(),
		Origin::Agent {
			run_id,
			key: "call-8".into(),
		},
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(again.id, first.id);
	assert_ne!(another.id, first.id);
	assert_eq!(scope.duties.len(), 2);
}

#[rstest]
#[tokio::test]
async fn a_watcher_runs_at_the_next_pass_once_set_and_never_once_removed() {
	// Arrange
	let thread = Uuid::new_v4();
	let mut fake = alice_in(thread);
	let duty = register(&mut fake, thread, definition(), Origin::Person)
		.await
		.unwrap();
	assert_eq!(duty.watcher_next_at, None);
	let watcher: aidash_domain::duties::Patch = serde_json::from_value(serde_json::json!({
		"watcher": {"script": {"language": "shell", "source": "echo '[]'"}, "every_seconds": 300},
	}))
	.unwrap();
	// Act
	let watched = update(&mut fake, duty.id, watcher).await.unwrap();
	let removal: aidash_domain::duties::Patch =
		serde_json::from_value(serde_json::json!({"watcher": {"kind": "none"}})).unwrap();
	let unwatched = update(&mut fake, duty.id, removal).await.unwrap();
	// Assert: the time trigger did not move, the Watcher's own clock did.
	assert_eq!(watched.watcher_next_at, Some(fake.now));
	assert_eq!(watched.next_scheduled_at, duty.next_scheduled_at);
	assert_eq!(unwatched.watcher_next_at, None);
	// Act: a Watcher that names a Script tool version has the same clock.
	fake.now += chrono::Duration::seconds(30);
	let named: aidash_domain::duties::Patch = serde_json::from_value(serde_json::json!({
		"watcher": {"every_seconds": 300}, "watcher_tool": "find-invoices@1.0.0",
	}))
	.unwrap();
	let named = update(&mut fake, duty.id, named).await.unwrap();
	assert_eq!(named.watcher_next_at, Some(fake.now));
	fake.now += chrono::Duration::seconds(30);
	let switched: aidash_domain::duties::Patch =
		serde_json::from_value(serde_json::json!({"watcher_tool": "find-invoices@1.1.0"})).unwrap();
	let switched = update(&mut fake, duty.id, switched).await.unwrap();
	assert_eq!(switched.watcher_next_at, Some(fake.now));
}

mod templates {
	//! Duties set up from Marketplace templates (#1011 D4).
	use super::*;
	use aidash_domain::ForbiddenReason;
	use aidash_domain::duties::{
		events::TriggerKind,
		templates::{Slot, Source, Template, TriggerNote},
	};

	fn source(version: &str) -> Source {
		Source {
			key: format!("key-{version}"),
			repository: "aidash://deployment/node".into(),
			owner_tenant: "publisher".into(),
			package_id: "dependency-check".into(),
			version: version.into(),
			install_key: Some(Uuid::nil()),
		}
	}

	fn template() -> Template {
		Template::from_duty(
			&definition(),
			&[TriggerKind::Webhook],
			&[
				TriggerNote {
					kind: Slot::Time,
					instruction: "Monday mornings.".into(),
				},
				TriggerNote {
					kind: Slot::Webhook,
					instruction: "Point the repository's push hook here.".into(),
				},
			],
			true,
		)
		.unwrap()
	}

	#[rstest]
	#[tokio::test]
	async fn the_chosen_agent_staffs_it_and_an_unapproved_one_is_refused() {
		let thread = Uuid::new_v4();
		let mut scope = Fake::new("bob");
		scope.threads.insert(thread);
		let chosen = EntityRef {
			id: "reporter".into(),
			version: "1.2.0".into(),
		};
		let duty = install_template(
			&mut scope,
			thread,
			&template(),
			Some(chosen.clone()),
			None,
			source("1.0.0"),
		)
		.await
		.unwrap();
		assert_eq!(duty.definition.agent, Some(chosen));
		// A suggested Agent this Node never approved is refused, as any is.
		let mut foreign = template();
		foreign.agent.as_mut().unwrap().id = "unknown".into();
		let refused =
			install_template(&mut scope, thread, &foreign, None, None, source("1.0.0")).await;
		assert!(
			matches!(
				refused,
				Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
			),
			"{refused:?}"
		);
		// No suggestion and no choice: the person must pick one.
		foreign.agent = None;
		let unstaffed =
			install_template(&mut scope, thread, &foreign, None, None, source("1.0.0")).await;
		assert!(matches!(unstaffed, Err(Error::Invalid(_))), "{unstaffed:?}");
	}

	#[rstest]
	#[tokio::test]
	async fn a_later_version_updates_the_work_only_when_the_requester_applies_it() {
		// Arrange
		let thread = Uuid::new_v4();
		let mut scope = Fake::new("bob");
		scope.threads.insert(thread);
		let duty = install_template(&mut scope, thread, &template(), None, None, source("1.0.0"))
			.await
			.unwrap();
		let renamed = update(
			&mut scope,
			duty.id,
			Patch {
				title: Some("Bob's check".into()),
				..Patch::default()
			},
		)
		.await
		.unwrap();
		let mut next = template();
		next.mission = "List outdated and vulnerable dependencies.".into();
		// Act
		let updated = update_from_template(&mut scope, duty.id, &next, source("1.1.0"))
			.await
			.unwrap();
		// Assert: the new work, bob's title, the new version, the same install key.
		assert_eq!(updated.definition.mission, next.mission);
		assert_eq!(updated.definition.title, renamed.definition.title);
		assert_eq!(updated.template, Some(source("1.1.0")));
		// Act + Assert: an older or the same version never applies.
		for stale in ["1.1.0", "0.9.0"] {
			let result = update_from_template(&mut scope, duty.id, &next, source(stale)).await;
			assert!(matches!(result, Err(Error::Invalid(_))), "{stale}");
		}
		// Act + Assert: only the Requester applies it.
		let mut alice = scope.acting_as("alice");
		alice.administers = true;
		let result = update_from_template(&mut alice, duty.id, &next, source("2.0.0")).await;
		assert!(result.is_err());
	}
}

/// Taking a Duty over makes its own Thread the successor's, so a policy that
/// limits Threads to their owner lets them resume it (#1011, ADR 0145).
/// Resuming hands nothing over.
#[rstest]
#[tokio::test]
async fn a_successor_takes_over_the_dutys_own_thread() {
	// Arrange: Alice left; Carol, named, holds nothing in the Duty's Thread.
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let mut duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	assert!(duty.origin_thread_id.is_some());
	duty.stop(Halt::RequesterLeft, alice.now);
	duty.successor = Some("carol".into());
	let mut carol = alice_in(thread).acting_as("carol");
	carol.duties.insert(duty.id, duty.clone());
	assert!(!carol.threads.contains(&duty.thread_id));
	// Act
	let taken = take_over(&mut carol, duty.id).await.unwrap();
	// Assert
	assert_eq!(taken.requester, "carol");
	assert_eq!(carol.handed_over, vec![(duty.id, "carol".to_owned())]);
	assert!(carol.threads.contains(&duty.thread_id));
	resume(&mut carol, duty.id).await.unwrap();
	assert_eq!(
		carol.handed_over.len(),
		1,
		"the Requester's own resume hands nothing over"
	);
}

/// A Duty whose own Thread was deleted gets a new one when its Requester
/// resumes it, in place of the deleted one, whatever stopped it (#991,
/// ADR 0145).
#[rstest]
#[case(Halt::ThreadDeleted)]
#[case(Halt::Paused)]
#[case(Halt::Failures)]
#[tokio::test]
async fn resuming_a_duty_whose_thread_was_deleted_opens_a_new_one(#[case] halt: Halt) {
	// Arrange
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let mut duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	let old = duty.thread_id;
	duty.stop(halt, alice.now);
	alice.duties.insert(duty.id, duty.clone());
	alice.deleted.insert(old, alice.now);
	alice.threads.remove(&old);
	// Act
	let resumed = resume(&mut alice, duty.id).await.unwrap();
	// Assert
	assert_eq!(resumed.halt, None);
	assert_ne!(resumed.thread_id, old);
	assert_eq!(
		alice.reopened,
		vec![(old, resumed.thread_id, definition().title)]
	);
	assert_eq!(resumed.origin_thread_id, Some(thread));
}

/// Deleting a Duty removes its Budgets (#1012 decision 25): a person needs
/// `budget.manage` for one someone else set, and an Agent deletes none that
/// a Budget targets, though it may pause it.
#[rstest]
#[tokio::test]
async fn deleting_a_duty_never_lifts_a_budget_someone_else_set() {
	// Arrange: an administrator set a Budget on Alice's Duty.
	let thread = Uuid::new_v4();
	let mut alice = alice_in(thread);
	let duty = register(&mut alice, thread, definition(), Origin::Person)
		.await
		.unwrap();
	alice.budgets.insert(duty.id, vec!["admin".into()]);
	// Act
	let by_agent = delete_by_agent(&mut alice, duty.id).await;
	let by_person = delete(&mut alice, duty.id).await;
	let paused = pause(&mut alice, duty.id).await;
	// Assert
	assert!(
		matches!(&by_agent, Err(Error::Domain(aidash_domain::Error::Invalid(message)))
			if message.contains("an Agent never removes a Budget")),
		"{by_agent:?}"
	);
	assert!(
		matches!(&by_person, Err(Error::Invalid(message)) if message == duties::BUDGET_SET_BY_SOMEONE_ELSE),
		"{by_person:?}"
	);
	assert_eq!(paused.unwrap().halt, Some(Halt::Paused));
	assert!(alice.duties.contains_key(&duty.id));
	// A Budget Alice set herself still stops an Agent, but not Alice.
	alice.budgets.insert(duty.id, vec!["alice".into()]);
	assert!(delete_by_agent(&mut alice, duty.id).await.is_err());
	delete(&mut alice, duty.id).await.unwrap();
	assert!(!alice.duties.contains_key(&duty.id));
}

/// The delete confirmation lists only the Duties the person could open (#1377).
#[rstest]
#[tokio::test]
async fn duties_of_a_scratch_space_are_only_those_the_person_sees() {
	// Arrange
	let (mine, theirs, space) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let mut alice = alice_in(mine);
	let mut named = definition();
	named.scratch_space_id = Some(space);
	let own = register(&mut alice, mine, named.clone(), Origin::Person)
		.await
		.unwrap();
	let mut bob = alice_in(theirs).acting_as("bob");
	let hidden = register(&mut bob, theirs, named, Origin::Person)
		.await
		.unwrap();
	let elsewhere = register(&mut alice, mine, definition(), Origin::Person)
		.await
		.unwrap();
	alice.duties.insert(hidden.id, hidden.clone());
	alice.duties.insert(elsewhere.id, elsewhere);
	// Act
	let listed = list(&mut alice, Listing::ScratchSpace(space))
		.await
		.unwrap();
	// Assert
	let ids: Vec<Uuid> = listed.iter().map(|duty| duty.id).collect();
	assert_eq!(ids, vec![own.id]);
}

#[tokio::test]
async fn a_duty_registered_in_a_node_owns_its_thread_and_keeps_the_rules() {
	let mut alice = alice_in(Uuid::new_v4());
	let node = |name: &str| NodeName::parse(name).unwrap();
	// Act
	let duty = register_in(&mut alice, &node("calm-river-abcd1234"), definition())
		.await
		.unwrap();
	let closed = register_in(&mut alice, &node("warm-stone-ijkl9012"), definition()).await;
	alice.tier = Some(1);
	let over = register_in(&mut alice, &node("calm-river-abcd1234"), definition()).await;
	// Assert
	assert_eq!(duty.origin_thread_id, Some(duty.thread_id));
	assert!(alice.threads.contains(&duty.thread_id));
	assert!(matches!(closed, Err(Error::ForbiddenBecause(_))));
	assert!(over.is_err());
	assert_eq!(alice.duties.len(), 1);
}
