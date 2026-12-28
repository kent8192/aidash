use super::*;
use crate::{
	authorization::Snapshot,
	generation::test_support,
	ports::{
		generation::{provisioning::*, publication::GenerationPublication},
		registry::CoreToolCatalog,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	capabilities::CoreCapabilities, generation::policy::Policy, provider::ToolSpec,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
	time::Duration,
};
use uuid::Uuid;

struct NoCore;
impl CoreToolCatalog for NoCore {
	fn specifications(&self, _: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
}
#[fixture]
fn validation() -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(NoCore))
}

#[derive(Clone, Copy)]
enum Failure {
	Unauthorized,
	Forbidden,
	Invalid,
	Conflict,
	DomainInvalid,
	DomainConflict,
	Json,
	External,
	Busy,
}
impl Failure {
	fn error(self) -> Error {
		match self {
			Self::Unauthorized => Error::Unauthorized,
			Self::Forbidden => Error::ForbiddenBecause(ForbiddenReason::PolicyDenied),
			Self::Invalid => Error::Invalid("rejected".into()),
			Self::Conflict => Error::Conflict("rejected".into()),
			Self::DomainInvalid => aidash_domain::Error::Invalid("rejected".into()).into(),
			Self::DomainConflict => aidash_domain::Error::Conflict("rejected".into()).into(),
			Self::Json => Error::Json(serde_json::from_str::<Value>("{").unwrap_err()),
			Self::External => Error::Internal("database unavailable".into()),
			Self::Busy => Error::PolicyBusy { retry_after: 30 },
		}
	}
}
struct State {
	now: DateTime<Utc>,
	job: Request,
	scan: Vec<Request>,
	spec: Spec,
	snapshot: Snapshot,
	current_enabled: bool,
	visible: bool,
	/// The Task's Read dependencies, checked under the shared lease.
	shared_visible: bool,
	/// The job whose shared check meets a Node that did not answer.
	silent_for: Option<Uuid>,
	subjects: Vec<String>,
	phase: Option<String>,
	/// Another chain of the root person still uses the generated agent.
	in_use: bool,
	fail: Option<(&'static str, Failure)>,
	pause: Option<&'static str>,
	calls: Vec<String>,
	committed: Vec<String>,
	visibility: usize,
	released: usize,
}
#[derive(Clone)]
struct Repository(Arc<Mutex<State>>);
#[fixture]
fn repository() -> Repository {
	let spec: Spec = serde_json::from_value(test_support::specification()).unwrap();
	let mut job = test_support::request(1);
	job.status = GenerationStatus::Queued;
	job.expires_at = DateTime::from_timestamp(2000, 0).unwrap();
	let mut definition = spec.template.clone();
	definition.id = job.agent_id.clone();
	job.definition = json!(definition);
	Repository(Arc::new(Mutex::new(State {
		now: DateTime::from_timestamp(1500, 0).unwrap(),
		scan: vec![job.clone()],
		job,
		spec,
		snapshot: Snapshot {
			revision: 7,
			bundle: serde_json::from_value(
				json!({"tenant":"tenant","subjects":{"alice":{"kind":"user"}}}),
			)
			.unwrap(),
		},
		current_enabled: true,
		visible: true,
		shared_visible: true,
		silent_for: None,
		subjects: vec![],
		phase: None,
		in_use: false,
		fail: None,
		pause: None,
		calls: vec![],
		committed: vec![],
		visibility: 0,
		released: 0,
	})))
}
async fn point(state: &Arc<Mutex<State>>, name: &str) -> Result<()> {
	let (failure, pause) = {
		let mut state = state.lock().unwrap();
		state.calls.push(name.to_owned());
		(
			state
				.fail
				.filter(|(at, _)| *at == name)
				.map(|(_, failure)| failure),
			state.pause == Some(name),
		)
	};
	if let Some(failure) = failure {
		return Err(failure.error());
	}
	if pause {
		std::future::pending::<()>().await;
	}
	Ok(())
}
struct Session {
	state: Arc<Mutex<State>>,
	kind: &'static str,
	snapshot: Snapshot,
	effects: Vec<String>,
	transitioned: Option<GenerationStatus>,
}
impl Session {
	fn new(state: Arc<Mutex<State>>, kind: &'static str) -> Self {
		let snapshot = state.lock().unwrap().snapshot.clone();
		Self {
			state,
			kind,
			snapshot,
			effects: vec![],
			transitioned: None,
		}
	}
	async fn effect(&mut self, name: &str) -> Result<()> {
		point(&self.state, name).await?;
		self.effects.push(name.to_owned());
		Ok(())
	}
	async fn transition(
		&mut self,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> Result<()> {
		assert_eq!(actor, "generation-service");
		self.effect(&format!("transition:{status}:{reason}"))
			.await?;
		self.transitioned = Some(status);
		Ok(())
	}
	async fn finish(mut self: Box<Self>, result: Result<()>) -> Result<()> {
		if result.is_err() {
			self.state
				.lock()
				.unwrap()
				.calls
				.push(format!("{}_rollback", self.kind));
			return result;
		}
		point(&self.state, &format!("{}_commit", self.kind)).await?;
		let mut state = self.state.lock().unwrap();
		state.committed.append(&mut self.effects);
		if let Some(status) = self.transitioned.take() {
			state.job.status = status;
		}
		if self.kind == "activation" {
			state.snapshot = self.snapshot.clone();
		}
		Ok(())
	}
}
impl Drop for Session {
	fn drop(&mut self) {
		self.state.lock().unwrap().released += 1;
	}
}
struct Read(Arc<Mutex<State>>);
impl Drop for Read {
	fn drop(&mut self) {
		let mut state = self.0.lock().unwrap();
		state.visibility -= 1;
		state.calls.push("read_drop".into());
	}
}
#[async_trait]
impl GenerationProvisionRead for Read {
	async fn jobs(&mut self, _outside: &mut crate::OutsideTx) -> Result<Vec<Request>> {
		point(&self.0, "scan").await?;
		Ok(self.0.lock().unwrap().scan.clone())
	}
	fn notify(&self) {
		let mut state = self.0.lock().unwrap();
		assert_eq!(
			state.visibility, 1,
			"notification must retain the Visibility Epoch"
		);
		state.calls.push("notify".into());
	}
}
#[async_trait]
impl GenerationProvisioning for Repository {
	fn now(&self) -> DateTime<Utc> {
		self.0.lock().unwrap().now
	}
	async fn dispatch_remote(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		point(&self.0, "dispatch").await
	}
	async fn reconcile_foreign(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		point(&self.0, "foreign").await
	}
	async fn reconcile_retirements(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		Ok(())
	}
	async fn begin_read(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn GenerationProvisionRead>> {
		point(&self.0, "read_begin").await?;
		self.0.lock().unwrap().visibility += 1;
		Ok(Box::new(Read(self.0.clone())))
	}
	async fn visible_shared(&self, _outside: &mut crate::OutsideTx, job: &Request) -> Result<bool> {
		point(&self.0, "visible_shared").await?;
		let state = self.0.lock().unwrap();
		if state.silent_for == Some(job.id) {
			return Err(Error::NodeUnreachable {
				node: "aidash://other/sibling".into(),
				after_effect: false,
			});
		}
		Ok(state.shared_visible)
	}
	fn with_activation<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		job: &'o Request,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationActivationScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			outside.assert_current_task("GenerationProvisioning::with_activation");
			assert_eq!(job.credential_id, Uuid::from_u128(4));
			point(&self.0, "activation_begin").await?;
			let mut session = Session::new(self.0.clone(), "activation");
			let result = work(&mut session, std::marker::PhantomData).await;
			Box::new(session).finish(result).await
		})
	}
	fn with_terminal<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		_: &'o Request,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationTerminalScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			outside.assert_current_task("GenerationProvisioning::with_terminal");
			point(&self.0, "terminal_begin").await?;
			let mut session = Session::new(self.0.clone(), "terminal");
			point(&self.0, "terminal_authority").await?;
			let result = work(&mut session, std::marker::PhantomData).await;
			Box::new(session).finish(result).await
		})
	}
}
async fn activate(
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	validation: &DefinitionValidation,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::activate(outside, repository, requested, validation).await,
	))
	.await
}
async fn terminal(
	repository: &dyn GenerationProvisioning,
	requested: &Request,
	status: GenerationStatus,
	reason: &str,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::terminal(outside, repository, requested, status, reason).await,
	))
	.await
}
async fn reconcile(
	repository: &dyn GenerationProvisioning,
	validation: &DefinitionValidation,
) -> Result<usize> {
	let remote = crate::OutsideTx::test_root(async |outside| {
		super::reconcile_remote(outside, repository).await
	})
	.await;
	let jobs = match remote {
		Ok(()) => {
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| super::reconcile_local(outside, repository, validation).await,
			))
			.await
		}
		Err(error) => Err(error),
	};
	let retirements = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| repository.reconcile_retirements(outside).await,
	))
	.await;
	jobs.and_then(|count| retirements.map(|()| count))
}

