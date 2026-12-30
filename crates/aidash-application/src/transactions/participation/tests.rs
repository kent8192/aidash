use super::*;
use crate::ports::transactions::{
	coordination::{CoordinatorRepository, ParticipantTransport, RecoveryBatch, RecoveryScope},
	participation::{ParticipantOps, ParticipantScope, PendingParticipants},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::transactions::{
	CoordinatorTransition, Isolation, Manifest, Mutation, Participant as Node,
	authority::{Decision, Status},
	coordination::{ParticipantOperation, Vote},
};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use futures_util::future::BoxFuture;
use rstest::{fixture, rstest};
use serde_json::json;
use std::sync::Mutex;
use uuid::Uuid;

const SEED: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";
const HOME: &str = "aidash://home/airy-hawk-2lu4as22";
const PEER: &str = "aidash://peer/airy-hawk-2lu4as22";

/// What the coordinator's own participant receives.
fn share(manifest: &Manifest) -> Share {
	manifest.share(SEED, HOME).unwrap()
}

#[fixture]
fn manifest() -> Manifest {
	Manifest {
		id: Uuid::from_u128(1),
		coordinator: "aidash://home/airy-hawk-2lu4as22".into(),
		isolation: Isolation::Serializable,
		deadline: "2030-01-01T01:00:00Z".parse().unwrap(),
		participants: vec![Node {
			node_id: "aidash://home/airy-hawk-2lu4as22".into(),
			mutations: vec![Mutation::ThreadTitle {
				thread_id: Uuid::from_u128(2),
				expected_revision: 0,
				title: "Title".into(),
			}],
		}],
	}
}

fn row(share: &Share, phase: &str) -> LocalStatus {
	LocalStatus {
		id: share.id,
		coordinator: share.coordinator.clone(),
		digest: share.digest().unwrap(),
		manifest: json!(share),
		phase: serde_json::from_value(serde_json::json!(phase)).unwrap(),
		updated_at: "2030-01-01T00:00:00Z".parse().unwrap(),
	}
}

#[derive(Clone, Default)]
struct Records {
	row: Option<LocalStatus>,
	gate: Option<Uuid>,
	applied: usize,
}

struct State {
	proof: Status,
	persisted: Records,
	log: Vec<String>,
	admitted: bool,
	deny_admission: bool,
	failure: Option<String>,
	clock: DateTime<Utc>,
	/// Time that passes while `gate_exclusive` waits for the visibility gate.
	gate_wait: TimeDelta,
}

/// The state, and the Node an inbound transport admitted, if any.
#[derive(Clone)]
struct Adapter(Arc<Mutex<State>>, Option<&'static str>);
impl Adapter {
	fn new(manifest: &Manifest) -> Self {
		Self(
			Arc::new(Mutex::new(State {
				proof: Status {
					id: manifest.id,
					digest: manifest.sealed_digest(SEED).unwrap(),
					manifest: json!(manifest),
					seed: SEED.into(),
					decision: None,
					visible: false,
					complete: false,
					last_error: None,
					created_at: "2030-01-01T00:00:00Z".parse().unwrap(),
				},
				persisted: Records::default(),
				log: vec![],
				admitted: false,
				deny_admission: false,
				failure: None,
				clock: "2030-01-01T00:00:00Z".parse().unwrap(),
				gate_wait: TimeDelta::zero(),
			})),
			None,
		)
	}
	fn participant(&self) -> Participant {
		Participant::new(
			Arc::new(self.clone()),
			Coordinator::new(Arc::new(self.clone()), Arc::new(self.clone())),
		)
	}
	fn event(&self, event: impl Into<String>) -> Result<()> {
		let event = event.into();
		let mut state = self.0.lock().unwrap();
		state.log.push(event.clone());
		if state.failure.as_ref() == Some(&event) {
			return Err(Error::Internal(event));
		}
		Ok(())
	}
	fn log(&self) -> Vec<String> {
		self.0.lock().unwrap().log.clone()
	}
	fn scope(&self, admitted: bool) -> Box<dyn ParticipantScope> {
		Box::new(Scope {
			adapter: self.clone(),
			working: self.0.lock().unwrap().persisted.clone(),
			admitted,
			finished: false,
		})
	}
	fn existing(&self, manifest: &Manifest, phase: &str) {
		let mut state = self.0.lock().unwrap();
		state.persisted.row = Some(row(&share(manifest), phase));
		state.persisted.gate = Some(manifest.id);
	}
}

struct Scope {
	adapter: Adapter,
	working: Records,
	admitted: bool,
	finished: bool,
}
#[async_trait]
impl ParticipantOps for Scope {
	async fn now(&mut self) -> Result<DateTime<Utc>> {
		Ok(self.adapter.0.lock().unwrap().clock)
	}
	async fn lock(&mut self, _id: Uuid) -> Result<Option<LocalStatus>> {
		self.adapter.event("lock")?;
		Ok(self.working.row.clone())
	}
	async fn gate_exclusive(&mut self) -> Result<Option<Uuid>> {
		self.adapter.event("gate")?;
		let state = &mut *self.adapter.0.lock().unwrap();
		state.clock += state.gate_wait;
		Ok(self.working.gate)
	}
	async fn reserve_gate(&mut self, id: Uuid) -> Result<()> {
		self.adapter.event("reserve_gate")?;
		self.working.gate = Some(id);
		Ok(())
	}
	async fn release_gate(&mut self, committed: bool) -> Result<()> {
		self.adapter.event(format!("release_gate:{committed}"))?;
		self.working.gate = None;
		Ok(())
	}
	async fn insert(&mut self, share: &Share, phase: ParticipantPhase) -> Result<LocalStatus> {
		self.adapter.event(format!("insert:{}", phase.as_str()))?;
		let row = row(share, phase.as_str());
		self.working.row = Some(row.clone());
		Ok(row)
	}
	async fn transition(&mut self, _id: Uuid, phase: ParticipantPhase) -> Result<LocalStatus> {
		self.adapter
			.event(format!("transition:{}", phase.as_str()))?;
		let row = self.working.row.as_mut().unwrap();
		row.phase = phase;
		Ok(row.clone())
	}
	async fn reservation_history(&mut self, _id: Uuid) -> Result<()> {
		self.adapter.event("history:RESERVED")
	}
	async fn validate_mutations(&mut self, _share: &Share) -> Result<()> {
		self.adapter.event("validate_mutations")
	}
	async fn apply_mutations(&mut self, _share: &Share) -> Result<()> {
		self.adapter.event("apply_mutations")?;
		self.working.applied += 1;
		Ok(())
	}
}

#[async_trait]
impl ParticipantScope for Scope {
	async fn finish(mut self: Box<Self>, result: Result<LocalStatus>) -> Result<LocalStatus> {
		match result {
			Ok(row) => {
				self.adapter.event("commit")?;
				self.adapter.0.lock().unwrap().persisted = self.working.clone();
				self.finished = true;
				Ok(row)
			}
			Err(error) => {
				if self.admitted {
					self.adapter.event("authority_failure")?;
				}
				Err(error)
			}
		}
	}
	async fn rollback(mut self: Box<Self>) -> Result<()> {
		self.adapter.event("rollback.probe")?;
		self.finished = true;
		Ok(())
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		if !self.finished {
			self.adapter
				.0
				.lock()
				.unwrap()
				.log
				.push("rollback.drop".into());
		}
	}
}

struct Pending {
	adapter: Adapter,
	rows: Vec<LocalStatus>,
}
impl PendingParticipants for Pending {
	fn rows(&self) -> &[LocalStatus] {
		&self.rows
	}
}
impl Drop for Pending {
	fn drop(&mut self) {
		self.adapter
			.0
			.lock()
			.unwrap()
			.log
			.push("pending.drop".into());
	}
}

#[async_trait]
impl ParticipantRepository for Adapter {
	fn node_id(&self) -> &str {
		"aidash://home/airy-hawk-2lu4as22"
	}
	fn receiver(&self) -> Option<&str> {
		self.1
	}
	async fn begin<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
	) -> Result<Box<dyn ParticipantScope + 'o>> {
		self.event("begin")?;
		Ok(self.scope(false))
	}
	async fn with_admission(
		&self,
		_outside: &mut crate::OutsideTx,
		_caller: &str,
		_share: &Share,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn ParticipantOps) -> BoxFuture<'s, Result<LocalStatus>>
				+ Send,
		>,
	) -> Result<Option<LocalStatus>> {
		self.event("admission")?;
		let (deny, admitted) = {
			let state = self.0.lock().unwrap();
			(state.deny_admission, state.admitted)
		};
		if deny {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if !admitted {
			return Ok(None);
		}
		let mut scope = Box::new(Scope {
			adapter: self.clone(),
			working: self.0.lock().unwrap().persisted.clone(),
			admitted: true,
			finished: false,
		});
		let result = work(scope.as_mut()).await;
		scope.finish(result).await.map(Some)
	}
	async fn pending(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn PendingParticipants>> {
		self.event("pending")?;
		let rows = self
			.0
			.lock()
			.unwrap()
			.persisted
			.row
			.iter()
			.cloned()
			.collect();
		Ok(Box::new(Pending {
			adapter: self.clone(),
			rows,
		}))
	}
	async fn fault(&self, _id: Uuid, point: &str) -> Result<()> {
		self.event(point)
	}
	fn wake(&self) {
		self.0.lock().unwrap().log.push("wake".into());
	}
}

fn unexpected<T>() -> Result<T> {
	Err(Error::Internal(
		"unexpected coordinator write or participant dispatch".into(),
	))
}
#[async_trait]
impl CoordinatorRepository for Adapter {
	fn node_id(&self) -> &str {
		"aidash://home/airy-hawk-2lu4as22"
	}
	fn now(&self) -> DateTime<Utc> {
		"2030-01-01T00:00:00Z".parse().unwrap()
	}
	async fn status(&self, _outside: &mut crate::OutsideTx, _id: Uuid) -> Result<Status> {
		self.event("proof")?;
		Ok(self.0.lock().unwrap().proof.clone())
	}
	async fn votes(&self, _outside: &mut crate::OutsideTx, _id: Uuid) -> Result<Vec<Vote>> {
		unexpected()
	}
	async fn transition(
		&self,
		_outside: &mut crate::OutsideTx,
		_id: Uuid,
		_change: CoordinatorTransition,
		_detail: &str,
	) -> Result<()> {
		unexpected()
	}
	async fn acquire_recovery(
		&self,
		_outside: &mut crate::OutsideTx,
		_id: Uuid,
	) -> Result<Box<dyn RecoveryScope>> {
		unexpected()
	}
	async fn recovery_batch(
		&self,
		_outside: &mut crate::OutsideTx,
		_aborted: bool,
	) -> Result<Box<dyn RecoveryBatch>> {
		unexpected()
	}
	async fn issue_authority(
		&self,
		_outside: &mut crate::OutsideTx,
		_state: &Status,
		_node: &str,
	) -> Result<()> {
		unexpected()
	}
	async fn settle_authority(
		&self,
		_outside: &mut crate::OutsideTx,
		_id: Uuid,
		_node: &str,
		_phase: aidash_domain::transactions::coordination::ParticipantPhase,
	) -> Result<()> {
		unexpected()
	}
	async fn scoped(&self, _outside: &mut crate::OutsideTx, _id: Uuid) -> Result<bool> {
		unexpected()
	}
	async fn fault(&self, _id: Uuid, _point: &str) -> Result<()> {
		unexpected()
	}
}
#[async_trait]
impl ParticipantTransport for Adapter {
	async fn decision(&self, _outside: &mut crate::OutsideTx, _share: &Share) -> Result<Decision> {
		self.event("proof")?;
		Ok(self.0.lock().unwrap().proof.decision())
	}
	async fn send(
		&self,
		_outside: &mut crate::OutsideTx,
		_share: &Share,
		_node: &str,
		_operation: ParticipantOperation,
	) -> Result<LocalStatus> {
		unexpected()
	}
}

#[rstest]
#[tokio::test]
async fn existing_reservation_survives_live_grant_revocation(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "RESERVED");
	adapter.0.lock().unwrap().deny_admission = true;
	let result = crate::OutsideTx::test_root(async |outside| {
		adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await
	})
	.await
	.unwrap();
	assert_eq!(result.phase.as_str(), "RESERVED");
	assert_eq!(adapter.log(), ["begin", "lock", "commit"]);
}

