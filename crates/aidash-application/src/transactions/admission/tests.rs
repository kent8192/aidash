use super::*;
use crate::ports::transactions::admission::OwnedAdmissionScope;
use aidash_domain::ForbiddenReason;
use aidash_domain::transactions::{Isolation, Mutation, Participant};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rstest::{fixture, rstest};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[fixture]
fn manifest() -> Manifest {
	Manifest {
		id: Uuid::from_u128(1),
		coordinator: "aidash://home/airy-hawk-2lu4as22".into(),
		isolation: Isolation::Serializable,
		deadline: "2030-01-01T01:00:00Z".parse().unwrap(),
		participants: [
			"aidash://home/airy-hawk-2lu4as22",
			"aidash://peer/airy-hawk-2lu4as22",
		]
		.into_iter()
		.map(|node| Participant {
			node_id: node.into(),
			mutations: vec![Mutation::ThreadTitle {
				thread_id: Uuid::from_u128(2),
				expected_revision: 0,
				title: "Title".into(),
			}],
		})
		.collect(),
	}
}

#[fixture]
fn origin() -> Origin {
	Origin {
		credential_id: Uuid::from_u128(3),
		tenant: "tenant".into(),
		subject: "owner".into(),
	}
}

const SEED: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";
/// What the scope derives for any manifest.
const DERIVED: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";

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

struct State {
	status: Option<Status>,
	origin: Option<Origin>,
	log: Vec<String>,
	trusted: bool,
	failure: Option<String>,
	/// The Tenant that holds the coordinator's Node, if it is a Node here.
	coordinator_tenant: Option<String>,
	/// The seed each admission sealed its manifest with.
	seeds: Vec<String>,
}

#[derive(Clone)]
struct Adapter(Arc<Mutex<State>>);
impl Adapter {
	fn new() -> Self {
		Self(Arc::new(Mutex::new(State {
			status: None,
			origin: None,
			log: vec![],
			trusted: true,
			failure: None,
			coordinator_tenant: Some("tenant".into()),
			seeds: vec![],
		})))
	}
	fn event(&self, event: &str) -> Result<()> {
		let mut state = self.0.lock().unwrap();
		state.log.push(event.into());
		if state.failure.as_deref() == Some(event) {
			return Err(Error::Internal(event.into()));
		}
		Ok(())
	}
	fn log(&self) -> Vec<String> {
		self.0.lock().unwrap().log.clone()
	}
}

#[async_trait]
impl AdmissionScope for Adapter {
	fn node_id(&self) -> &str {
		"aidash://home/airy-hawk-2lu4as22"
	}
	fn seed(&self, _: &Manifest) -> Result<String> {
		Ok(DERIVED.into())
	}
	fn now(&self) -> DateTime<Utc> {
		"2030-01-01T00:00:00Z".parse().unwrap()
	}
	async fn status(&mut self, _id: Uuid) -> Result<Status> {
		self.event("status")?;
		self.0
			.lock()
			.unwrap()
			.status
			.clone()
			.ok_or_else(|| Error::NotFound("transaction".into()))
	}
	async fn match_origin(&mut self, _id: Uuid, origin: Option<&Origin>) -> Result<()> {
		self.event("match_origin")?;
		if self.0.lock().unwrap().origin.as_ref() != origin {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(())
	}
	async fn node_tenant(&mut self, _node: &str) -> Result<Option<String>> {
		Ok(self.0.lock().unwrap().coordinator_tenant.clone())
	}
	async fn trusted(&mut self, _: &str, _node: &str, _origin: Option<&Origin>) -> Result<bool> {
		self.event("trusted")?;
		Ok(self.0.lock().unwrap().trusted)
	}
	async fn admit(&mut self, manifest: &Manifest, seed: &str) -> Result<Status> {
		self.event("admit")?;
		self.0.lock().unwrap().seeds.push(seed.into());
		Ok(sealed(manifest, seed))
	}
	async fn bind_origin(&mut self, _id: Uuid, origin: &Origin) -> Result<()> {
		self.event("bind_origin")?;
		self.0.lock().unwrap().origin = Some(origin.clone());
		Ok(())
	}
}

struct Owned {
	adapter: Adapter,
	committed: bool,
}
#[async_trait]
impl OwnedAdmissionScope for Owned {
	fn admission(&mut self) -> Box<dyn AdmissionScope + '_> {
		Box::new(self.adapter.clone())
	}
	async fn commit(mut self: Box<Self>) -> Result<()> {
		self.adapter.event("commit")?;
		self.committed = true;
		Ok(())
	}
}
impl Drop for Owned {
	fn drop(&mut self) {
		if !self.committed {
			self.adapter.0.lock().unwrap().log.push("rollback".into());
		}
	}
}
#[async_trait]
impl AdmissionRepository for Adapter {
	async fn begin<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
	) -> Result<Box<dyn OwnedAdmissionScope + 'o>> {
		self.event("begin")?;
		Ok(Box::new(Owned {
			adapter: self.clone(),
			committed: false,
		}))
	}
	async fn fault(&self, _id: Uuid, point: &str) -> Result<()> {
		self.event(point)
	}
	fn wake(&self) {
		self.0.lock().unwrap().log.push("wake".into());
	}
}