#[async_trait]
impl GenerationPublication for Session {
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	fn snapshot(&self) -> &Snapshot {
		&self.snapshot
	}
	fn replace_snapshot(&mut self, snapshot: Snapshot) {
		self.state
			.lock()
			.unwrap()
			.calls
			.push("replace_snapshot".into());
		self.snapshot = snapshot;
	}
	async fn save_authority(&mut self, _: &Request) -> Result<()> {
		self.effect("authority").await
	}
	async fn register(&mut self, entry: &Entry) -> Result<()> {
		crate::registry::validation::check_registration_pins(entry)?;
		self.effect("register").await
	}
	async fn approve(&mut self, _: &Request, _: &Entry) -> Result<()> {
		self.effect("approve").await
	}
	async fn catalog_history(&mut self, _: &Request, _: &Entry, _: &str) -> Result<()> {
		self.effect("catalog_history").await
	}
	async fn approver(&mut self, _: &Request) -> Result<Option<String>> {
		Ok(Some("owner".into()))
	}
	async fn may_approve(&mut self, _: &str, _: &Entry) -> Result<bool> {
		Ok(true)
	}
}
#[async_trait]
impl GenerationActivationScope for Session {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Ok(crate::test_support::resolve(
			"aidash://local",
			entry,
			false,
			vec![
				crate::test_support::http_tool("aidash://local", "tool", "lookup"),
				crate::test_support::entry("skill", "skill", json!({"instructions":"Skill"})),
				crate::test_support::entry(
					"cluster",
					"cluster",
					json!({"coordinator":{"id":entry.id,"version":entry.version}}),
				),
			],
		))
	}

	fn now(&self) -> DateTime<Utc> {
		self.state.lock().unwrap().now
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		let mut state = self.state.lock().unwrap();
		state.calls.push("subjects".into());
		state.subjects = subjects;
	}
	async fn load(&mut self, tenant: &str, id: Uuid) -> Result<Request> {
		point(&self.state, "activation_load").await?;
		let job = self.state.lock().unwrap().job.clone();
		assert_eq!((&job.tenant, job.id), (&tenant.to_owned(), id));
		Ok(job)
	}
	async fn visible_row(&mut self, _: &Request) -> Result<bool> {
		point(&self.state, "visible_row").await?;
		Ok(self.state.lock().unwrap().visible)
	}
	async fn require_request(&mut self, _: &Request) -> Result<()> {
		point(&self.state, "generation.request").await
	}
	async fn current_policy(&mut self, job: &Request) -> Result<Policy> {
		point(&self.state, "current_policy").await?;
		let state = self.state.lock().unwrap();
		let mut spec = state.spec.clone();
		spec.enabled = state.current_enabled;
		// This revision must never replace the permissions/specification pinned by the request.
		spec.template.config["model"]["id"] = json!("changed-current-model");
		Ok(Policy {
			tenant: job.tenant.clone(),
			id: job.policy_id.clone(),
			revision: 99,
			spec,
			generated_count: 1,
			allocated_embedding_calls: 0,
		})
	}
	async fn pinned_policy(&mut self, job: &Request) -> Result<Value> {
		point(&self.state, "pinned_policy").await?;
		assert_eq!(job.policy_revision, 7);
		Ok(json!(self.state.lock().unwrap().spec))
	}
	async fn catalog_entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		point(&self.state, &format!("catalog:{}:{action}", reference.id)).await?;
		Ok(self.state.lock().unwrap().spec.template.clone())
	}
	async fn activate(&mut self, _: &Request, actor: &str, reason: &str) -> Result<()> {
		Session::transition(self, GenerationStatus::Active, actor, reason).await
	}
	async fn announce_active(&mut self, _: &Request) -> Result<()> {
		self.effect("announce").await
	}
	async fn delegate(&mut self, task: Uuid, reference: &EntityRef) -> Result<()> {
		assert_eq!(task, Uuid::from_u128(2));
		assert_eq!(reference.id, "agent");
		self.effect("delegate").await
	}
}
#[async_trait]
impl GenerationTerminalScope for Session {
	async fn load(&mut self, _: &str, _: Uuid) -> Result<Request> {
		point(&self.state, "terminal_load").await?;
		Ok(self.state.lock().unwrap().job.clone())
	}
	async fn run_phase(&mut self, _: &Request) -> Result<Option<String>> {
		point(&self.state, "run_phase").await?;
		Ok(self.state.lock().unwrap().phase.clone())
	}
	async fn in_use(&mut self, _: &Request) -> Result<bool> {
		point(&self.state, "in_use").await?;
		Ok(self.state.lock().unwrap().in_use)
	}
	async fn transition(
		&mut self,
		_: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> Result<()> {
		Session::transition(self, status, actor, reason).await
	}
}

#[rstest]
#[tokio::test]
async fn activation_rechecks_authority_and_publishes_the_pinned_spec_in_one_scope(
	repository: Repository,
	validation: DefinitionValidation,
) {
	// Arrange
	let job = repository.0.lock().unwrap().job.clone();
	// Act
	activate(&repository, &job, &validation).await.unwrap();
	// Assert
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state
			.calls
			.iter()
			.filter(|call| !call.starts_with("catalog:aidash."))
			.map(String::as_str)
			.collect::<Vec<_>>(),
		[
			"visible_shared",
			"activation_begin",
			"activation_load",
			"subjects",
			"visible_row",
			"generation.request",
			"current_policy",
			"pinned_policy",
			"catalog:model:registry.read",
			"catalog:model:model.infer",
			"replace_snapshot",
			"authority",
			"register",
			"approve",
			"catalog_history",
			"transition:ACTIVE:registered approved definition",
			"delegate",
			"announce",
			"activation_commit"
		]
	);
	assert_eq!(state.subjects, job.subject_chain);
	assert_eq!(state.job.status.as_str(), "ACTIVE");
	assert_eq!(state.snapshot.revision, 8);
	assert_eq!(state.released, 1);
}