#[rstest]
#[tokio::test]
async fn new_reservation_requires_live_admission_after_rolling_back_its_probe(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.0.lock().unwrap().deny_admission = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		adapter.log(),
		["begin", "lock", "rollback.probe", "admission"]
	);
	assert_eq!(adapter.0.lock().unwrap().persisted.row, None);
}

#[rstest]
#[case("2029-12-31T23:59:59Z")]
#[case("2030-01-01T01:00:02Z")]
#[tokio::test]
async fn new_reservation_rejects_expired_or_overlong_deadlines(
	mut manifest: Manifest,
	#[case] deadline: &str,
) {
	manifest.deadline = deadline.parse().unwrap();
	let adapter = Adapter::new(&manifest);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await,
		Err(Error::Invalid(_))
	));
	let state = adapter.0.lock().unwrap();
	assert!(state.persisted.row.is_none());
	assert!(state.persisted.gate.is_none());
}

#[rstest]
#[tokio::test]
async fn new_reservation_rechecks_its_deadline_after_waiting_for_the_gate(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.0.lock().unwrap().gate_wait = TimeDelta::hours(2);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await,
		Err(Error::Invalid(_))
	));
	let state = adapter.0.lock().unwrap();
	assert!(state.log.contains(&"gate".into()));
	assert!(!state.log.contains(&"insert:RESERVED".into()));
	assert!(state.persisted.row.is_none());
	assert!(state.persisted.gate.is_none());
}

