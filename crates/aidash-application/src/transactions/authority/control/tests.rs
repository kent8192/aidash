use super::*;
use crate::ports::transactions::authority::{AuthorityRepository, ControlScope, SubmissionScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunMetadata, Task,
	policy::Resource,
	transactions::{Isolation, Mutation, Participant, authority::SourceAdmission},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use rstest::{fixture, rstest};
use serde_json::Value;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[fixture]
fn origin() -> Origin {
	Origin {
		credential_id: Uuid::from_u128(4),
		tenant: "tenant".into(),
		subject: "owner".into(),
	}
}

#[fixture]
fn manifest() -> Manifest {
	Manifest {
		id: Uuid::from_u128(1),
		coordinator: "aidash://home/airy-hawk-2lu4as22".into(),
		isolation: Isolation::Serializable,
		deadline: "2030-01-01T00:00:00Z".parse().unwrap(),
		participants: [
			"aidash://home/airy-hawk-2lu4as22",
			"aidash://peer/airy-hawk-2lu4as22",
		]
		.into_iter()
		.map(|node| Participant {
			node_id: node.into(),
			mutations: vec![Mutation::ThreadTitle {
				thread_id: Uuid::from_u128(3),
				expected_revision: 0,
				title: "Title".into(),
			}],
		})
		.collect(),
	}
}

const SEED: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";
/// What the repository derives for any manifest.
const DERIVED: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const PEER: &str = "aidash://peer/airy-hawk-2lu4as22";

fn status(manifest: &Manifest) -> Status {
	sealed(manifest, SEED)
}

fn sealed(manifest: &Manifest, seed: &str) -> Status {
	Status {
		id: manifest.id,
		digest: manifest.sealed_digest(seed).unwrap(),
		manifest: json!(manifest),
		seed: seed.into(),
		decision: None,
		visible: false,
		complete: false,
		last_error: None,
		created_at: "2030-01-01T00:00:00Z".parse().unwrap(),
	}
}

fn principal(origin: &Origin) -> ExecutionPrincipal {
	ExecutionPrincipal {
		tenant: origin.tenant.clone(),
		subject: origin.subject.clone(),
		credential_id: origin.credential_id,
	}
}

struct State {
	log: Vec<String>,
	origin: Option<Origin>,
	binding: Option<Binding>,
	status: Option<Status>,
	denial: Option<String>,
	failure: Option<String>,
	pending: bool,
	proof: Option<Preflight>,
	local: Option<Origin>,
	subjects: Vec<String>,
	source_credentials: Vec<Uuid>,
	attempts: Vec<(Uuid, String)>,
	pause_remote: bool,
	/// The Tenant of each Node of this Deployment.
	tenants: Vec<(String, String)>,
	/// The seed a concurrent submission already sealed the manifest with.
	sealed: Option<String>,
	/// The seed each submission stored.
	seeds: Vec<String>,
	/// Each remote preflight sent.
	preflights: Vec<(String, Preflight)>,
}

#[derive(Clone)]
struct Repository {
	node: String,
	state: Arc<Mutex<State>>,
	concurrent: Arc<AtomicUsize>,
	peak: Arc<AtomicUsize>,
	started: Arc<Notify>,
	release: Arc<Notify>,
}

impl Repository {
	fn new(origin: Origin) -> Self {
		Self {
			node: "aidash://home/airy-hawk-2lu4as22".into(),
			state: Arc::new(Mutex::new(State {
				log: vec![],
				origin: Some(origin),
				binding: None,
				status: None,
				denial: None,
				failure: None,
				pending: true,
				proof: None,
				local: None,
				subjects: vec!["owner".into()],
				source_credentials: vec![],
				attempts: vec![],
				pause_remote: false,
				tenants: vec![("aidash://home/airy-hawk-2lu4as22".into(), "tenant".into())],
				sealed: None,
				seeds: vec![],
				preflights: vec![],
			})),
			concurrent: Arc::new(AtomicUsize::new(0)),
			peak: Arc::new(AtomicUsize::new(0)),
			started: Arc::new(Notify::new()),
			release: Arc::new(Notify::new()),
		}
	}
	fn event(&self, event: impl Into<String>) -> Result<()> {
		let event = event.into();
		let mut state = self.state.lock().unwrap();
		state.log.push(event.clone());
		if state.denial.as_ref() == Some(&event) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if state.failure.as_ref() == Some(&event) {
			return Err(Error::Internal(event));
		}
		Ok(())
	}
	fn log(&self) -> Vec<String> {
		self.state.lock().unwrap().log.clone()
	}
	fn control(&self, origin: &Origin) -> Control {
		Control {
			repository: self.clone(),
			identity: principal(origin),
			subjects: self.state.lock().unwrap().subjects.clone(),
			binding: None,
			attempt: None,
			status: None,
			abort: false,
			entered_submission: false,
			finished: false,
		}
	}
}

struct Control {
	repository: Repository,
	identity: ExecutionPrincipal,
	subjects: Vec<String>,
	binding: Option<Binding>,
	attempt: Option<(Uuid, String)>,
	status: Option<Status>,
	abort: bool,
	entered_submission: bool,
	finished: bool,
}
impl Drop for Control {
	fn drop(&mut self) {
		if !self.finished {
			self.repository.state.lock().unwrap().log.push(
				if self.entered_submission {
					"drop:submission"
				} else {
					"drop:control"
				}
				.into(),
			);
		}
	}
}
impl Control {
	fn settle(mut self, result: Result<()>) -> Result<()> {
		self.finished = true;
		if self.entered_submission {
			self.repository.event(if result.is_ok() {
				"commit:submission"
			} else {
				"rollback:submission"
			})?;
			if result.is_ok() {
				let mut state = self.repository.state.lock().unwrap();
				if let Some(status) = self.status.take() {
					state.status = Some(status);
				}
				if let Some(binding) = self.binding.take() {
					state.binding = Some(binding);
				}
				if self.abort {
					state.status.as_mut().unwrap().decision = Some("ABORT".into());
				}
			}
			return result;
		}
		self.repository.event(if result.is_ok() {
			"commit:control"
		} else if matches!(&result, Err(Error::ForbiddenBecause(_))) {
			"rollback:denied"
		} else {
			"rollback:control"
		})?;
		if result.is_ok() {
			let mut state = self.repository.state.lock().unwrap();
			if let Some(binding) = self.binding.take() {
				state.binding = Some(binding);
			}
			if let Some(attempt) = self.attempt.take() {
				state.attempts.push(attempt);
			}
		}
		result
	}
}

#[async_trait]
impl TransactionAuthorityScope for Control {
	async fn hold_targets(
		&mut self,
		_: &str,
		_: &[aidash_domain::transactions::authority::Target],
		_: bool,
	) -> Result<()> {
		Ok(())
	}

	fn identity(&self) -> ExecutionPrincipal {
		self.identity.clone()
	}
	fn source_node(&self) -> Option<&str> {
		None
	}
	fn subjects(&self) -> &[String] {
		&self.subjects
	}
	fn set_subjects(&mut self, subjects: Vec<String>) {
		self.subjects = subjects;
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		Resource {
			tenant: self.identity.tenant.clone(),
			kind: kind.into(),
			id: id.to_string(),
			attributes,
		}
	}
	fn qualified_resource(&self, kind: &str, node: &str, id: Uuid) -> Resource {
		Resource {
			tenant: self.identity.tenant.clone(),
			kind: kind.into(),
			id: format!("{node}:{id}"),
			attributes: json!({"node_id":node}),
		}
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.repository
			.event(format!("require:{action}:{}", resource.kind))
	}
	async fn inherit_task(&mut self, _: Uuid) -> Result<()> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn inherit_local_run(&mut self, _: &RunMetadata) -> Result<()> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn source_admission(
		&mut self,
		_: &RunMetadata,
		_: &str,
	) -> Result<Option<SourceAdmission>> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn run(&mut self, _: Uuid) -> Result<RunMetadata> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		Ok(self.resource("thread", id, json!({})))
	}
	async fn task(&mut self, _: Uuid) -> Result<Task> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn task_resource(&mut self, _: &Task) -> Result<Resource> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
}