/// The policy a request pinned keeps the exposure tools of its day, whether the
/// request was made before or after creation began to move them on (#2506).
#[rstest]
#[tokio::test]
async fn a_policy_with_earlier_exposure_tools_still_activates_its_requests(
	repository: Repository,
	validation: DefinitionValidation,
	#[values("1.0.0", "1.1.0")] stored: &str,
	#[values(false, true)] created_with_current_tools: bool,
) {
	use aidash_domain::registry::bindings::QualifiedRef;
	let job = {
		let mut state = repository.0.lock().unwrap();
		let mut target = QualifiedRef::builtin("aidash://local", "capability_load");
		let current = target.version.clone();
		target.version = stored.into();
		let bindings = json!([{"kind":"tool","target":target,"narrow":{}}]);
		state.spec.template.config["bindings"] = bindings.clone();
		state.job.definition["config"]["bindings"] = bindings;
		if created_with_current_tools {
			state.job.definition["config"]["bindings"][0]["target"]["version"] = json!(current);
		}
		state.job.clone()
	};
	activate(&repository, &job, &validation).await.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.job.status.as_str(), "ACTIVE");
	assert_eq!(state.calls.last().unwrap(), "activation_commit");
}

#[rstest]
#[tokio::test]
async fn activation_checks_read_and_use_authority_for_every_pinned_component(
	repository: Repository,
	validation: DefinitionValidation,
) {
	// Arrange: each optional component must receive both current catalog checks.
	{
		let mut state = repository.0.lock().unwrap();
		state.spec.template.config["bindings"] = json!([
			crate::test_support::binding("tool", "aidash://local", "tool"),
			crate::test_support::binding("skill", "aidash://local", "skill")
		]);
		state.spec.embedding = Some(aidash_domain::generation::policy::Embedding {
			provider: EntityRef {
				id: "embed".into(),
				version: "1.0.0".into(),
			},
			calls_per_agent: 1,
			call_budget: 2,
		});
	}
	let job = repository.0.lock().unwrap().job.clone();
	// Act
	activate(&repository, &job, &validation).await.unwrap();
	// Assert
	let state = repository.0.lock().unwrap();
	let calls: Vec<&str> = state
		.calls
		.iter()
		.filter(|call| call.starts_with("catalog:") && !call.starts_with("catalog:aidash."))
		.map(String::as_str)
		.collect();
	assert_eq!(
		calls,
		[
			"catalog:model:registry.read",
			"catalog:model:model.infer",
			"catalog:skill:registry.read",
			"catalog:skill:skill.use",
			"catalog:tool:registry.read",
			"catalog:tool:tool.invoke",
			"catalog:embed:registry.read",
			"catalog:embed:embedding.invoke"
		]
	);
}