#[rstest]
#[tokio::test]
async fn prepare_rechecks_its_deadline_after_waiting_for_the_gate(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "RESERVED");
	adapter.0.lock().unwrap().gate_wait = TimeDelta::hours(2);
	let result = crate::OutsideTx::test_root(async |outside| {
		adapter
			.participant()
			.prepare(outside, &manifest.coordinator, &share(&manifest))
			.await
	})
	.await
	.unwrap();
	assert_eq!(result.phase.as_str(), "ABORTED");
	let state = adapter.0.lock().unwrap();
	assert!(!state.log.contains(&"validate_mutations".into()));
	assert_eq!(state.persisted.gate, None);
	assert_eq!(
		state.persisted.row.as_ref().unwrap().phase.as_str(),
		"ABORTED"
	);
}

#[rstest]
#[tokio::test]
async fn abandoned_reserved_participant_releases_gate_and_keeps_abort_tombstone(
	mut manifest: Manifest,
) {
	manifest.deadline = "2029-12-31T23:59:59Z".parse().unwrap();
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "RESERVED");
	let participant = adapter.participant();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| participant.recover_once(outside).await)
			.await
			.unwrap(),
		1
	);
	assert_eq!(adapter.0.lock().unwrap().persisted.gate, None);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| participant
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await
		.unwrap()
		.phase
		.as_str(),
		"ABORTED"
	);
}