#[rstest]
#[case::below_minimum(999, false)]
#[case::minimum(1000, true)]
#[case::maximum(3_600_000, true)]
#[case::truncated_second(3_600_999, true)]
#[case::above_maximum(3_601_000, false)]
#[tokio::test]
async fn new_admission_preserves_deadline_second_precision_and_bounds(
	mut manifest: Manifest,
	#[case] milliseconds: i64,
	#[case] accepted: bool,
) {
	let mut adapter = Adapter::new();
	manifest.deadline = adapter.now() + Duration::milliseconds(milliseconds);
	let result = submit_in(&mut adapter, Some(SEED), &manifest, None).await;
	if accepted {
		assert_eq!(result.unwrap(), status(&manifest));
	} else {
		assert!(
			matches!(result, Err(Error::Invalid(message)) if message == "new transaction deadline must be within the next hour")
		);
		assert_eq!(adapter.log(), ["status"]);
	}
}

#[rstest]
#[tokio::test]
async fn immutable_replay_checks_origin_before_manifest_and_skips_expired_deadline(
	mut manifest: Manifest,
	origin: Origin,
) {
	let mut adapter = Adapter::new();
	manifest.deadline = adapter.now() - Duration::days(1);
	let stored = status(&manifest);
	{
		let mut state = adapter.0.lock().unwrap();
		state.status = Some(stored.clone());
		state.origin = Some(origin.clone());
		state.trusted = false;
	}
	assert_eq!(
		submit_in(&mut adapter, None, &manifest, Some(&origin))
			.await
			.unwrap(),
		stored
	);
	assert_eq!(adapter.log(), ["status", "match_origin"]);
}

#[rstest]
#[tokio::test]
async fn immutable_replay_cannot_change_the_manifest(manifest: Manifest) {
	let mut adapter = Adapter::new();
	let mut stored = status(&manifest);
	stored.manifest["deadline"] = json!("2031-01-01T00:00:00Z");
	adapter.0.lock().unwrap().status = Some(stored);
	assert!(
		matches!(submit_in(&mut adapter, None, &manifest, None).await, Err(Error::Conflict(message)) if message == "transaction ID already has another immutable manifest")
	);
	assert_eq!(adapter.log(), ["status", "match_origin"]);
}

/// The digest depends on the coordinator's seed, so a retry under another
/// seed is the same transaction when its manifest is.
#[rstest]
#[tokio::test]
async fn exact_replay_keeps_the_stored_seed_and_digest(manifest: Manifest) {
	let mut adapter = Adapter::new();
	let stored = status(&manifest);
	adapter.0.lock().unwrap().status = Some(stored.clone());
	let other = "a".repeat(64);
	assert_ne!(stored.digest, manifest.sealed_digest(&other).unwrap());
	assert_eq!(
		submit_in(&mut adapter, Some(&other), &manifest, None)
			.await
			.unwrap(),
		stored
	);
	assert_eq!(adapter.log(), ["status", "match_origin"]);
	assert!(adapter.0.lock().unwrap().seeds.is_empty());
}

#[rstest]
#[tokio::test]
async fn admission_seals_with_the_callers_seed(manifest: Manifest) {
	let mut adapter = Adapter::new();
	let stored = submit_in(&mut adapter, Some(SEED), &manifest, None)
		.await
		.unwrap();
	assert_eq!(adapter.0.lock().unwrap().seeds, [SEED]);
	assert_eq!(stored.digest, manifest.sealed_digest(SEED).unwrap());
}

#[rstest]
#[tokio::test]
async fn admission_without_a_seed_seals_with_the_scopes_seed(manifest: Manifest) {
	let adapter = Adapter::new();
	crate::OutsideTx::test_root(async |outside| submit(outside, &adapter, &manifest, None).await)
		.await
		.unwrap();
	let mut again = Adapter::new();
	submit_in(&mut again, None, &manifest, None).await.unwrap();
	assert_eq!(adapter.0.lock().unwrap().seeds, [DERIVED]);
	assert_eq!(again.0.lock().unwrap().seeds, [DERIVED]);
}