#[rstest]
#[case::already_active("ACTIVE", 2000, true, true, None)]
#[case::expired("QUEUED", 1500, true, true, Some("generation request expired"))]
#[case::hidden("QUEUED", 2000, false, true, Some("generated agent admission denied"))]
#[case::disabled("QUEUED", 2000, true, false, Some("generated agent admission denied"))]
#[tokio::test]
async fn stale_scan_state_is_reloaded_before_any_publication(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] status: &str,
	#[case] expiry: i64,
	#[case] visible: bool,
	#[case] enabled: bool,
	#[case] error: Option<&str>,
) {
	let job = repository.0.lock().unwrap().job.clone();
	{
		let mut state = repository.0.lock().unwrap();
		state.job.status = GenerationStatus::parse(status).unwrap();
		state.job.expires_at = DateTime::from_timestamp(expiry, 0).unwrap();
		state.visible = visible;
		state.current_enabled = enabled;
	}
	let result = activate(&repository, &job, &validation).await;
	match error {
		Some(expected) => assert_eq!(result.unwrap_err().to_string(), expected),
		None => result.unwrap(),
	}
	let state = repository.0.lock().unwrap();
	assert!(state.committed.is_empty());
	assert_eq!(state.snapshot.revision, 7);
	assert_eq!(state.released, 1);
	assert!(
		!state
			.calls
			.iter()
			.any(|call| call == "pinned_policy" || call == "register")
	);
}