#[rstest]
#[tokio::test]
async fn expired_prepared_participant_retains_its_durable_obligation(mut manifest: Manifest) {
	manifest.deadline = "2029-12-31T23:59:59Z".parse().unwrap();
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "PREPARED");
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.recover_once(outside)
			.await)
		.await
		.unwrap(),
		0
	);
	let state = adapter.0.lock().unwrap();
	assert_eq!(state.persisted.gate, Some(manifest.id));
	assert_eq!(
		state.persisted.row.as_ref().unwrap().phase.as_str(),
		"PREPARED"
	);
}

#[rstest]
#[case::standalone(false)]
#[case::admitted(true)]
#[tokio::test]
async fn failed_reservation_never_publishes_a_barrier_or_row(
	manifest: Manifest,
	#[case] admitted: bool,
) {
	let adapter = Adapter::new(&manifest);
	{
		let mut state = adapter.0.lock().unwrap();
		state.admitted = admitted;
		state.failure = Some("participant.reserve.before".into());
	}
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|adapter.participant().reserve(outside,&manifest.coordinator, &share(&manifest)).await).await, Err(Error::Internal(message)) if message == "participant.reserve.before")
	);
	let state = adapter.0.lock().unwrap();
	assert_eq!(state.persisted.row, None);
	assert_eq!(state.persisted.gate, None);
	assert_eq!(state.log.last().map(String::as_str), Some("rollback.drop"));
}

#[rstest]
#[case::standalone(false)]
#[case::admitted(true)]
#[tokio::test]
async fn admitted_failure_retains_authority_settlement_before_rollback(
	manifest: Manifest,
	#[case] admitted: bool,
) {
	let adapter = Adapter::new(&manifest);
	{
		let mut state = adapter.0.lock().unwrap();
		state.admitted = admitted;
		state.persisted.gate = Some(Uuid::from_u128(99));
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await,
		Err(Error::TransactionPending)
	));
	let log = adapter.log();
	assert_eq!(log.contains(&"authority_failure".into()), admitted);
	assert_eq!(log.contains(&"participant.reserve.before".into()), admitted);
	assert_eq!(adapter.0.lock().unwrap().persisted.row, None);
}

