use super::*;
use crate::tenancy::TenancyScope;
use crate::{
	authorization::Snapshot, generation::test_support,
	ports::generation::lifecycle::GenerationControlScope,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::policy::{PolicyBundle, Subject, SubjectKind};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rstest::rstest;
use serde_json::Value;
use std::{
	collections::BTreeSet,
	sync::{Arc, Mutex},
	time::Duration,
};

struct State {
	job: Request,
	authority: Snapshot,
	now: DateTime<Utc>,
	after_replay: Option<DateTime<Utc>>,
	replay: bool,
	visible: bool,
	/// The Task's Read dependencies, checked under the shared lease.
	shared_visible: bool,
	/// A Node that did not answer the shared check.
	silent: Option<String>,
	allowed: bool,
	catalog: bool,
	retirement: Option<i64>,
	failure: Option<&'static str>,
	pause: Option<&'static str>,
	calls: Vec<String>,
	effects: Vec<String>,
	active: usize,
	commits: usize,
	rollbacks: usize,
	notifications: usize,
}
struct Repository {
	principal: Principal,
	state: Arc<Mutex<State>>,
}
impl Repository {
	fn new(subject: bool) -> Self {
		let job = test_support::request(1);
		let mut bundle: PolicyBundle = serde_json::from_value(json!({"tenant":"tenant"})).unwrap();
		bundle.subjects.insert(
			job.executor_subject("aidash://local"),
			Subject {
				kind: SubjectKind::Agent,
				node: Some(aidash_domain::nodes::NodeName::derived("acme")),
				groups: BTreeSet::new(),
				roles: BTreeSet::new(),
				attributes: json!({}),
				enabled: true,
				delegated_by: Some("alice".into()),
			},
		);
		Self {
			principal: if subject {
				Principal::Subject {
					tenant: "tenant".into(),
					subject: "alice".into(),
				}
			} else {
				Principal::DeploymentAdministrator
			},
			state: Arc::new(Mutex::new(State {
				job,
				authority: Snapshot {
					revision: 7,
					bundle,
				},
				now: DateTime::from_timestamp(999, 0).unwrap(),
				after_replay: None,
				replay: false,
				visible: true,
				shared_visible: true,
				silent: None,
				allowed: true,
				catalog: true,
				retirement: Some(37),
				failure: None,
				pause: None,
				calls: vec![],
				effects: vec![],
				active: 0,
				commits: 0,
				rollbacks: 0,
				notifications: 0,
			})),
		}
	}
	fn calls(&self) -> Vec<String> {
		self.state.lock().unwrap().calls.clone()
	}
}
struct Scope {
	state: Arc<Mutex<State>>,
	effects: Vec<String>,
	job: Option<Request>,
	authority: Option<Snapshot>,
	completed: bool,
}
impl Scope {
	async fn point(&self, operation: &'static str) -> Result<()> {
		let (failure, pause) = {
			let mut state = self.state.lock().unwrap();
			assert_eq!(state.active, 1);
			state.calls.push(operation.into());
			(state.failure, state.pause)
		};
		if failure == Some(operation) {
			return Err(Error::Internal(format!("{operation} failed")));
		}
		if pause == Some(operation) {
			std::future::pending::<()>().await;
		}
		Ok(())
	}
	fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
		let mut state = self.state.lock().unwrap();
		state.calls.push("finish".into());
		state.active -= 1;
		self.completed = true;
		if result.is_ok() && state.failure == Some("commit") {
			state.rollbacks += 1;
			return Err(Error::Internal("commit failed".into()));
		}
		if result.is_ok() {
			state.commits += 1;
			state.effects.append(&mut self.effects);
			if let Some(job) = self.job.take() {
				state.job = job;
			}
			if let Some(authority) = self.authority.take() {
				state.authority = authority;
			}
		} else {
			state.rollbacks += 1;
		}
		result
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		if !self.completed {
			let mut state = self.state.lock().unwrap();
			state.active -= 1;
			state.rollbacks += 1;
			state.calls.push("scope.drop".into());
		}
	}
}
#[async_trait]
impl GenerationControls for Repository {
	fn principal(&self) -> &Principal {
		&self.principal
	}
	async fn visible_shared(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		_id: Uuid,
	) -> Result<bool> {
		let mut state = self.state.lock().unwrap();
		state.calls.push("visible_shared".into());
		match &state.silent {
			Some(node) => Err(Error::NodeUnreachable {
				node: node.clone(),
				after_effect: false,
			}),
			None => Ok(state.shared_visible),
		}
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		scope: &'o TenancyScope,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationControlScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			outside.assert_current_task("GenerationControls::with_scope");
			assert!(scope.tenant_name().is_some());
			let mut control_scope = {
				let mut state = self.state.lock().unwrap();
				state.calls.push("begin".into());
				state.active += 1;
				Scope {
					state: self.state.clone(),
					effects: vec![],
					job: None,
					authority: None,
					completed: false,
				}
			};
			let result = work(&mut control_scope, std::marker::PhantomData).await;
			control_scope.finish(result)
		})
	}
	fn notify(&self) {
		let mut state = self.state.lock().unwrap();
		assert_eq!(state.active, 0);
		state.calls.push("notify".into());
		state.notifications += 1;
	}
}
async fn control(
	repository: &dyn GenerationControls,
	tenant: &str,
	id: Uuid,
	input: &Control,
) -> Result<Request> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::control(outside, repository, tenant, id, input).await,
	))
	.await
}
#[async_trait]
impl GenerationControlScope for Scope {
	async fn visible_row(&mut self, _job: &Request) -> Result<bool> {
		self.point("visible_row").await?;
		Ok(self.state.lock().unwrap().visible)
	}
	async fn decide(&mut self, _job: &Request, action: &str) -> Result<bool> {
		self.point("decide").await?;
		let mut state = self.state.lock().unwrap();
		state.calls.push(action.into());
		Ok(state.allowed)
	}
	async fn decide_catalog(&mut self, _job: &Request) -> Result<bool> {
		let mut state = self.state.lock().unwrap();
		state.calls.push("catalog.approve".into());
		Ok(state.catalog)
	}
}
#[async_trait]
impl GenerationLifecycleScope for Scope {
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	fn now(&self) -> DateTime<Utc> {
		self.state.lock().unwrap().now
	}
	async fn unused(
		&mut self,
		_job: &Request,
	) -> Result<aidash_domain::generation::policy::Allowances> {
		self.point("unused").await?;
		Ok(aidash_domain::generation::policy::Allowances {
			embedding_calls: 13,
		})
	}
	async fn release_policy(
		&mut self,
		_job: &Request,
		unused_calls: &aidash_domain::generation::policy::Allowances,
	) -> Result<()> {
		self.point("release").await?;
		assert_eq!(unused_calls.embedding_calls, 13);
		self.effects.push("quota.release".into());
		Ok(())
	}
	async fn mark_quota_released(&mut self, _job: &Request) -> Result<()> {
		self.point("quota").await?;
		self.effects.push("quota.mark".into());
		Ok(())
	}
	async fn cancel_runs(&mut self, _job: &Request) -> Result<()> {
		self.point("cancel").await?;
		self.effects.push("runs.cancel".into());
		Ok(())
	}
	async fn authority(&mut self, _tenant: &str) -> Result<Snapshot> {
		self.point("authority").await?;
		Ok(self
			.authority
			.clone()
			.unwrap_or_else(|| self.state.lock().unwrap().authority.clone()))
	}
	async fn save_authority(
		&mut self,
		_job: &Request,
		snapshot: &Snapshot,
		actor: &str,
	) -> Result<()> {
		self.point("save_authority").await?;
		self.authority = Some(snapshot.clone());
		self.effects
			.push(format!("authority:{}:{actor}", snapshot.revision));
		Ok(())
	}
	async fn retire_catalog(&mut self, _job: &Request) -> Result<Option<i64>> {
		self.point("retire_catalog").await?;
		Ok(self.state.lock().unwrap().retirement)
	}
	async fn record_retirement(
		&mut self,
		_job: &Request,
		revision: i64,
		actor: &str,
	) -> Result<()> {
		self.point("retirement").await?;
		self.effects.push(format!("retirement:{revision}:{actor}"));
		Ok(())
	}
	async fn update_status(&mut self, job: &Request, status: GenerationStatus) -> Result<Request> {
		self.point("status").await?;
		let mut updated = job.clone();
		updated.status = status;
		updated.quota_released |= self.effects.contains(&"quota.mark".into());
		self.job = Some(updated.clone());
		self.effects.push(format!("status:{status}"));
		Ok(updated)
	}
	async fn history(
		&mut self,
		_job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> Result<()> {
		self.point("history").await?;
		self.effects
			.push(format!("history:{status}:{actor}:{reason}"));
		Ok(())
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		self.point("event").await?;
		assert_eq!(kind, "generation.changed");
		assert_eq!(thread, self.state.lock().unwrap().job.thread_id);
		assert_eq!(data["id"], json!(Uuid::from_u128(1)));
		self.effects.push("event".into());
		Ok(())
	}
	async fn replay(
		&mut self,
		_job: &Request,
		status: GenerationStatus,
		actor: &str,
		input: &Control,
	) -> Result<bool> {
		self.point("replay").await?;
		let mut state = self.state.lock().unwrap();
		state
			.calls
			.push(format!("replay:{status}:{actor}:{}", input.reason));
		if let Some(now) = state.after_replay {
			state.now = now;
		}
		Ok(state.replay)
	}
	async fn load(&mut self, _tenant: &str, _id: Uuid) -> Result<Request> {
		self.point("load").await?;
		Ok(self
			.job
			.clone()
			.unwrap_or_else(|| self.state.lock().unwrap().job.clone()))
	}
}
fn stop() -> Control {
	Control {
		action: Action::Stop,
		reason: "Deployment Administrator request".into(),
	}
}

#[rstest]
#[case::approve(Action::Approve, "PENDING_APPROVAL", "QUEUED", "generation.approve")]
#[case::deny(Action::Deny, "PENDING_APPROVAL", "DENIED", "generation.approve")]
#[case::stop(Action::Stop, "ACTIVE", "STOPPED", "generation.stop")]
#[case::delete(Action::Delete, "COMPLETED", "DELETED", "generation.delete")]
#[tokio::test]
async fn authorized_control_preserves_transition_and_action_mapping(
	#[case] action: Action,
	#[case] previous: &str,
	#[case] expected: &str,
	#[case] permission: &str,
) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().job.status = GenerationStatus::parse(previous).unwrap();
	let job = control(
		&repo,
		"tenant",
		Uuid::from_u128(1),
		&Control {
			action,
			reason: "decision".into(),
		},
	)
	.await
	.unwrap();
	assert_eq!(job.status.as_str(), expected);
	assert!(repo.calls().contains(&permission.into()));
	let calls = repo.calls();
	assert_eq!(&calls[calls.len() - 2..], ["finish", "notify"]);
	let state = repo.state.lock().unwrap();
	assert_eq!(
		(
			state.active,
			state.commits,
			state.rollbacks,
			state.notifications
		),
		(0, 1, 0, 1)
	);
	assert!(
		state
			.effects
			.contains(&format!("history:{expected}:alice:decision"))
	);
}
#[rstest]
#[case::approve(Action::Approve, Err(()))]
#[case::deny(Action::Deny, Ok("DENIED"))]
#[tokio::test]
async fn only_approval_needs_catalog_approve_on_the_published_version(
	#[case] action: Action,
	#[case] expected: std::result::Result<&str, ()>,
) {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.job.status = GenerationStatus::PendingApproval;
		state.catalog = false;
	}
	let result = control(
		&repo,
		"tenant",
		Uuid::from_u128(1),
		&Control {
			action,
			reason: "decision".into(),
		},
	)
	.await;
	match expected {
		Ok(status) => assert_eq!(result.unwrap().status.as_str(), status),
		Err(()) => {
			assert!(
				matches!(
					result,
					Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
				),
				"{result:?}"
			);
			let state = repo.state.lock().unwrap();
			assert!(state.calls.contains(&"catalog.approve".into()));
			assert!(!state.calls.contains(&"replay".into()));
			assert!(state.effects.is_empty());
			assert_eq!(state.notifications, 0);
		}
	}
}
#[rstest]
#[case::approve(Action::Approve)]
#[case::deny(Action::Deny)]
#[case::stop(Action::Stop)]
#[tokio::test]
async fn a_deployment_administrator_cannot_control_a_generation_request(#[case] action: Action) {
	let repo = Repository::new(false);
	repo.state.lock().unwrap().job.status = GenerationStatus::PendingApproval;
	let result = control(
		&repo,
		"tenant",
		Uuid::from_u128(1),
		&Control {
			action,
			reason: "decision".into(),
		},
	)
	.await;
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
		),
		"{result:?}"
	);
	assert!(repo.calls().is_empty());
	assert!(repo.state.lock().unwrap().effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn cross_tenant_subject_cannot_load_or_mutate_a_request() {
	let repo = Repository::new(true);
	assert!(matches!(
		control(&repo, "other", Uuid::from_u128(1), &stop()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(repo.calls().is_empty());
}
#[rstest]
#[case::visibility(false, true)]
#[case::control(true, false)]
#[tokio::test]
async fn current_subject_denial_precedes_saved_replay_and_every_mutation(
	#[case] visible: bool,
	#[case] allowed: bool,
) {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.visible = visible;
		state.allowed = allowed;
		state.replay = true;
	}
	assert!(matches!(
		control(&repo, "tenant", Uuid::from_u128(1), &stop()).await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = repo.state.lock().unwrap();
	assert!(!state.calls.contains(&"replay".into()));
	assert!(state.effects.is_empty());
	assert_eq!(state.notifications, 0);
}
#[rstest]
#[case::approve(Action::Approve, "ACTIVE")]
#[case::deny(Action::Deny, "QUEUED")]
#[case::stop(Action::Stop, "COMPLETED")]
#[case::delete(Action::Delete, "ACTIVE")]
#[tokio::test]
async fn invalid_transition_keeps_conflict_category_without_effects(
	#[case] action: Action,
	#[case] previous: &str,
) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().job.status = GenerationStatus::parse(previous).unwrap();
	assert!(
		matches!(control(&repo,"tenant",Uuid::from_u128(1),&Control {action,reason:"decision".into()}).await,Err(Error::Conflict(message)) if message=="invalid generation state transition")
	);
	assert!(repo.state.lock().unwrap().effects.is_empty());
	assert!(!repo.calls().contains(&"status".into()));
}
#[rstest]
#[tokio::test]
async fn expiry_is_checked_after_replay_lookup_against_the_current_clock() {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.job.status = GenerationStatus::PendingApproval;
		state.after_replay = Some(DateTime::from_timestamp(1000, 0).unwrap());
	}
	assert!(
		matches!(control(&repo,"tenant",Uuid::from_u128(1),&Control {action:Action::Approve,reason:"decision".into()}).await,Err(Error::Conflict(message)) if message=="generation request expired")
	);
	assert!(repo.state.lock().unwrap().effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn exact_saved_replay_reloads_without_second_retirement_history_or_event() {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.job.status = GenerationStatus::Stopped;
		state.job.quota_released = true;
		state.replay = true;
	}
	assert_eq!(
		control(&repo, "tenant", Uuid::from_u128(1), &stop())
			.await
			.unwrap()
			.status
			.as_str(),
		"STOPPED"
	);
	let state = repo.state.lock().unwrap();
	assert!(state.effects.is_empty());
	assert_eq!(
		state.calls.iter().filter(|c| c.as_str() == "load").count(),
		2
	);
	assert_eq!(state.notifications, 1);
}
#[rstest]
#[tokio::test]
async fn same_status_without_exact_replay_keeps_its_distinct_conflict() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().job.status = GenerationStatus::Stopped;
	assert!(
		matches!(control(&repo,"tenant",Uuid::from_u128(1),&stop()).await,Err(Error::Conflict(message)) if message=="generation decision already recorded")
	);
	assert!(repo.state.lock().unwrap().effects.is_empty());
}
#[rstest]
#[case("save_authority")]
#[case("retirement")]
#[case("status")]
#[case("history")]
#[case("event")]
#[case("commit")]
#[tokio::test]
async fn later_failure_rolls_back_quota_authority_retirement_history_and_outbox(
	#[case] failure: &'static str,
) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().failure = Some(failure);
	assert!(
		matches!(control(&repo,"tenant",Uuid::from_u128(1),&stop()).await,Err(Error::Internal(message)) if message==format!("{failure} failed"))
	);
	let state = repo.state.lock().unwrap();
	assert!(state.effects.is_empty());
	assert_eq!(state.job.status.as_str(), "ACTIVE");
	assert!(!state.job.quota_released);
	assert_eq!(state.authority.revision, 7);
	assert_eq!(
		(
			state.active,
			state.commits,
			state.rollbacks,
			state.notifications
		),
		(0, 0, 1, 0)
	);
}
#[rstest]
#[case("history")]
#[case("event")]
#[tokio::test]
async fn cancellation_discards_all_staged_lifecycle_effects(#[case] pause: &'static str) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().pause = Some(pause);
	assert!(
		tokio::time::timeout(
			Duration::from_millis(10),
			control(&repo, "tenant", Uuid::from_u128(1), &stop())
		)
		.await
		.is_err()
	);
	let state = repo.state.lock().unwrap();
	assert!(state.effects.is_empty());
	assert_eq!(state.job.status.as_str(), "ACTIVE");
	assert_eq!(state.authority.revision, 7);
	assert_eq!(
		(
			state.active,
			state.commits,
			state.rollbacks,
			state.notifications
		),
		(0, 0, 1, 0)
	);
}
#[rstest]
#[tokio::test]
async fn foreign_retirement_keeps_the_exact_catalog_proof_without_a_local_thread_event() {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.job.home_node = "aidash://home".into();
		state.job.foreign_intent = Some(serde_json::json!({}));
	}
	let job = control(&repo, "tenant", Uuid::from_u128(1), &stop())
		.await
		.unwrap();
	assert!(job.quota_released);
	let state = repo.state.lock().unwrap();
	assert!(state.effects.contains(&"retirement:37:alice".into()));
	assert!(!state.effects.contains(&"event".into()));
	let subject = job.executor_subject("aidash://local");
	assert!(!state.authority.bundle.subjects[&subject].enabled);
}

#[rstest]
#[tokio::test]
async fn already_retired_request_does_not_release_or_retire_a_second_time() {
	let repo = Repository::new(true);
	{
		let mut state = repo.state.lock().unwrap();
		state.job.status = GenerationStatus::Completed;
		state.job.quota_released = true;
		state.retirement = None;
		for subject in state.authority.bundle.subjects.values_mut() {
			subject.enabled = false;
		}
	}
	control(
		&repo,
		"tenant",
		Uuid::from_u128(1),
		&Control {
			action: Action::Delete,
			reason: "cleanup".into(),
		},
	)
	.await
	.unwrap();
	assert_eq!(
		repo.state.lock().unwrap().effects,
		vec![
			"runs.cancel",
			"status:DELETED",
			"history:DELETED:alice:cleanup",
			"event"
		]
	);
	assert!(!repo.calls().contains(&"unused".into()));
	assert!(!repo.calls().contains(&"save_authority".into()));
}
#[rstest]
#[tokio::test]
async fn exhausted_authority_revision_cannot_commit_prior_quota_changes() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().authority.revision = i64::MAX;
	assert!(
		matches!(control(&repo,"tenant",Uuid::from_u128(1),&stop()).await,Err(Error::Invalid(message)) if message=="authorization revision exhausted")
	);
	let state = repo.state.lock().unwrap();
	assert!(state.effects.is_empty());
	assert!(!state.calls.contains(&"retire_catalog".into()));
	assert_eq!(state.notifications, 0);
}