#[rstest]
#[case("generation.request")]
#[case("catalog:model:registry.read")]
#[case("catalog:model:model.infer")]
#[tokio::test]
async fn current_denial_prevents_every_definition_authority_and_run_effect(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] at: &'static str,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().fail = Some((at, Failure::Forbidden));
	let result = activate(&repository, &job, &validation).await;
	assert_eq!(
		result.unwrap_err().to_string(),
		"generated agent admission denied"
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.snapshot.revision, 7);
	assert!(state.committed.is_empty());
	assert!(!state.calls.iter().any(|call| call == "authority"));
	assert_eq!(state.released, 1);
}

#[rstest]
#[case("authority")]
#[case("register")]
#[case("approve")]
#[case("catalog_history")]
#[case("transition:ACTIVE:registered approved definition")]
#[case("delegate")]
#[case("activation_commit")]
#[tokio::test]
async fn late_failure_rolls_back_publication_transition_and_delegation(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] at: &'static str,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().fail = Some((at, Failure::External));
	let result = activate(&repository, &job, &validation).await;
	assert_eq!(result.unwrap_err().to_string(), "database unavailable");
	let state = repository.0.lock().unwrap();
	assert_eq!(state.job.status.as_str(), "QUEUED");
	assert_eq!(state.snapshot.revision, 7);
	assert!(state.committed.is_empty());
	assert_eq!(state.released, 1);
}

#[rstest]
#[case("register")]
#[case("delegate")]
#[tokio::test]
async fn cancellation_releases_the_owned_activation_and_discards_staged_effects(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] at: &'static str,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().pause = Some(at);
	let result = tokio::time::timeout(
		Duration::from_millis(10),
		activate(&repository, &job, &validation),
	)
	.await;
	assert!(result.is_err());
	let state = repository.0.lock().unwrap();
	assert!(state.calls.iter().any(|call| call == at));
	assert_eq!(state.released, 1);
	assert!(state.committed.is_empty());
	assert_eq!(state.snapshot.revision, 7);
}