#[rstest]
#[case::valid(false)]
#[case::invalid(true)]
#[tokio::test]
async fn prepare_validates_without_applying_mutations(manifest: Manifest, #[case] fails: bool) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "RESERVED");
	if fails {
		adapter.0.lock().unwrap().failure = Some("validate_mutations".into());
	}
	let result = crate::OutsideTx::test_root(async |outside| {
		adapter
			.participant()
			.prepare(outside, &manifest.coordinator, &share(&manifest))
			.await
	})
	.await;
	let state = adapter.0.lock().unwrap();
	assert_eq!(state.persisted.applied, 0);
	assert_eq!(
		state.persisted.row.as_ref().unwrap().phase.as_str(),
		if fails { "RESERVED" } else { "PREPARED" }
	);
	if fails {
		assert!(matches!(result, Err(Error::Internal(message)) if message == "validate_mutations"));
	} else {
		assert_eq!(result.unwrap().phase.as_str(), "PREPARED");
	}
}

#[rstest]
#[tokio::test]
async fn apply_and_visibility_release_are_separate_idempotent_commits(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "PREPARED");
	adapter.0.lock().unwrap().proof.decision = Some("COMMIT".into());
	let participant = adapter.participant();
	for _ in 0..2 {
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| participant
				.finish(outside, &manifest.coordinator, &share(&manifest))
				.await)
			.await
			.unwrap()
			.phase
			.as_str(),
			"APPLIED"
		);
	}
	{
		let mut state = adapter.0.lock().unwrap();
		assert_eq!(state.persisted.applied, 1);
		assert_eq!(state.persisted.gate, Some(manifest.id));
		state.proof.visible = true;
	}
	for _ in 0..2 {
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| participant
				.finish(outside, &manifest.coordinator, &share(&manifest))
				.await)
			.await
			.unwrap()
			.phase
			.as_str(),
			"COMMITTED"
		);
	}
	let state = adapter.0.lock().unwrap();
	assert_eq!(state.persisted.applied, 1);
	assert_eq!(state.persisted.gate, None);
	assert_eq!(
		state
			.log
			.iter()
			.filter(|event| *event == "release_gate:true")
			.count(),
		1
	);
}

#[rstest]
#[tokio::test]
async fn abort_tombstone_prevents_a_delayed_reservation(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.0.lock().unwrap().proof.decision = Some("ABORT".into());
	let participant = adapter.participant();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| participant
			.finish(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await
		.unwrap()
		.phase
		.as_str(),
		"ABORTED"
	);
	adapter.0.lock().unwrap().deny_admission = true;
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| participant
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await)
		.await
		.unwrap()
		.phase
		.as_str(),
		"ABORTED"
	);
	assert_eq!(adapter.0.lock().unwrap().persisted.gate, None);
	assert!(!adapter.log().contains(&"admission".into()));
}

#[rstest]
#[case::applied("APPLIED")]
#[case::committed("COMMITTED")]
#[tokio::test]
async fn durable_commit_cannot_be_aborted(manifest: Manifest, #[case] phase: &str) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, phase);
	adapter.0.lock().unwrap().proof.decision = Some("ABORT".into());
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|adapter.participant().finish(outside,&manifest.coordinator, &share(&manifest)).await).await, Err(Error::Conflict(message)) if message == "commit cannot be aborted")
	);
	assert_eq!(
		adapter
			.0
			.lock()
			.unwrap()
			.persisted
			.row
			.as_ref()
			.unwrap()
			.phase
			.as_str(),
		phase
	);
	assert!(!adapter.log().contains(&"release_gate:false".into()));
}

#[rstest]
#[case::before_commit("participant.apply.before", 0, "PREPARED")]
#[case::after_commit("participant.apply.after", 1, "APPLIED")]
#[tokio::test]
async fn apply_faults_preserve_the_durable_commit_boundary(
	manifest: Manifest,
	#[case] point: &str,
	#[case] applied: usize,
	#[case] phase: &str,
) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "PREPARED");
	{
		let mut state = adapter.0.lock().unwrap();
		state.proof.decision = Some("COMMIT".into());
		state.failure = Some(point.into());
	}
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|adapter.participant().finish(outside,&manifest.coordinator, &share(&manifest)).await).await, Err(Error::Internal(message)) if message == point)
	);
	let state = adapter.0.lock().unwrap();
	assert_eq!(state.persisted.applied, applied);
	assert_eq!(state.persisted.row.as_ref().unwrap().phase.as_str(), phase);
	assert_eq!(state.persisted.gate, Some(manifest.id));
	assert!(!state.log.contains(&"wake".into()));
}