#[async_trait]
impl ControlScope for Control {
	fn authority(&mut self) -> &mut dyn TransactionAuthorityScope {
		self
	}
	fn audit(&mut self, enabled: bool) {
		self.repository
			.state
			.lock()
			.unwrap()
			.log
			.push(format!("audit:{enabled}"));
	}
	async fn gate(&mut self) -> Result<()> {
		self.repository.event("gate")
	}
	async fn status(&mut self, _: Uuid) -> Result<Status> {
		self.repository.event("status")?;
		self.repository
			.state
			.lock()
			.unwrap()
			.status
			.clone()
			.ok_or_else(|| Error::NotFound("transaction".into()))
	}
	async fn match_origin(&mut self, _: Uuid, origin: &Origin) -> Result<()> {
		self.repository.event("match-origin")?;
		if self.repository.state.lock().unwrap().origin.as_ref() != Some(origin) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(())
	}
	async fn bind(&mut self, _: Uuid, binding: &Binding) -> Result<()> {
		self.repository.event("bind:control")?;
		if self
			.repository
			.state
			.lock()
			.unwrap()
			.binding
			.as_ref()
			.is_some_and(|stored| stored != binding)
		{
			return Err(Error::Conflict(
				"transaction authority binding is immutable".into(),
			));
		}
		self.binding = Some(binding.clone());
		Ok(())
	}
	async fn trusted(&mut self, _: &str) -> Result<()> {
		self.repository.event("trusted")
	}
	async fn insert_attempt(&mut self, id: Uuid, node: &str) -> Result<()> {
		self.repository.event("insert-attempt")?;
		self.attempt = Some((id, node.into()));
		Ok(())
	}
	async fn pending_attempt(&mut self, _: Uuid, _: &str) -> Result<bool> {
		self.repository.event("pending-attempt")?;
		Ok(self.repository.state.lock().unwrap().pending)
	}
	async fn hold(&mut self, _: Uuid) -> Result<()> {
		self.repository.event("hold")
	}
	fn submission(&mut self) -> Result<&mut dyn SubmissionScope> {
		self.repository.event("transfer")?;
		self.entered_submission = true;
		Ok(self)
	}
}