#[rstest]
#[tokio::test]
async fn replay_never_rebinds_another_origin(manifest: Manifest, origin: Origin) {
	let mut adapter = Adapter::new();
	adapter.0.lock().unwrap().status = Some(status(&manifest));
	assert!(matches!(
		submit_in(&mut adapter, None, &manifest, Some(&origin)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(adapter.log(), ["status", "match_origin"]);
	assert_eq!(adapter.0.lock().unwrap().origin, None);
}

#[rstest]
#[tokio::test]
async fn trust_precedes_admission(manifest: Manifest) {
	let mut adapter = Adapter::new();
	adapter.0.lock().unwrap().trusted = false;
	let result = submit_in(&mut adapter, None, &manifest, None).await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert_eq!(adapter.log(), ["status", "trusted"]);
}

#[rstest]
#[tokio::test]
async fn new_origin_is_bound_inside_the_same_admission_scope(manifest: Manifest, origin: Origin) {
	let mut adapter = Adapter::new();
	submit_in(&mut adapter, None, &manifest, Some(&origin))
		.await
		.unwrap();
	assert_eq!(
		adapter.log(),
		["status", "trusted", "admit", "bind_origin", "match_origin"]
	);
	assert_eq!(adapter.0.lock().unwrap().origin.as_ref(), Some(&origin));
}

#[rstest]
#[case::wrong_coordinator(false)]
#[case::invalid_manifest(true)]
#[tokio::test]
async fn invalid_submission_never_reads_storage(mut manifest: Manifest, #[case] invalid: bool) {
	let mut adapter = Adapter::new();
	if invalid {
		manifest.id = Uuid::nil();
	} else {
		manifest.coordinator = "aidash://peer/airy-hawk-2lu4as22".into();
	}
	assert!(matches!(
		submit_in(&mut adapter, None, &manifest, None).await,
		Err(Error::Invalid(_)) | Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	assert_eq!(adapter.log(), Vec::<String>::new());
}

#[rstest]
#[tokio::test]
async fn standalone_submission_commits_before_waking_workers(manifest: Manifest) {
	let adapter = Adapter::new();
	crate::OutsideTx::test_root(async |outside| submit(outside, &adapter, &manifest, None).await)
		.await
		.unwrap();
	let log = adapter.log();
	assert_eq!(
		&log[log.len() - 4..],
		&[
			"coordinator.submit.before",
			"commit",
			"coordinator.submit.after",
			"wake"
		]
	);
}

#[rstest]
#[case::before_commit("coordinator.submit.before", false)]
#[case::commit("commit", false)]
#[case::after_commit("coordinator.submit.after", true)]
#[tokio::test]
async fn failed_submission_preserves_its_commit_boundary(
	manifest: Manifest,
	#[case] point: &str,
	#[case] committed: bool,
) {
	let adapter = Adapter::new();
	adapter.0.lock().unwrap().failure = Some(point.into());
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside| submit(outside, &adapter, &manifest, None).await).await, Err(Error::Internal(message)) if message == point)
	);
	let log = adapter.log();
	assert_eq!(log.contains(&"rollback".into()), !committed);
	assert!(!log.contains(&"wake".into()));
}

#[rstest]
#[tokio::test]
async fn a_coordinator_of_another_tenant_is_refused_whatever_the_participants_are(
	manifest: Manifest,
	origin: Origin,
) {
	let mut adapter = Adapter::new();
	adapter.0.lock().unwrap().coordinator_tenant = Some("other".into());
	let result = submit_in(&mut adapter, None, &manifest, Some(&origin)).await;
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		),
		"{result:?}"
	);
	assert!(!adapter.log().contains(&"admit".to_owned()));
}

#[rstest]
#[tokio::test]
async fn a_coordinator_that_is_no_node_of_this_deployment_is_refused(
	manifest: Manifest,
	origin: Origin,
) {
	let mut adapter = Adapter::new();
	adapter.0.lock().unwrap().coordinator_tenant = None;
	for origin in [None, Some(&origin)] {
		let result = submit_in(&mut adapter, None, &manifest, origin).await;
		assert!(
			matches!(result, Err(Error::Invalid(message)) if message == "submit to the named coordinator")
		);
	}
}

/// A manifest at its own size limit still yields shares beyond it, because each
/// share repeats the header and every seal. Admission refuses it rather than
/// commit a transaction no participant could reserve.
#[rstest]
#[tokio::test]
async fn a_manifest_whose_share_exceeds_the_limit_is_refused_before_admission(
	mut manifest: Manifest,
) {
	use aidash_domain::transactions::MAX_JSON_BYTES;
	let title = |manifest: &mut Manifest, len: usize| {
		manifest.participants[0].mutations = vec![Mutation::ThreadTitle {
			thread_id: Uuid::from_u128(2),
			expected_revision: 0,
			title: "a".repeat(len),
		}];
	};
	title(&mut manifest, 1);
	let base = serde_json::to_vec(&manifest).unwrap().len();
	title(&mut manifest, 1 + MAX_JSON_BYTES - base);
	assert_eq!(serde_json::to_vec(&manifest).unwrap().len(), MAX_JSON_BYTES);
	crate::transactions::validate(&manifest).unwrap();
	for seed in [Some(SEED), None] {
		let mut adapter = Adapter::new();
		let result = submit_in(&mut adapter, seed, &manifest, None).await;
		assert!(
			matches!(
				&result,
				Err(Error::Domain(aidash_domain::Error::Invalid(message)))
					if message == "a share must stay within 512 KiB"
			),
			"{result:?}"
		);
		assert!(!adapter.log().contains(&"admit".to_owned()));
		assert!(adapter.0.lock().unwrap().seeds.is_empty());
	}
}