#[rstest]
#[case::pending(false)]
#[case::unavailable(true)]
#[tokio::test]
async fn unavailable_or_missing_decision_cannot_release_the_barrier(
	manifest: Manifest,
	#[case] unavailable: bool,
) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "PREPARED");
	if unavailable {
		adapter.0.lock().unwrap().failure = Some("proof".into());
	}
	let result = crate::OutsideTx::test_root(async |outside| {
		adapter
			.participant()
			.finish(outside, &manifest.coordinator, &share(&manifest))
			.await
	})
	.await;
	if unavailable {
		assert!(matches!(result, Err(Error::Internal(message)) if message == "proof"));
	} else {
		assert!(matches!(result, Err(Error::TransactionPending)));
	}
	assert_eq!(adapter.log(), ["proof"]);
	assert_eq!(adapter.0.lock().unwrap().persisted.gate, Some(manifest.id));
}

#[rstest]
#[case::coordinators_own_work(None)]
#[case::inbound(Some(HOME))]
#[tokio::test]
async fn sender_must_be_the_named_coordinator_before_any_persistence(
	manifest: Manifest,
	#[case] receiver: Option<&'static str>,
) {
	let mut adapter = Adapter::new(&manifest);
	adapter.1 = receiver;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(
				outside,
				"aidash://other/airy-hawk-2lu4as22",
				&share(&manifest)
			)
			.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(adapter.log(), Vec::<String>::new());
}

#[rstest]
#[tokio::test]
async fn recovery_rechecks_the_durable_decision_before_finalization(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	adapter.existing(&manifest, "PREPARED");
	adapter.0.lock().unwrap().proof.decision = Some("COMMIT".into());
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.recover_once(outside)
			.await)
		.await
		.unwrap(),
		1
	);
	let log = adapter.log();
	assert_eq!(log.iter().filter(|event| *event == "proof").count(), 2);
	assert_eq!(log.last().map(String::as_str), Some("pending.drop"));
	assert_eq!(
		adapter
			.0
			.lock()
			.unwrap()
			.persisted
			.row
			.as_ref()
			.unwrap()
			.phase
			.as_str(),
		"APPLIED"
	);
}

/// A participant holds only its own part: a share whose part is another
/// Node's is refused before any persistence.
#[rstest]
#[case::coordinators_own_work(None)]
#[case::inbound(Some(HOME))]
#[tokio::test]
async fn a_share_whose_part_is_for_another_node_is_refused(
	mut manifest: Manifest,
	#[case] receiver: Option<&'static str>,
) {
	manifest.participants.push(Node {
		node_id: PEER.into(),
		mutations: vec![Mutation::ThreadTitle {
			thread_id: Uuid::from_u128(3),
			expected_revision: 0,
			title: "Title".into(),
		}],
	});
	let mut adapter = Adapter::new(&manifest);
	adapter.1 = receiver;
	let other = manifest.share(SEED, PEER).unwrap();
	let participant = adapter.participant();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| participant
			.reserve(outside, &manifest.coordinator, &other)
			.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| participant
			.prepare(outside, &manifest.coordinator, &other)
			.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| participant
			.finish(outside, &manifest.coordinator, &other)
			.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(adapter.log(), Vec::<String>::new());
}

/// A part that does not match its own seal is refused before any persistence.
#[rstest]
#[tokio::test]
async fn a_part_that_does_not_match_its_seal_is_refused(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	let mut forged = share(&manifest);
	forged.part.mutations = vec![Mutation::ThreadTitle {
		thread_id: Uuid::from_u128(5),
		expected_revision: 0,
		title: "Other".into(),
	}];
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &forged)
			.await)
		.await,
		Err(Error::Domain(aidash_domain::Error::Conflict(_)))
	));
	assert_eq!(adapter.log(), Vec::<String>::new());
}

/// The participant stores its share, never the manifest.
#[rstest]
#[tokio::test]
async fn a_reservation_stores_the_share(manifest: Manifest) {
	let adapter = Adapter::new(&manifest);
	let stored = crate::OutsideTx::test_root(async |outside| {
		adapter
			.participant()
			.reserve(outside, &manifest.coordinator, &share(&manifest))
			.await
	})
	.await
	.unwrap();
	assert_eq!(stored.manifest, json!(share(&manifest)));
	assert_eq!(stored.digest, manifest.sealed_digest(SEED).unwrap());
}