#[async_trait]
impl SubmissionScope for Control {
	async fn submit(&mut self, manifest: &Manifest, seed: &str, _: &Origin) -> Result<Status> {
		self.repository.event("submit")?;
		let seed = {
			let mut state = self.repository.state.lock().unwrap();
			state.seeds.push(seed.into());
			state.sealed.clone().unwrap_or_else(|| seed.into())
		};
		let stored = sealed(manifest, &seed);
		self.status = Some(stored.clone());
		Ok(stored)
	}
	async fn bind(&mut self, _: Uuid, binding: &Binding) -> Result<()> {
		self.repository.event("bind:submission")?;
		self.binding = Some(binding.clone());
		Ok(())
	}
	async fn transition(
		&mut self,
		_: Uuid,
		change: CoordinatorTransition,
		detail: &str,
	) -> Result<()> {
		self.repository.event("abort")?;
		assert!(matches!(
			change,
			CoordinatorTransition::Decide(CoordinatorDecision::Abort)
		));
		assert_eq!(detail, "subject requested abort");
		self.abort = self
			.repository
			.state
			.lock()
			.unwrap()
			.status
			.as_ref()
			.unwrap()
			.decision
			.is_none();
		Ok(())
	}
	async fn status(&mut self, _: Uuid) -> Result<Status> {
		self.repository.event("status:submission")?;
		let mut status = self
			.repository
			.state
			.lock()
			.unwrap()
			.status
			.clone()
			.unwrap();
		if self.abort {
			status.decision = Some("ABORT".into());
		}
		Ok(status)
	}
}

struct RemoteLease(Arc<AtomicUsize>);
impl Drop for RemoteLease {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::SeqCst);
	}
}