#[rstest]
#[case(Some("COMPLETED"), "COMPLETED", "run reached terminal state")]
#[case(Some("FAILED"), "FAILED", "run reached terminal state")]
#[case(Some("CANCELLED"), "STOPPED", "run reached terminal state")]
#[case(Some("READY"), "EXPIRED", "generation lifetime elapsed")]
#[case(None, "EXPIRED", "generation lifetime elapsed")]
#[tokio::test]
async fn terminal_rechecks_run_completion_after_the_exclusive_authority_lock(
	repository: Repository,
	#[case] phase: Option<&str>,
	#[case] expected: &str,
	#[case] reason: &str,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().phase = phase.map(str::to_owned);
	terminal(
		&repository,
		&job,
		GenerationStatus::Expired,
		"generation lifetime elapsed",
	)
	.await
	.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		[
			"terminal_begin",
			"terminal_authority",
			"terminal_load",
			"run_phase",
			&format!("transition:{expected}:{reason}"),
			"terminal_commit"
		]
	);
	assert_eq!(state.job.status.as_str(), expected);
	assert_eq!(state.released, 1);
}

#[rstest]
#[case("FAILED")]
#[case("STOPPED")]
#[case("COMPLETED")]
#[case("DELETED")]
#[tokio::test]
async fn already_terminal_request_is_not_released_or_retired_again(
	repository: Repository,
	#[case] status: &str,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().job.status = GenerationStatus::parse(status).unwrap();
	terminal(
		&repository,
		&job,
		GenerationStatus::Expired,
		"generation lifetime elapsed",
	)
	.await
	.unwrap();
	let state = repository.0.lock().unwrap();
	assert!(state.committed.is_empty());
	assert!(!state.calls.iter().any(|call| call == "run_phase"));
	assert_eq!(state.job.status.as_str(), status);
}

#[rstest]
#[case(Failure::Unauthorized, true)]
#[case(Failure::Forbidden, true)]
#[case(Failure::Invalid, true)]
#[case(Failure::Conflict, true)]
#[case(Failure::DomainInvalid, true)]
#[case(Failure::DomainConflict, true)]
#[case(Failure::Json, false)]
#[case(Failure::External, false)]
#[tokio::test]
async fn reconciliation_records_only_admission_failures_and_preserves_retry_errors(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] failure: Failure,
	#[case] terminal_failure: bool,
) {
	repository.0.lock().unwrap().fail = Some(("activation_begin", failure));
	let result = reconcile(&repository, &validation).await;
	let state = repository.0.lock().unwrap();
	if terminal_failure {
		assert_eq!(result.unwrap(), 1);
		assert_eq!(state.job.status.as_str(), "FAILED");
		assert!(state.calls.iter().any(|call| call == "notify"));
	} else {
		assert!(result.is_err());
		assert_eq!(state.job.status.as_str(), "QUEUED");
		assert!(state.committed.is_empty());
		assert!(
			!state
				.calls
				.iter()
				.any(|call| call == "terminal_begin" || call == "notify")
		);
	}
	assert_eq!(
		&state.calls[..4],
		["dispatch", "foreign", "read_begin", "scan"]
	);
	assert_eq!(state.calls.last().unwrap(), "read_drop");
	assert_eq!(state.visibility, 0);
}

#[rstest]
#[case("dispatch")]
#[case("foreign")]
#[case("scan")]
#[tokio::test]
async fn recovery_failure_releases_visibility_without_notifying_or_starting_local_work(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] at: &'static str,
) {
	repository.0.lock().unwrap().fail = Some((at, Failure::External));
	assert_eq!(
		reconcile(&repository, &validation)
			.await
			.unwrap_err()
			.to_string(),
		"database unavailable"
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.visibility, 0);
	assert!(state.committed.is_empty());
	assert!(
		!state
			.calls
			.iter()
			.any(|call| call == "activation_begin" || call == "notify")
	);
}

#[rstest]
#[tokio::test]
async fn a_pending_request_whose_task_ended_is_withdrawn_as_stopped(
	repository: Repository,
	validation: DefinitionValidation,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.job.status = GenerationStatus::PendingApproval;
		state.scan = vec![state.job.clone()];
	}
	assert_eq!(reconcile(&repository, &validation).await.unwrap(), 1);
	assert_eq!(repository.0.lock().unwrap().job.status.as_str(), "STOPPED");
}