#[rstest]
#[case::empty(String::new(), true)]
#[case::whitespace(" \n".into(), true)]
#[case::oversized("a".repeat(4097), false)]
#[tokio::test]
async fn control_reason_validation_precedes_replay_lookup_and_protected_effects(
	#[case] reason: String,
	#[case] domain_error: bool,
) {
	let repo = Repository::new(true);
	let result = control(
		&repo,
		"tenant",
		Uuid::from_u128(1),
		&Control {
			action: Action::Stop,
			reason,
		},
	)
	.await;
	if domain_error {
		assert!(matches!(
			result,
			Err(Error::Domain(aidash_domain::Error::Invalid(_)))
		));
	} else {
		assert!(
			matches!(result,Err(Error::Invalid(message)) if message=="control reason exceeds 4096 bytes")
		);
	}
	let state = repo.state.lock().unwrap();
	assert!(!state.calls.contains(&"replay".into()));
	assert!(state.effects.is_empty());
	assert_eq!(state.notifications, 0);
}

#[rstest]
#[tokio::test]
async fn the_read_dependencies_are_checked_under_a_shared_lease_before_the_exclusive_scope() {
	let repo = Repository::new(true);
	control(&repo, "tenant", Uuid::from_u128(1), &stop())
		.await
		.unwrap();
	let calls = repo.calls();
	let at = |name: &str| calls.iter().position(|call| call == name).unwrap();
	assert!(at("visible_shared") < at("begin") && at("begin") < at("visible_row"));
}
#[rstest]
#[tokio::test]
async fn a_refusal_under_the_shared_lease_is_forbidden_and_never_takes_the_exclusive_lock() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().shared_visible = false;
	assert!(matches!(
		control(&repo, "tenant", Uuid::from_u128(1), &stop()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(repo.calls(), ["visible_shared"]);
}
#[rstest]
#[tokio::test]
async fn a_node_that_did_not_answer_is_named_and_never_takes_the_exclusive_lock() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().silent = Some("aidash://other/sibling".into());
	assert!(matches!(
		control(&repo, "tenant", Uuid::from_u128(1), &stop()).await,
		Err(Error::NodeUnreachable { node, after_effect: false }) if node == "aidash://other/sibling"
	));
	assert_eq!(repo.calls(), ["visible_shared"]);
}