#[async_trait]
impl AuthorityRepository for Repository {
	fn node_id(&self) -> &str {
		&self.node
	}
	fn receiver(&self) -> Option<&str> {
		Some(&self.node)
	}
	async fn node_tenant(&self, node: &str) -> Result<Option<String>> {
		Ok(self
			.state
			.lock()
			.unwrap()
			.tenants
			.iter()
			.find(|(address, _)| address == node)
			.map(|(_, tenant)| tenant.clone()))
	}
	fn validate(&self, manifest: &Manifest) -> Result<()> {
		manifest.validate::<Error>()
	}
	fn seed(&self, _: &Manifest) -> Result<String> {
		Ok(DERIVED.into())
	}
	async fn origin(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Option<Origin>> {
		Ok(self.state.lock().unwrap().origin.clone())
	}
	async fn binding(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Option<Binding>> {
		Ok(self.state.lock().unwrap().binding.clone())
	}
	async fn with_source(
		&self,
		origin: &Origin,
		_: SourcePurpose,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()> {
		self.event("source")?;
		self.state
			.lock()
			.unwrap()
			.source_credentials
			.push(origin.credential_id);
		let mut scope = self.control(origin);
		let result = work(&mut scope).await;
		scope.settle(result)
	}
	async fn with_mapped(
		&self,
		input: &Preflight,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()> {
		self.event("mapped")?;
		let origin = self
			.state
			.lock()
			.unwrap()
			.local
			.clone()
			.unwrap_or_else(|| input.origin.clone());
		let mut scope = self.control(&origin);
		let result = work(&mut scope).await;
		scope.settle(result)
	}
	async fn remote_preflight(&self, node: &str, input: &Preflight) -> Result<()> {
		self.event(format!("preflight:{node}"))?;
		self.state
			.lock()
			.unwrap()
			.preflights
			.push((node.into(), input.clone()));
		let current = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
		let _lease = RemoteLease(self.concurrent.clone());
		self.peak.fetch_max(current, Ordering::SeqCst);
		self.started.notify_one();
		let pause = self.state.lock().unwrap().pause_remote;
		if pause {
			self.release.notified().await;
		} else {
			tokio::task::yield_now().await;
		}
		Ok(())
	}
	async fn remote_access(&self, node: &str, _: &Preflight) -> Result<()> {
		self.event(format!("access:{node}"))
	}
	async fn remote_ticket(&self, _: &str, _: Uuid) -> Result<Preflight> {
		self.event("remote-ticket")?;
		let state = self.state.lock().unwrap();
		Ok(state
			.proof
			.clone()
			.unwrap_or_else(|| state.binding.as_ref().unwrap().request.clone()))
	}
	async fn fault(&self, _: Uuid, point: &str) -> Result<()> {
		self.event(point)
	}
	fn wake(&self) {
		self.state.lock().unwrap().log.push("wake".into());
	}
}

#[rstest]
#[tokio::test]
async fn submission_holds_admission_until_remote_preflight_then_commits_before_waking(
	origin: Origin,
	manifest: Manifest,
) {
	// Arrange: admission starts without a coordinator record.
	let repository = Repository::new(origin.clone());
	// Act.
	let result = submit(Arc::new(repository.clone()), &principal(&origin), &manifest)
		.await
		.unwrap();
	// Assert: no durable record or binding precedes successful remote admission.
	assert_eq!(result, sealed(&manifest, &result.seed));
	let state = repository.state.lock().unwrap();
	assert_eq!(state.status.as_ref(), Some(&result));
	assert_eq!(state.binding.as_ref().unwrap().subjects, vec!["owner"]);
	let calls: Vec<&str> = state
		.log
		.iter()
		.filter(|call| !call.starts_with("require:"))
		.map(String::as_str)
		.collect();
	assert_eq!(
		calls,
		[
			"source",
			"status",
			"gate",
			"transfer",
			"submit",
			"bind:submission",
			"preflight:aidash://peer/airy-hawk-2lu4as22",
			"coordinator.submit.before",
			"commit:submission",
			"coordinator.submit.after",
			"wake"
		]
	);
}

#[rstest]
#[case("require:transaction.submit:thread", true, "rollback:denied")]
#[case(
	"preflight:aidash://peer/airy-hawk-2lu4as22",
	false,
	"rollback:submission"
)]
#[case("commit:submission", false, "commit:submission")]
#[tokio::test]
async fn failed_submission_keeps_no_record_and_never_wakes(
	origin: Origin,
	manifest: Manifest,
	#[case] fault: &str,
	#[case] denial: bool,
	#[case] finish: &str,
) {
	let repository = Repository::new(origin.clone());
	{
		let mut state = repository.state.lock().unwrap();
		if denial {
			state.denial = Some(fault.into());
		} else {
			state.failure = Some(fault.into());
		}
	}
	let result = submit(Arc::new(repository.clone()), &principal(&origin), &manifest).await;
	assert!(result.is_err());
	let state = repository.state.lock().unwrap();
	assert_eq!(state.status, None);
	assert_eq!(state.binding, None);
	assert_eq!(state.log.last().map(String::as_str), Some(finish));
	assert!(
		!state
			.log
			.iter()
			.any(|call| call == "wake" || call == "coordinator.submit.after")
	);
}

#[rstest]
#[tokio::test]
async fn replay_rechecks_current_permissions_and_never_sends_another_preflight(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	let existing = status(&manifest);
	repository.state.lock().unwrap().status = Some(existing.clone());
	assert_eq!(
		submit(Arc::new(repository.clone()), &principal(&origin), &manifest)
			.await
			.unwrap(),
		existing
	);
	assert!(
		!repository
			.log()
			.iter()
			.any(|call| call == "transfer" || call.starts_with("preflight:") || call == "wake")
	);
	{
		let mut state = repository.state.lock().unwrap();
		state.log.clear();
		state.denial = Some("require:transaction.submit:thread".into());
	}
	assert!(matches!(
		submit(Arc::new(repository.clone()), &principal(&origin), &manifest).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert!(!repository.log().iter().any(|call| call == "status"));
	assert_eq!(
		repository.log().last().map(String::as_str),
		Some("rollback:denied")
	);
}

#[rstest]
#[tokio::test]
async fn preflight_reservation_is_immutable_and_denials_do_not_replace_it(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	let input = sealed_request(&manifest, SEED, &origin, &repository.node).unwrap();
	preflight(Arc::new(repository.clone()), &manifest.coordinator, &input)
		.await
		.unwrap();
	let reserved = repository.state.lock().unwrap().binding.clone().unwrap();
	repository
		.state
		.lock()
		.unwrap()
		.subjects
		.push("new-agent".into());
	assert!(matches!(
		preflight(Arc::new(repository.clone()), &manifest.coordinator, &input).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(
		repository.state.lock().unwrap().binding.as_ref(),
		Some(&reserved)
	);
	repository.state.lock().unwrap().log.clear();
	assert!(matches!(
		preflight(Arc::new(repository.clone()), "aidash://untrusted", &input).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(repository.log(), Vec::<String>::new());
}

#[rstest]
#[case(Some("ABORT"), true, false)]
#[case(None, false, true)]
#[tokio::test]
async fn ticket_requires_an_undecided_record_and_a_pending_attempt(
	origin: Origin,
	manifest: Manifest,
	#[case] decision: Option<&str>,
	#[case] pending: bool,
	#[case] queries_attempt: bool,
) {
	let repository = Repository::new(origin);
	let mut stored = status(&manifest);
	stored.decision = decision.map(str::to_owned);
	{
		let mut state = repository.state.lock().unwrap();
		state.status = Some(stored);
		state.pending = pending;
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| ticket(
			outside,
			Arc::new(repository.clone()),
			manifest.id,
			"aidash://peer/airy-hawk-2lu4as22"
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let calls = repository.log();
	assert_eq!(
		calls.iter().any(|call| call == "pending-attempt"),
		queries_attempt
	);
	assert!(!calls.iter().any(|call| call.starts_with("require:")));
	assert_eq!(calls.last().map(String::as_str), Some("rollback:denied"));
}

#[rstest]
#[case("authority.issue.before", false, "rollback:control")]
#[case("authority.issue.after", true, "authority.issue.after")]
#[tokio::test]
async fn issue_faults_preserve_only_committed_attempts(
	origin: Origin,
	manifest: Manifest,
	#[case] fault: &str,
	#[case] durable: bool,
	#[case] last: &str,
) {
	let repository = Repository::new(origin);
	repository.state.lock().unwrap().failure = Some(fault.into());
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| issue(
			outside,
			Arc::new(repository.clone()),
			&status(&manifest),
			PEER
		)
		.await)
		.await,
		Err(Error::Internal(_))
	));
	let state = repository.state.lock().unwrap();
	assert_eq!(
		state.attempts,
		if durable {
			vec![(manifest.id, "aidash://peer/airy-hawk-2lu4as22".into())]
		} else {
			vec![]
		}
	);
	assert_eq!(state.log.last().map(String::as_str), Some(last));
}

#[rstest]
#[tokio::test]
async fn deployment_administrator_recovery_does_not_invent_subject_authority(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin);
	repository.state.lock().unwrap().origin = None;
	crate::OutsideTx::test_root(async |outside| {
		issue(
			outside,
			Arc::new(repository.clone()),
			&status(&manifest),
			PEER,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repository.log(), Vec::<String>::new());
	let share = manifest.share(SEED, &manifest.coordinator).unwrap();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| prepare_admission(
			outside,
			&repository,
			&manifest.coordinator,
			&share
		)
		.await)
		.await
		.unwrap(),
		None
	);
	repository.state.lock().unwrap().origin = Some(Origin {
		credential_id: Uuid::nil(),
		tenant: "tenant".into(),
		subject: "owner".into(),
	});
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| prepare_admission(
			outside,
			&repository,
			&manifest.coordinator,
			&share
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[tokio::test]
async fn immutable_owner_survives_rotation_but_reads_use_the_current_credential(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	let stored = status(&manifest);
	repository.state.lock().unwrap().status = Some(stored.clone());
	let mut identity = principal(&origin);
	identity.credential_id = Uuid::from_u128(99);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| require_owner(
			outside,
			&repository,
			&identity,
			manifest.id
		)
		.await)
		.await
		.unwrap(),
		origin
	);
	crate::OutsideTx::test_root(async |outside| {
		manage(
			outside,
			Arc::new(repository.clone()),
			&identity,
			&stored,
			"transaction.read",
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.log();
	assert_eq!(
		repository.state.lock().unwrap().source_credentials,
		vec![identity.credential_id]
	);
	assert!(calls.iter().any(|call| call == "audit:false"));
	assert!(
		calls
			.iter()
			.any(|call| call == "access:aidash://peer/airy-hawk-2lu4as22")
	);
	assert!(!calls.iter().any(|call| call == "abort"));
	identity.subject = "other".into();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| require_owner(
			outside,
			&repository,
			&identity,
			manifest.id
		)
		.await)
		.await,
		Err(Error::NotFound(_))
	));
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn admission_requires_the_reserved_subject_chain_and_exact_remote_proof(
	origin: Origin,
	manifest: Manifest,
	#[case] changed_chain: bool,
) {
	let mut repository = Repository::new(origin.clone());
	repository.node = "aidash://peer/airy-hawk-2lu4as22".into();
	let bound = Binding {
		request: sealed_request(&manifest, SEED, &origin, &repository.node).unwrap(),
		local: origin.clone(),
		subjects: vec!["owner".into()],
	};
	{
		let mut state = repository.state.lock().unwrap();
		state.binding = Some(bound.clone());
		if changed_chain {
			state.subjects.push("new-agent".into());
		} else {
			let mut proof = bound.request.clone();
			proof.digest = "changed".into();
			state.proof = Some(proof);
		}
	}
	let share = manifest.share(SEED, &repository.node).unwrap();
	let prepared = crate::OutsideTx::test_root(async |outside| {
		prepare_admission(outside, &repository, &manifest.coordinator, &share).await
	})
	.await
	.unwrap()
	.unwrap();
	let mut scope = repository.control(&origin);
	assert!(matches!(
		check_admission(&mut scope, &repository, &prepared, &manifest.coordinator).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(
		repository.log().iter().any(|call| call == "remote-ticket"),
		!changed_chain
	);
	assert_eq!(
		repository.state.lock().unwrap().binding.as_ref(),
		Some(&bound)
	);
}

#[rstest]
#[tokio::test]
async fn read_access_rejects_current_local_identity_changes_before_policy_checks(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	let input = sealed_request(&manifest, SEED, &origin, &repository.node).unwrap();
	{
		let mut state = repository.state.lock().unwrap();
		state.binding = Some(Binding {
			request: input.clone(),
			local: origin.clone(),
			subjects: vec!["owner".into()],
		});
		let mut changed = origin;
		changed.credential_id = Uuid::from_u128(77);
		state.local = Some(changed);
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| read_access(
			outside,
			Arc::new(repository.clone()),
			&manifest.coordinator,
			&input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(
		repository.log(),
		["mapped", "audit:false", "rollback:denied"]
	);
}

#[rstest]
#[tokio::test]
async fn submission_fanout_is_bounded_to_eight_independent_participants(
	origin: Origin,
	mut manifest: Manifest,
) {
	let local = manifest.participants[0].clone();
	manifest.participants = vec![local.clone()];
	for index in 0..15 {
		manifest.participants.push(Participant {
			node_id: format!("aidash://peer{index:02}/airy-hawk-2lu4as22"),
			mutations: local.mutations.clone(),
		});
	}
	let repository = Repository::new(origin.clone());
	submit(Arc::new(repository.clone()), &principal(&origin), &manifest)
		.await
		.unwrap();
	assert_eq!(repository.peak.load(Ordering::SeqCst), 8);
	assert_eq!(repository.concurrent.load(Ordering::SeqCst), 0);
	assert_eq!(
		repository
			.log()
			.iter()
			.filter(|call| call.starts_with("preflight:"))
			.count(),
		15
	);
}

#[rstest]
#[tokio::test]
async fn cancellation_drops_the_uncommitted_submission_and_all_inflight_requests(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	repository.state.lock().unwrap().pause_remote = true;
	let task_repository = repository.clone();
	let task = tokio::spawn(async move {
		submit(Arc::new(task_repository), &principal(&origin), &manifest).await
	});
	repository.started.notified().await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	let state = repository.state.lock().unwrap();
	assert_eq!(state.status, None);
	assert_eq!(state.binding, None);
	assert_eq!(
		state.log.last().map(String::as_str),
		Some("drop:submission")
	);
	assert!(
		!state
			.log
			.iter()
			.any(|call| call.starts_with("commit:") || call == "wake")
	);
	assert_eq!(repository.concurrent.load(Ordering::SeqCst), 0);
}

#[rstest]
#[tokio::test]
async fn live_trust_revocation_blocks_ticket_even_when_an_attempt_remains_pending(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	repository.state.lock().unwrap().status = Some(status(&manifest));
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| ticket(
			outside,
			Arc::new(repository.clone()),
			manifest.id,
			"aidash://peer/airy-hawk-2lu4as22"
		)
		.await)
		.await
		.unwrap(),
		sealed_request(&manifest, SEED, &origin, PEER).unwrap()
	);
	assert_eq!(
		&repository.log()[repository.log().len() - 2..],
		["commit:control", "authority.checked.after"]
	);
	{
		let mut state = repository.state.lock().unwrap();
		state.log.clear();
		state.denial = Some("trusted".into());
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| ticket(
			outside,
			Arc::new(repository.clone()),
			manifest.id,
			"aidash://peer/airy-hawk-2lu4as22"
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(repository.log(), ["source", "trusted", "rollback:denied"]);
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn abort_requires_both_live_subject_permission_and_remote_read_access(
	origin: Origin,
	manifest: Manifest,
	#[case] denied_locally: bool,
) {
	let repository = Repository::new(origin.clone());
	let stored = status(&manifest);
	repository.state.lock().unwrap().status = Some(stored.clone());
	{
		let mut state = repository.state.lock().unwrap();
		if denied_locally {
			state.denial = Some("require:transaction.abort:transaction".into());
		} else {
			state.failure = Some("access:aidash://peer/airy-hawk-2lu4as22".into());
		}
	}
	assert!(
		crate::OutsideTx::test_root(async |outside| manage(
			outside,
			Arc::new(repository.clone()),
			&principal(&origin),
			&stored,
			"transaction.abort"
		)
		.await)
		.await
		.is_err()
	);
	assert_eq!(
		repository
			.state
			.lock()
			.unwrap()
			.status
			.as_ref()
			.unwrap()
			.decision,
		None
	);
	assert!(
		!repository
			.log()
			.iter()
			.any(|call| call == "abort" || call == "transfer")
	);
	{
		let mut state = repository.state.lock().unwrap();
		state.log.clear();
		state.denial = None;
		state.failure = None;
	}
	crate::OutsideTx::test_root(async |outside| {
		manage(
			outside,
			Arc::new(repository.clone()),
			&principal(&origin),
			&stored,
			"transaction.abort",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository
			.state
			.lock()
			.unwrap()
			.status
			.as_ref()
			.unwrap()
			.decision
			.as_deref(),
		Some("ABORT")
	);
	let calls = repository.log();
	let held = calls.iter().position(|call| call == "hold");
	let checked = calls.iter().position(|call| call.starts_with("require:"));
	assert!(held.is_some() && held < checked, "{calls:?}");
	assert_eq!(
		&repository.log()[repository.log().len() - 5..],
		[
			"abort",
			"status:submission",
			"coordinator.abort.before",
			"commit:submission",
			"coordinator.abort.after"
		]
	);
}

#[rstest]
#[tokio::test]
async fn concurrent_commit_remains_irrevocable_after_authorized_subject_abort(
	origin: Origin,
	manifest: Manifest,
) {
	let repository = Repository::new(origin.clone());
	let stale = status(&manifest);
	let mut committed = stale.clone();
	committed.decision = Some("COMMIT".into());
	repository.state.lock().unwrap().status = Some(committed);
	let result = crate::OutsideTx::test_root(async |outside| {
		manage(
			outside,
			Arc::new(repository.clone()),
			&principal(&origin),
			&stale,
			"transaction.abort",
		)
		.await
	})
	.await;
	assert!(matches!(result, Err(Error::Conflict(message)) if message == "commit is irrevocable"));
	assert_eq!(
		repository
			.state
			.lock()
			.unwrap()
			.status
			.as_ref()
			.unwrap()
			.decision
			.as_deref(),
		Some("COMMIT")
	);
	let calls = repository.log();
	assert_eq!(
		&calls[calls.len() - 3..],
		["abort", "status:submission", "rollback:submission"]
	);
	assert!(
		!calls
			.iter()
			.any(|call| call.starts_with("coordinator.abort."))
	);
}

#[rstest]
#[case::transition("abort", & ["abort", "rollback:submission"], None)]
#[case::status("status:submission", & ["abort", "status:submission", "rollback:submission"], None)]
#[case::before("coordinator.abort.before", & ["abort", "status:submission", "coordinator.abort.before", "rollback:submission"], None)]
#[case::after("coordinator.abort.after", & ["abort", "status:submission", "coordinator.abort.before", "commit:submission", "coordinator.abort.after"], Some("ABORT"))]
#[tokio::test]
async fn subject_abort_faults_preserve_the_native_commit_boundary(
	origin: Origin,
	manifest: Manifest,
	#[case] failure: &str,
	#[case] suffix: &[&str],
	#[case] decision: Option<&str>,
) {
	let repository = Repository::new(origin.clone());
	let stored = status(&manifest);
	{
		let mut state = repository.state.lock().unwrap();
		state.status = Some(stored.clone());
		state.failure = Some(failure.into());
	}
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|manage(outside,Arc::new(repository.clone()), &principal(&origin), &stored, "transaction.abort").await).await, Err(Error::Internal(message)) if message == failure)
	);
	assert_eq!(
		repository
			.state
			.lock()
			.unwrap()
			.status
			.as_ref()
			.unwrap()
			.decision
			.as_deref(),
		decision
	);
	let calls = repository.log();
	assert_eq!(&calls[calls.len() - suffix.len()..], suffix);
}

#[rstest]
#[tokio::test]
async fn only_the_coordinator_and_nodes_of_the_submitting_tenant_skip_the_remote_preflight(
	origin: Origin,
) {
	let repository = Repository::new(origin.clone());
	{
		let mut state = repository.state.lock().unwrap();
		state
			.tenants
			.push(("aidash://home/same-tenant-node".into(), "tenant".into()));
		state
			.tenants
			.push(("aidash://home/other-tenant-node".into(), "other".into()));
	}
	let coordinator = "aidash://home/airy-hawk-2lu4as22";
	let needs = |node: &'static str| {
		let repository = &repository;
		let tenant = origin.tenant.clone();
		async move {
			remote_node(repository, &tenant, coordinator, node)
				.await
				.unwrap()
		}
	};
	assert!(!needs(coordinator).await, "the coordinator's own Node");
	assert!(
		!needs("aidash://home/same-tenant-node").await,
		"a Node of the submitting Tenant"
	);
	assert!(
		needs("aidash://home/other-tenant-node").await,
		"another Tenant's Node on this Deployment is remote"
	);
	assert!(
		needs("aidash://peer/airy-hawk-2lu4as22").await,
		"a Node elsewhere"
	);
}

#[rstest]
#[tokio::test]
async fn a_participant_admits_only_the_binding_made_for_its_own_targets(
	origin: Origin,
	mut manifest: Manifest,
) {
	// The participants mutate different Threads, so a binding for the
	// coordinator's targets is not the participant's.
	manifest.participants[1].mutations = vec![Mutation::ThreadTitle {
		thread_id: Uuid::from_u128(5),
		expected_revision: 0,
		title: "Title".into(),
	}];
	let mut repository = Repository::new(origin.clone());
	repository.node = "aidash://peer/airy-hawk-2lu4as22".into();
	let binding = |node: &str| Binding {
		request: sealed_request(&manifest, SEED, &origin, node).unwrap(),
		local: origin.clone(),
		subjects: vec!["owner".into()],
	};

	let own = manifest.share(SEED, &repository.node).unwrap();
	repository.state.lock().unwrap().binding = Some(binding(&repository.node));
	assert!(
		crate::OutsideTx::test_root(async |outside| prepare_admission(
			outside,
			&repository,
			&manifest.coordinator,
			&own
		)
		.await)
		.await
		.unwrap()
		.is_some()
	);

	repository.state.lock().unwrap().binding = Some(binding(&manifest.coordinator));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| prepare_admission(
			outside,
			&repository,
			&manifest.coordinator,
			&own
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}

/// A share whose part is another Node's is refused even under a binding
/// made for that share.
#[rstest]
#[tokio::test]
async fn a_participant_refuses_a_share_whose_part_is_for_another_node(
	origin: Origin,
	manifest: Manifest,
) {
	let mut repository = Repository::new(origin.clone());
	repository.node = PEER.into();
	let other = manifest.share(SEED, &manifest.coordinator).unwrap();
	repository.state.lock().unwrap().binding = Some(Binding {
		request: request(&other, &origin).unwrap(),
		local: origin.clone(),
		subjects: vec!["owner".into()],
	});
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| prepare_admission(
			outside,
			&repository,
			&manifest.coordinator,
			&other
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}

/// Disclosure is no permission (#1108): a policy that denies it blocks
/// neither submission nor its remote preflight.
#[rstest]
#[tokio::test]
async fn a_policy_denying_disclosure_does_not_block_submission(origin: Origin, manifest: Manifest) {
	let repository = Repository::new(origin.clone());
	repository.state.lock().unwrap().denial = Some("require:transaction.disclose:thread".into());
	submit(Arc::new(repository.clone()), &principal(&origin), &manifest)
		.await
		.unwrap();
	let log = repository.log();
	assert!(!log.iter().any(|call| call.contains("transaction.disclose")));
	assert!(log.iter().any(|call| call == "commit:submission"));
}

/// Every Node's preflight and the binding carry the stored seed's digest,
/// and each Node's preflight names only its own targets.
#[rstest]
#[tokio::test]
async fn submission_binds_and_preflights_under_the_stored_seed(
	origin: Origin,
	mut manifest: Manifest,
) {
	manifest.participants[1].mutations = vec![Mutation::ThreadTitle {
		thread_id: Uuid::from_u128(5),
		expected_revision: 0,
		title: "Title".into(),
	}];
	let repository = Repository::new(origin.clone());
	// A concurrent submission sealed the same manifest first.
	repository.state.lock().unwrap().sealed = Some(SEED.into());
	let result = submit(Arc::new(repository.clone()), &principal(&origin), &manifest)
		.await
		.unwrap();
	assert_eq!(result, status(&manifest));
	let state = repository.state.lock().unwrap();
	assert_eq!(state.seeds, [DERIVED]);
	let digest = manifest.sealed_digest(SEED).unwrap();
	assert_eq!(state.binding.as_ref().unwrap().request.digest, digest);
	let [(node, preflight)] = state.preflights.as_slice() else {
		panic!("one remote preflight: {:?}", state.preflights);
	};
	assert_eq!(node, PEER);
	assert_eq!(preflight.digest, digest);
	assert_eq!(preflight.targets.len(), 1);
	assert_eq!(preflight.targets[0].id, Uuid::from_u128(5));
}