#[rstest]
#[tokio::test]
async fn empty_scan_keeps_remote_order_and_never_notifies(
	repository: Repository,
	validation: DefinitionValidation,
) {
	repository.0.lock().unwrap().scan.clear();
	assert_eq!(reconcile(&repository, &validation).await.unwrap(), 0);
	assert_eq!(
		repository.0.lock().unwrap().calls,
		["dispatch", "foreign", "read_begin", "scan", "read_drop"]
	);
}

#[rstest]
#[tokio::test]
async fn a_busy_tenant_leaves_its_job_for_the_next_pass(
	repository: Repository,
	validation: DefinitionValidation,
) {
	repository.0.lock().unwrap().fail = Some(("activation_begin", Failure::Busy));
	assert_eq!(reconcile(&repository, &validation).await.unwrap(), 1);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.job.status.as_str(), "QUEUED");
	assert!(state.committed.is_empty());
	assert!(!state.calls.iter().any(|call| call == "terminal_begin"));
}

#[rstest]
#[case("dispatch")]
#[case("foreign")]
#[tokio::test]
async fn a_busy_tenant_does_not_stop_the_local_jobs(
	repository: Repository,
	validation: DefinitionValidation,
	#[case] at: &'static str,
) {
	repository.0.lock().unwrap().fail = Some((at, Failure::Busy));
	assert_eq!(reconcile(&repository, &validation).await.unwrap(), 1);
	assert!(
		repository
			.0
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|call| call == "scan")
	);
}

#[rstest]
#[tokio::test]
async fn a_refusal_under_the_shared_lease_is_the_admission_denial_before_any_exclusive_scope(
	repository: Repository,
	validation: DefinitionValidation,
) {
	let job = repository.0.lock().unwrap().job.clone();
	repository.0.lock().unwrap().shared_visible = false;
	assert_eq!(
		activate(&repository, &job, &validation)
			.await
			.unwrap_err()
			.to_string(),
		"generated agent admission denied"
	);
	let state = repository.0.lock().unwrap();
	assert!(!state.calls.iter().any(|call| call == "activation_begin"));
}

#[rstest]
#[tokio::test]
async fn a_silent_node_leaves_the_job_queued_and_the_tick_goes_on_to_the_next_job(
	repository: Repository,
	validation: DefinitionValidation,
) {
	// Arrange: the first job's Task needs a Node that does not answer; the
	// second is the one the repository holds and activates.
	let second = repository.0.lock().unwrap().job.clone();
	let mut first = second.clone();
	first.id = Uuid::from_u128(77);
	{
		let mut state = repository.0.lock().unwrap();
		state.scan = vec![first.clone(), second.clone()];
		state.silent_for = Some(first.id);
	}
	// Act
	let count = reconcile(&repository, &validation).await.unwrap();
	// Assert: nothing was written for the first job, and the second ran.
	assert_eq!(count, 2);
	let state = repository.0.lock().unwrap();
	assert!(!state.calls.iter().any(|call| call == "terminal_begin"));
	assert_eq!(
		state
			.calls
			.iter()
			.filter(|call| *call == "activation_begin")
			.count(),
		1
	);
	assert_eq!(state.job.status.as_str(), "ACTIVE");
}

#[rstest]
#[case::still_used("FAILED", true, "ACTIVE")]
#[case::unused("FAILED", false, "COMPLETED")]
#[case::lifetime_ends_it_anyway("EXPIRED", true, "COMPLETED")]
#[tokio::test]
async fn a_generated_agent_another_chain_of_its_person_uses_stays_live(
	repository: Repository,
	#[case] status: &str,
	#[case] in_use: bool,
	#[case] expected: &str,
) {
	// Arrange: the Run it was generated for completed; another Task or Duty
	// of the same person may still use it.
	let job = {
		let mut state = repository.0.lock().unwrap();
		state.job.status = GenerationStatus::Active;
		state.phase = Some("COMPLETED".into());
		state.in_use = in_use;
		if status == "EXPIRED" {
			state.now = state.job.expires_at;
		}
		state.job.clone()
	};
	// Act
	terminal(
		&repository,
		&job,
		GenerationStatus::parse(status).unwrap(),
		"run reached terminal state",
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(repository.0.lock().unwrap().job.status.as_str(), expected);
}
