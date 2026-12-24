use super::*;
use aidash_domain::ForbiddenReason;
use std::collections::BTreeMap;
use tokio::sync::Mutex;

#[derive(Clone, Default)]
struct Data {
	rows: BTreeMap<Uuid, TenantSecret>,
	/// The next save is refused, as when its author lost the authority.
	refuse_save: bool,
	/// Another worker took the claim over: the current holder's reads fail.
	claim_lost: bool,
	events: Vec<(String, i64)>,
}
#[derive(Clone, Default)]
struct Repo(Arc<Mutex<Data>>);
#[async_trait]
impl Repository for Repo {
	async fn named(&self, tenant: &str, name: &str) -> Result<Option<TenantSecret>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.find(|r| {
				r.tenant == tenant
					&& r.name == name
					&& r.owner.is_none()
					&& r.state != State::Deleted
			})
			.cloned())
	}
	async fn by_id(&self, _tenant: &str, id: Uuid) -> Result<Option<TenantSecret>> {
		Ok(self.0.lock().await.rows.get(&id).cloned())
	}
	async fn list(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|r| r.tenant == tenant && r.state != State::Deleted)
			.cloned()
			.collect())
	}
	async fn acquire_claim(&self, _tenant: &str, _lease_seconds: i64) -> Result<ClaimOutcome> {
		Ok(ClaimOutcome::Acquired(Claim {
			owner_token: Uuid::new_v4(),
			generation: 1,
		}))
	}
	async fn release_claim(&self, _tenant: &str, _claim: Claim) -> Result<()> {
		Ok(())
	}
	async fn owned_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		owner: Option<&str>,
		name: &str,
	) -> Result<Option<TenantSecret>> {
		self.owned(tenant, owner, name).await
	}
	async fn by_id_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		id: Uuid,
	) -> Result<Option<TenantSecret>> {
		if self.0.lock().await.claim_lost {
			return Err(Error::Conflict("claim lost".into()));
		}
		self.by_id(tenant, id).await
	}
	async fn insert_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		max_per_tenant: usize,
		value: &TenantSecret,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		let count = data
			.rows
			.values()
			.filter(|r| r.tenant == tenant && r.state != State::Deleted)
			.count();
		if count >= max_per_tenant {
			return Err(Error::Conflict("Tenant Secret quota reached".into()));
		}
		data.rows.insert(value.id, value.clone());
		Ok(())
	}
	async fn save_fenced(
		&self,
		_tenant: &str,
		_claim: Claim,
		expected_revision: i64,
		value: &TenantSecret,
		event: &str,
		_actor: &str,
		_setting_request: Option<(Uuid, &str)>,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		if std::mem::take(&mut data.refuse_save) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let existing = data
			.rows
			.get(&value.id)
			.ok_or_else(|| Error::NotFound("Tenant Secret".into()))?;
		if existing.revision != expected_revision {
			return Err(Error::Conflict("stale Tenant Secret revision".into()));
		}
		data.rows.insert(value.id, value.clone());
		data.events.push((event.into(), value.revision));
		Ok(())
	}
	async fn remove_fenced(&self, _tenant: &str, _claim: Claim, id: Uuid) -> Result<()> {
		self.0.lock().await.rows.remove(&id);
		Ok(())
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<TenantSecret>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|r| {
				(r.state != State::Deleted || r.pinned_version.is_some())
					&& after.is_none_or(|id| r.id > id)
			})
			.take(limit)
			.cloned()
			.collect())
	}
	async fn all(&self, tenant: &str) -> Result<Vec<TenantSecret>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|r| r.tenant == tenant)
			.cloned()
			.collect())
	}
}

type SecretVersions = BTreeMap<String, BTreeMap<String, (String, &'static str)>>;
type SealedHosts = BTreeMap<String, BTreeMap<String, Vec<String>>>;

#[derive(Clone, Default)]
struct FakeStore {
	/// While the Store is listed next, the claim is taken over and a newer
	/// version is stored and pinned in this repository.
	overtaking: Arc<Mutex<Option<Repo>>>,
	/// resource -> version -> (value, state)
	state: Arc<Mutex<SecretVersions>>,
	/// What each version sealed: resource -> version -> hosts.
	sealed_hosts: Arc<Mutex<SealedHosts>>,
	refuse_secrets: bool,
	/// Whether this Store seals the hosts with the value (ADR 0096).
	seals: bool,
}
#[async_trait]
impl Store for FakeStore {
	fn resource(&self, id: Uuid) -> String {
		format!("fake/provider/{id}")
	}
	async fn create(&self, _outside: &mut crate::OutsideTx, _: &str, _: Uuid) -> Result<()> {
		unreachable!("Tenant Secrets never use the Provider Credential namespace")
	}
	async fn add_version(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		let mut state = self.state.lock().await;
		let versions = state.get_mut(resource).unwrap();
		let name = format!("{resource}/versions/{}", versions.len() + 1);
		versions.insert(name.clone(), (key.expose_secret().to_owned(), "enabled"));
		Ok(name)
	}
	async fn versions(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		if let Some(repo) = self.overtaking.lock().await.take() {
			let value = SecretString::from("newest-secret-value".to_owned());
			let version = crate::OutsideTx::test_root(async |outside| {
				self.add_version(outside, "alpha", resource, &value).await
			})
			.await?;
			let mut data = repo.0.lock().await;
			data.claim_lost = true;
			for row in data.rows.values_mut() {
				if row.secret_resource == resource {
					row.pinned_version = Some(version.clone());
					row.revision += 1;
				}
			}
		}
		Ok(self
			.state
			.lock()
			.await
			.get(resource)
			.map(|v| v.keys().cloned().collect())
			.unwrap_or_default())
	}
	async fn disable(&self, _outside: &mut crate::OutsideTx, _: &str, version: &str) -> Result<()> {
		for versions in self.state.lock().await.values_mut() {
			if let Some(v) = versions.get_mut(version) {
				v.1 = "disabled";
			}
		}
		Ok(())
	}
	async fn destroy(&self, _outside: &mut crate::OutsideTx, _: &str, version: &str) -> Result<()> {
		for versions in self.state.lock().await.values_mut() {
			if let Some(v) = versions.get_mut(version) {
				v.0.clear();
				v.1 = "destroyed";
			}
		}
		Ok(())
	}
	async fn delete(&self, _outside: &mut crate::OutsideTx, _: &str, resource: &str) -> Result<()> {
		self.state.lock().await.remove(resource);
		Ok(())
	}
	async fn create_secret(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		id: Uuid,
	) -> Result<()> {
		if self.refuse_secrets {
			return Err(Error::Invalid(
				"this Secret Store does not hold Tenant Secrets".into(),
			));
		}
		self.state
			.lock()
			.await
			.insert(self.secret_resource(id), BTreeMap::new());
		Ok(())
	}
	fn seals_secret_hosts(&self) -> bool {
		self.seals
	}
	async fn add_secret_version(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		resource: &str,
		hosts: &[String],
		value: &SecretString,
	) -> Result<String> {
		if !self.seals {
			return self.add_version(outside, tenant, resource, value).await;
		}
		let sealed = aidash_capability::tenant_secret::sealed::seal(hosts, value.expose_secret())
			.map_err(|_| Error::Invalid("invalid Tenant Secret hosts".into()))?;
		let payload = SecretString::from(String::from_utf8_lossy(&sealed).into_owned());
		let version = self
			.add_version(outside, tenant, resource, &payload)
			.await?;
		self.sealed_hosts
			.lock()
			.await
			.entry(resource.to_owned())
			.or_default()
			.insert(version.clone(), hosts.to_vec());
		Ok(version)
	}
}
#[async_trait]
impl KeyMaterialReader for FakeStore {
	async fn read(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_isolated(tenant, resource, version).await
	}
	async fn read_isolated(&self, _: &str, resource: &str, version: &str) -> Result<SecretString> {
		match self
			.state
			.lock()
			.await
			.get(resource)
			.and_then(|v| v.get(version))
		{
			Some((value, "enabled")) => Ok(SecretString::from(value.clone())),
			_ => Err(Error::Invalid("cannot read the pinned version".into())),
		}
	}
}

fn service_with(store: FakeStore) -> (Service, Repo, FakeStore) {
	let repo = Repo::default();
	(
		Service {
			repository: Arc::new(repo.clone()),
			store: Arc::new(store.clone()),
			reader: Some(Arc::new(store.clone())),
			calls: None,
			fingerprint_key: Some("test-fingerprint-root-key".into()),
			max_per_tenant: 2,
		},
		repo,
		store,
	)
}

#[derive(Clone, Default)]
struct RecordedGrant(Arc<Mutex<Vec<SecretCallGrant>>>);
struct FakeCalls(RecordedGrant);
#[async_trait]
impl SecretCalls for FakeCalls {
	async fn route(&self, grant: SecretCallGrant) -> Result<SecretRoute> {
		self.0.0.lock().await.push(grant);
		Ok(SecretRoute {
			base: Url::parse("https://broker.example/v1/forward").unwrap(),
			token: "canary-capability-token".into(),
		})
	}
}

fn service_with_calls(store: FakeStore) -> (Service, RecordedGrant, FakeStore) {
	let repo = Repo::default();
	let grants = RecordedGrant::default();
	(
		Service {
			repository: Arc::new(repo),
			store: Arc::new(store.clone()),
			// A brokered Store is write-only: this reader must never be called.
			reader: None,
			calls: Some(Arc::new(FakeCalls(grants.clone()))),
			fingerprint_key: Some("test-fingerprint-root-key".into()),
			max_per_tenant: 2,
		},
		grants,
		store,
	)
}
fn service() -> (Service, Repo, FakeStore) {
	service_with(FakeStore::default())
}
fn put(value: Option<&str>, hosts: Option<&[&str]>, expected: i64) -> Put {
	Put {
		expected_revision: expected,
		value: value.map(|v| SecretString::from(v.to_owned())),
		hosts: hosts.map(|h| h.iter().map(|h| (*h).to_owned()).collect()),
	}
}
fn invalid<T>(result: &Result<T>) -> bool {
	matches!(
		result,
		Err(Error::Invalid(_) | Error::Domain(aidash_domain::Error::Invalid(_)))
	)
}
fn conflict<T>(result: &Result<T>) -> bool {
	matches!(
		result,
		Err(Error::Conflict(_) | Error::Domain(aidash_domain::Error::Conflict(_)))
	)
}
const ENDPOINT: &str = "https://api.example.com/tool";

#[tokio::test]
async fn a_stored_secret_shows_only_a_fingerprint_and_last_four_and_resolves_to_its_hosts() {
	let (s, _, _) = service();
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(
				Some("super-secret-value-1234"),
				Some(&["API.example.com"]),
				0,
			),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(created.last4, "1234");
	assert_eq!(created.hosts, ["api.example.com"]);
	assert_eq!(created.revision, 2);
	let shown = serde_json::to_string(&created).unwrap();
	assert!(!shown.contains("super-secret-value"), "{shown}");
	let value = s.resolve_value("alpha", "search", ENDPOINT).await.unwrap();
	assert_eq!(value.expose_secret(), "super-secret-value-1234");
	// Another host, another Tenant and a missing name all fail the same way.
	for (tenant, name, endpoint) in [
		("alpha", "search", "https://evil.example/tool"),
		("beta", "search", ENDPOINT),
		("alpha", "other", ENDPOINT),
	] {
		assert!(matches!(
			s.resolve_value(tenant, name, endpoint).await,
			Err(Error::Invalid(m)) if m == UNAVAILABLE
		));
	}
}

#[tokio::test]
async fn replacing_the_value_keeps_the_name_and_disables_the_old_version() {
	let (s, _, store) = service();
	let first = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("first-value-aaaa"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let second = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("second-value-bbbb"), None, first.revision),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(second.id, first.id);
	assert_eq!(second.last4, "bbbb");
	assert_ne!(second.fingerprint, first.fingerprint);
	assert_eq!(
		s.resolve_value("alpha", "search", ENDPOINT)
			.await
			.unwrap()
			.expose_secret(),
		"second-value-bbbb"
	);
	let state = store.state.lock().await;
	let versions = state.get(&store.secret_resource(first.id)).unwrap();
	assert_eq!(versions.len(), 2);
	assert_eq!(versions.values().filter(|v| v.1 == "enabled").count(), 1);
	drop(state);
	// A stale revision is refused and a no-op request is invalid.
	let stale = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("third-value-cccc"), None, first.revision),
			"actor",
		)
		.await
	})
	.await;
	assert!(conflict(&stale), "{stale:?}");
	assert!(invalid(
		&crate::OutsideTx::test_root(async |outside| s
			.put(
				outside,
				"alpha",
				"search",
				put(None, None, second.revision),
				"actor"
			)
			.await)
		.await
	));
}

/// A refused value is destroyed: the replacement's version, or the whole
/// resource of a secret that was never created.
#[rstest::rstest]
#[case::replaced(true)]
#[case::created(false)]
#[tokio::test]
async fn a_refused_value_is_destroyed(#[case] exists: bool) {
	let (s, repo, store) = service();
	let mut revision = 0;
	if exists {
		revision = crate::OutsideTx::test_root(async |outside| {
			s.put(
				outside,
				"alpha",
				"search",
				put(Some("first-value-aaaa"), Some(&["api.example.com"]), 0),
				"actor",
			)
			.await
		})
		.await
		.unwrap()
		.revision;
	}
	repo.0.lock().await.refuse_save = true;
	let refused = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(
				Some("second-value-bbbb"),
				Some(&["api.example.com"]),
				revision,
			),
			"actor",
		)
		.await
	})
	.await;
	assert!(
		matches!(
			refused,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		),
		"{refused:?}"
	);
	let state = store.state.lock().await;
	assert_eq!(state.len(), usize::from(exists));
	assert!(
		state
			.values()
			.flat_map(|versions| versions.values())
			.all(|(value, _)| !value.contains("second-value-bbbb"))
	);
	assert_eq!(
		state
			.values()
			.flat_map(|versions| versions.values())
			.filter(|(_, state)| *state == "enabled")
			.count(),
		usize::from(exists)
	);
}

#[tokio::test]
async fn changing_hosts_takes_effect_at_the_next_resolution() {
	let (s, _, _) = service();
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(None, Some(&["other.example"]), created.revision),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert!(s.resolve_value("alpha", "search", ENDPOINT).await.is_err());
	assert_eq!(
		s.hosts("alpha", "search").await.unwrap().unwrap(),
		["other.example"]
	);
}

#[tokio::test]
async fn deleting_makes_calls_fail_destroys_the_value_and_frees_the_name() {
	let (s, repo, store) = service();
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.delete(outside, "alpha", "search", created.revision, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(matches!(
		s.resolve_value("alpha", "search", ENDPOINT).await,
		Err(Error::Invalid(m)) if m == UNAVAILABLE
	));
	assert!(
		store.state.lock().await.is_empty(),
		"the value is destroyed"
	);
	assert!(
		repo.0
			.lock()
			.await
			.rows
			.values()
			.all(|r| r.pinned_version.is_none())
	);
	assert!(s.hosts("alpha", "search").await.unwrap().is_none());
	// The name can be used again.
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("again-5678"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(s.list("alpha").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_new_secret_needs_a_value_hosts_a_valid_name_and_room() {
	let (s, _, _) = service();
	for (name, input) in [
		("search", put(None, Some(&["a.example"]), 0)),
		("search", put(Some("value-1234"), None, 0)),
		(
			"search",
			put(Some("value-1234"), Some(&["https://a.example"]), 0),
		),
		("Search", put(Some("value-1234"), Some(&["a.example"]), 0)),
		("search", put(Some(""), Some(&["a.example"]), 0)),
		("search", put(Some(" padded "), Some(&["a.example"]), 0)),
	] {
		let result = crate::OutsideTx::test_root(async |outside| {
			s.put(outside, "alpha", name, input, "actor").await
		})
		.await;
		assert!(invalid(&result), "{name}: {result:?}");
	}
	assert!(conflict(
		&crate::OutsideTx::test_root(async |outside| s
			.put(
				outside,
				"alpha",
				"search",
				put(Some("value-1234"), Some(&["a.example"]), 3),
				"actor"
			)
			.await)
		.await
	));
	for name in ["one", "two"] {
		crate::OutsideTx::test_root(async |outside| {
			s.put(
				outside,
				"alpha",
				name,
				put(Some("value-1234"), Some(&["a.example"]), 0),
				"actor",
			)
			.await
		})
		.await
		.unwrap();
	}
	assert!(conflict(
		&crate::OutsideTx::test_root(async |outside| s
			.put(
				outside,
				"alpha",
				"three",
				put(Some("value-1234"), Some(&["a.example"]), 0),
				"actor"
			)
			.await)
		.await
	));
}

#[tokio::test]
async fn fingerprints_differ_between_tenants_and_events_carry_no_value() {
	let (s, repo, _) = service();
	let a = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("same-value-1234"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let b = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"beta",
			"search",
			put(Some("same-value-1234"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_ne!(a.fingerprint, b.fingerprint);
	assert_eq!(repo.0.lock().await.events.len(), 2);
}

#[tokio::test]
async fn a_store_that_cannot_hold_tenant_secrets_refuses_and_leaves_nothing_usable() {
	let (s, repo, _) = service_with(FakeStore {
		refuse_secrets: true,
		..Default::default()
	});
	let result = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("value-1234"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await;
	assert!(matches!(result, Err(Error::Invalid(_))));
	assert!(s.resolve_value("alpha", "search", ENDPOINT).await.is_err());
	// The unfinished row expires and is cleaned up by reconciliation.
	{
		let mut data = repo.0.lock().await;
		for row in data.rows.values_mut() {
			row.created_at = Utc::now() - Duration::minutes(10);
		}
	}
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
			.await
			.unwrap(),
		1
	);
	assert!(s.list("alpha").await.unwrap().is_empty());
}

#[tokio::test]
async fn reconciliation_finishes_an_interrupted_delete_and_purge_removes_everything() {
	let (s, repo, store) = service();
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("value-1234"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"other",
			put(Some("value-5678"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	// A crash after the delete committed but before the Store was cleaned.
	{
		let mut data = repo.0.lock().await;
		let row = data.rows.get_mut(&created.id).unwrap();
		row.state = State::Deleted;
	}
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
			.await
			.unwrap(),
		1
	);
	assert!(
		!store
			.state
			.lock()
			.await
			.contains_key(&store.secret_resource(created.id))
	);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.purge_tenant(outside, "alpha").await)
			.await
			.unwrap(),
		2
	);
	assert!(store.state.lock().await.is_empty());
	assert!(repo.0.lock().await.rows.is_empty());
}

#[test]
fn admission_refuses_a_missing_secret_and_an_unrecorded_host() {
	let hosts = ["api.example.com".to_owned()];
	assert!(admit("search", ENDPOINT, Some(&hosts)).is_ok());
	assert!(admit("search", ENDPOINT, None).is_err());
	assert!(admit("search", "https://evil.example/", Some(&hosts)).is_err());
	assert!(admit("search", "http://api.example.com/", Some(&hosts)).is_err());
}

/// `aidash-capability` is a leaf crate, so its sealed-payload codec repeats the
/// host rule. This crate sees both and keeps them in step.
#[test]
fn sealed_payload_hosts_match_the_domain_normalization() {
	use aidash_capability::tenant_secret::sealed;
	assert_eq!(sealed::MAX_HOSTS, aidash_domain::tenant_secrets::MAX_HOSTS);
	for hosts in [
		vec![
			"API.Example.com".to_owned(),
			"api.example.com".to_owned(),
			"b.example".to_owned(),
		],
		vec!["127.0.0.1".to_owned()],
		vec!["xn--bcher-kva.example".to_owned()],
		vec!["a.example".to_owned(), "b.example".to_owned()],
	] {
		let expected = aidash_domain::tenant_secrets::normalize_hosts(&hosts).unwrap();
		let opened = sealed::open(&sealed::seal(&hosts, "canary-value").unwrap()).unwrap();
		assert_eq!(opened.hosts, expected, "{hosts:?}");
	}
	for bad in [
		"https://a.example",
		"a.example/path",
		"a.example:8443",
		"*.example",
		"user@a.example",
		"",
	] {
		assert!(
			aidash_domain::tenant_secrets::normalize_hosts(&[bad.to_owned()]).is_err(),
			"{bad}"
		);
		assert!(
			sealed::seal(&[bad.to_owned()], "canary-value").is_err(),
			"{bad}"
		);
		let payload = serde_json::json!({"v": 1, "hosts": [bad], "value": "canary-value"});
		assert!(
			sealed::open(&serde_json::to_vec(&payload).unwrap()).is_err(),
			"{bad}"
		);
	}
}

#[tokio::test]
async fn a_sealing_store_refuses_a_hosts_change_without_the_value_and_seals_a_new_version() {
	let (s, repo, store) = service_with(FakeStore {
		seals: true,
		..Default::default()
	});
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("first-value-aaaa"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	// The first version seals the hosts with the value.
	let resource = store.secret_resource(created.id);
	let first = {
		let state = store.state.lock().await;
		state
			.get(&resource)
			.unwrap()
			.values()
			.next()
			.unwrap()
			.0
			.clone()
	};
	let opened = aidash_capability::tenant_secret::sealed::open(first.as_bytes()).unwrap();
	assert_eq!(opened.hosts, ["api.example.com"]);
	assert_eq!(opened.value.expose_secret(), "first-value-aaaa");
	// A hosts change without the value is refused and changes nothing.
	let refused = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(None, Some(&["other.example"]), created.revision),
			"actor",
		)
		.await
	})
	.await;
	assert!(invalid(&refused), "{refused:?}");
	assert!(
		refused
			.unwrap_err()
			.to_string()
			.contains("requires its value"),
		"a clear invalid-input error"
	);
	let unchanged = s.get("alpha", "search").await.unwrap();
	assert_eq!(unchanged.hosts, ["api.example.com"]);
	assert_eq!(unchanged.revision, created.revision);
	// The value and the hosts together write one new sealed version, and the
	// pin follows it.
	let changed = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(
				Some("second-value-bbbb"),
				Some(&["Other.Example"]),
				created.revision,
			),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(changed.hosts, ["other.example"]);
	let row = repo.0.lock().await.rows.get(&created.id).cloned().unwrap();
	let pinned = row.pinned_version.clone().unwrap();
	assert_eq!(pinned, format!("{resource}/versions/2"));
	assert_eq!(
		store.sealed_hosts.lock().await[&resource][&pinned],
		["other.example"]
	);
	let payload = {
		let state = store.state.lock().await;
		state.get(&resource).unwrap()[&pinned].0.clone()
	};
	let opened = aidash_capability::tenant_secret::sealed::open(payload.as_bytes()).unwrap();
	assert_eq!(opened.hosts, ["other.example"]);
	assert_eq!(opened.value.expose_secret(), "second-value-bbbb");
	// Replacing only the value keeps the current hosts in the sealed version.
	let replaced = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("third-value-cccc"), None, changed.revision),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(replaced.hosts, ["other.example"]);
	let row = repo.0.lock().await.rows.get(&created.id).cloned().unwrap();
	let pinned = row.pinned_version.unwrap();
	assert_eq!(
		store.sealed_hosts.lock().await[&resource][&pinned],
		["other.example"]
	);
}

#[tokio::test]
async fn brokered_resolution_returns_a_route_and_never_reads_the_value() {
	let (s, grants, _) = service_with_calls(FakeStore {
		seals: true,
		..Default::default()
	});
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("canary-value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let call = SecretCall {
		destination: Destination {
			origin: "https://api.example.com".into(),
			path_prefix: "/tool/".into(),
		},
		methods: vec!["POST".into()],
		attach: Attach::Header {
			name: "x-api-key".into(),
		},
		subject: SecretSubject::Run {
			run: "run-1".into(),
			call: Uuid::from_u128(1),
		},
		max_response_bytes: Some(262_144),
	};
	let resolved = s
		.resolve("alpha", "search", ENDPOINT, Some(call))
		.await
		.unwrap();
	let Resolved::Brokered(route) = resolved else {
		panic!("a brokered resolution returns a route");
	};
	assert_eq!(route.base.as_str(), "https://broker.example/v1/forward");
	assert_eq!(route.token.expose_secret(), "canary-capability-token");
	{
		let recorded = grants.0.lock().await;
		assert_eq!(recorded.len(), 1);
		assert_eq!(recorded[0].tenant, "alpha");
		assert_eq!(recorded[0].secret, created.id);
		assert_eq!(recorded[0].version, "1");
		assert_eq!(recorded[0].destination.origin, "https://api.example.com");
		assert_eq!(recorded[0].methods, ["POST"]);
		assert_eq!(recorded[0].max_response_bytes, Some(262_144));
	}
	// The direct path refuses rather than reading: this Service has no reader.
	assert!(
		s.resolve_value("alpha", "search", ENDPOINT)
			.await
			.unwrap_err()
			.to_string()
			.contains("broker")
	);
	// A destination the metadata does not record is refused before a token.
	let mut foreign = SecretCall {
		destination: Destination {
			origin: "https://evil.example".into(),
			path_prefix: "/".into(),
		},
		methods: vec!["GET".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run {
			run: "run-1".into(),
			call: Uuid::from_u128(2),
		},
		max_response_bytes: None,
	};
	assert!(matches!(
		s.resolve("alpha", "search", ENDPOINT, Some(foreign.clone()))
			.await,
		Err(Error::Invalid(message)) if message == UNAVAILABLE
	));
	foreign.destination.origin = "https://api.example.com".into();
	assert_eq!(grants.0.lock().await.len(), 1, "no second token was minted");
}

#[tokio::test]
async fn corrupt_pinned_versions_are_never_sent_to_the_broker() {
	let (mut service, repo, _) = service_with(FakeStore::default());
	let grants = RecordedGrant::default();
	service.calls = Some(Arc::new(FakeCalls(grants.clone())));
	service.reader = None;
	let created = crate::OutsideTx::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"search",
				put(Some("canary-value"), Some(&["api.example.com"]), 0),
				"actor",
			)
			.await
	})
	.await
	.unwrap();
	let call = SecretCall {
		destination: endpoint_destination(ENDPOINT).unwrap(),
		methods: vec!["POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run {
			run: "run-1".into(),
			call: Uuid::from_u128(1),
		},
		max_response_bytes: None,
	};
	for pinned in [
		"invalid",
		"resource/versions/",
		"resource/versions/01",
		"resource/versions/latest",
	] {
		repo.0
			.lock()
			.await
			.rows
			.get_mut(&created.id)
			.unwrap()
			.pinned_version = Some(pinned.into());
		assert!(
			matches!(service.resolve("alpha", "search", ENDPOINT, Some(call.clone())).await, Err(Error::Invalid(message)) if message.contains("invalid pinned version")),
			"{pinned}"
		);
	}
	assert!(grants.0.lock().await.is_empty());
}

#[test]
fn a_path_directory_keeps_its_last_slash() {
	for (path, directory) in [
		("/", "/"),
		("/invoke", "/"),
		("/v1/invoke", "/v1/"),
		("/v1/", "/v1/"),
	] {
		assert_eq!(path_directory(path), directory, "{path}");
	}
}

/// The signed destination is the endpoint path's directory, never a sibling.
#[test]
fn an_endpoint_signs_its_directory_and_forwards_only_the_remaining_path() {
	for (endpoint, prefix, rest) in [
		("https://api.example.com/tool", "/", "tool"),
		("https://api.example.com/v1/tools/run", "/v1/tools/", "run"),
		("https://api.example.com/v1/tools/", "/v1/tools/", ""),
		("https://api.example.com/", "/", ""),
	] {
		let destination = endpoint_destination(endpoint).unwrap();
		assert_eq!(destination.origin, "https://api.example.com");
		assert_eq!(destination.path_prefix, prefix, "{endpoint}");
		assert_eq!(forward_rest(endpoint).unwrap(), rest, "{endpoint}");
	}
}

#[tokio::test]
async fn a_brokered_call_secret_records_metadata_and_refreshes_one_route() {
	let (s, grants, _) = service_with_calls(FakeStore {
		seals: true,
		..Default::default()
	});
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("canary-value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let service = Arc::new(s);
	let secret = service
		.call_secret(
			"alpha",
			"search",
			ENDPOINT,
			SecretCall {
				destination: endpoint_destination(ENDPOINT).unwrap(),
				methods: vec!["POST".into()],
				attach: Attach::Bearer,
				subject: SecretSubject::Run {
					run: "run-1".into(),
					call: Uuid::from_u128(1),
				},
				max_response_bytes: Some(262_144),
			},
		)
		.await
		.unwrap();
	let CallSecret::Brokered {
		record,
		source,
		rest,
	} = &secret
	else {
		panic!("a brokered call returns a route source");
	};
	assert_eq!(record.id, created.id);
	assert_eq!(record.version, "1");
	assert_eq!(record.host, "api.example.com");
	assert_eq!(rest, "tool");
	// The route minted for the call is used first, without another token.
	assert_eq!(
		source.route().await.unwrap().token.expose_secret(),
		"canary-capability-token"
	);
	assert_eq!(grants.0.lock().await.len(), 1);
	// A second request after the token's cache window re-routes through the
	// broker adapter, which re-checks the metadata and mints another token.
	assert_eq!(
		source.route().await.unwrap().token.expose_secret(),
		"canary-capability-token"
	);
	assert_eq!(grants.0.lock().await.len(), 2);
	// After a rotation the session stops instead of minting a token for a
	// version its invocation does not record.
	crate::OutsideTx::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"search",
				put(Some("canary-value-5678"), None, created.revision),
				"actor",
			)
			.await
	})
	.await
	.unwrap();
	assert!(matches!(
		source.route().await,
		Err(Error::Invalid(message)) if message == UNAVAILABLE
	));
	assert_eq!(
		grants.0.lock().await.len(),
		2,
		"no token for the new version"
	);
	drop(service);
	assert!(
		matches!(source.route().await, Err(Error::Internal(message)) if message.contains("no longer available"))
	);
	assert_eq!(grants.0.lock().await.len(), 2);
}

#[tokio::test]
async fn a_self_hosted_call_secret_returns_the_value_and_records_metadata() {
	let (s, _, _) = service_with(FakeStore::default());
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("canary-value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let secret = Arc::new(s)
		.call_secret(
			"alpha",
			"search",
			ENDPOINT,
			SecretCall {
				destination: endpoint_destination(ENDPOINT).unwrap(),
				methods: vec!["POST".into()],
				attach: Attach::Bearer,
				subject: SecretSubject::Workbench {
					tenant: "alpha".into(),
					call: Uuid::from_u128(2),
				},
				max_response_bytes: Some(262_144),
			},
		)
		.await
		.unwrap();
	let CallSecret::Value { record, value, .. } = secret else {
		panic!("a self-hosted call returns the value");
	};
	assert_eq!(record.id, created.id);
	assert_eq!(record.version, "1");
	assert_eq!(record.host, "api.example.com");
	assert_eq!(value.expose_secret(), "canary-value-1234");
}

#[tokio::test]
async fn a_resolution_reports_the_tenant_secret_id_and_pinned_version() {
	let (s, _, _) = service_with_calls(FakeStore {
		seals: true,
		..Default::default()
	});
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("canary-value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let call = SecretCall {
		destination: Destination {
			origin: "https://api.example.com".into(),
			path_prefix: "/v1/".into(),
		},
		methods: vec!["GET".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Operation {
			operation: Uuid::from_u128(3),
			tenant: "alpha".into(),
		},
		max_response_bytes: None,
	};
	let resolution = s
		.resolve_with_secret("alpha", "search", ENDPOINT, Some(call))
		.await
		.unwrap();
	assert!(matches!(resolution.resolved, Resolved::Brokered(_)));
	assert_eq!(
		resolution.secret,
		Some(SecretIdentity {
			id: created.id,
			version: "1".into()
		})
	);
}

#[tokio::test(start_paused = true)]
async fn cached_routes_are_reissued_after_fifty_seconds() {
	let cache = RouteCache::default();
	let operation = Uuid::from_u128(7);
	cache.insert(
		operation,
		"images",
		CachedRoute {
			base: Url::parse("https://broker.example/v1/forward").unwrap(),
			token: "first-token".into(),
			secret: SecretIdentity {
				id: Uuid::from_u128(8),
				version: "1".into(),
			},
		},
	);
	assert_eq!(
		cache
			.get(operation, "images")
			.unwrap()
			.token
			.expose_secret(),
		"first-token"
	);
	tokio::time::advance(std::time::Duration::from_secs(49)).await;
	assert!(cache.get(operation, "images").is_some());
	tokio::time::advance(std::time::Duration::from_secs(2)).await;
	assert!(
		cache.get(operation, "images").is_none(),
		"a route is not reused past its 50-second cache lifetime"
	);
}

#[tokio::test]
async fn concurrent_route_cache_access_stays_consistent() {
	let cache = Arc::new(RouteCache::default());
	let operation = Uuid::from_u128(9);
	let workers = (0..8)
		.map(|worker| {
			let cache = cache.clone();
			tokio::spawn(async move {
				for _ in 0..100 {
					let _ = cache.get(operation, "images");
					cache.insert(
						operation,
						"images",
						CachedRoute {
							base: Url::parse("https://broker.example/v1/forward").unwrap(),
							token: format!("token-{worker}").into(),
							secret: SecretIdentity {
								id: Uuid::from_u128(10),
								version: "1".into(),
							},
						},
					);
				}
			})
		})
		.collect::<Vec<_>>();
	for worker in workers {
		worker.await.unwrap();
	}
	assert!(cache.get(operation, "images").is_some());
}

#[tokio::test(start_paused = true)]
async fn a_stale_operation_route_is_minted_again() {
	let (s, grants, _) = service_with_calls(FakeStore {
		seals: true,
		..Default::default()
	});
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("canary-value-1234"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let call = || SecretCall {
		destination: Destination {
			origin: "https://api.example.com".into(),
			path_prefix: "/v1/".into(),
		},
		methods: vec!["GET".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Operation {
			operation: Uuid::from_u128(11),
			tenant: "alpha".into(),
		},
		max_response_bytes: None,
	};
	let first = s
		.resolve_with_secret("alpha", "search", ENDPOINT, Some(call()))
		.await
		.unwrap();
	let Resolved::Brokered(route) = first.resolved else {
		panic!("a brokered resolution returns a route");
	};
	let cache = RouteCache::default();
	cache.insert(
		Uuid::from_u128(11),
		"images",
		CachedRoute {
			base: route.base,
			token: route.token,
			secret: first.secret.unwrap(),
		},
	);
	assert!(cache.get(Uuid::from_u128(11), "images").is_some());
	tokio::time::advance(std::time::Duration::from_secs(50)).await;
	assert!(
		cache.get(Uuid::from_u128(11), "images").is_none(),
		"the gateway re-routes once the cached route is 50 seconds old"
	);
	let second = s
		.resolve_with_secret("alpha", "search", ENDPOINT, Some(call()))
		.await
		.unwrap();
	assert!(matches!(second.resolved, Resolved::Brokered(_)));
	assert_eq!(
		grants.0.lock().await.len(),
		2,
		"a fresh token is minted after the cache expires"
	);
}

#[tokio::test]
async fn active_secrets_exclude_pending_and_deleted_names() {
	let (s, _, _) = service_with(FakeStore::default());
	let kept = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"kept",
			put(Some("canary-kept-value"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	let removed = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"removed",
			put(Some("canary-removed-value"), Some(&["api.example.com"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.delete(outside, "alpha", "removed", removed.revision, "actor")
			.await
	})
	.await
	.unwrap();
	let active = s.active("alpha").await.unwrap();
	assert_eq!(active.len(), 1);
	assert_eq!(active[0].id, kept.id);
	assert_eq!(active[0].name, "kept");
	assert_eq!(active[0].hosts, ["api.example.com"]);
	assert!(s.active("beta").await.unwrap().is_empty());
}

#[tokio::test]
async fn personal_names_are_isolated_and_retiring_one_person_preserves_shared_values() {
	let (mut service, _, store) = service();
	service.max_per_tenant = 8;
	let shared = crate::OutsideTx::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"api",
				put(Some("shared-canary"), Some(&["api.example.com"]), 0),
				"admin",
			)
			.await
	})
	.await
	.unwrap();
	let alice = crate::OutsideTx::test_root(async |outside| {
		service
			.put_owned(
				outside,
				"alpha",
				Some("alice"),
				"api",
				put(Some("alice-canary"), Some(&["api.example.com"]), 0),
				"alice",
			)
			.await
	})
	.await
	.unwrap();
	let bob = crate::OutsideTx::test_root(async |outside| {
		service
			.put_owned(
				outside,
				"alpha",
				Some("bob"),
				"api",
				put(Some("bob-canary"), Some(&["api.example.com"]), 0),
				"bob",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(service.get("alpha", "api").await.unwrap().id, shared.id);
	assert_eq!(
		service
			.personal("alpha", "alice", "api")
			.await
			.unwrap()
			.unwrap()
			.id,
		alice.id
	);
	let visible = service.list_for("alpha", "alice").await.unwrap();
	assert_eq!(visible.len(), 2);
	assert!(
		visible
			.iter()
			.any(|row| row.id == shared.id && row.owner == Ownership::Tenant)
	);
	assert!(
		visible
			.iter()
			.any(|row| row.id == alice.id && row.owner == Ownership::Me)
	);
	assert_eq!(service.active("alpha").await.unwrap().len(), 1);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| service
			.retire_subject(outside, "alpha", "alice")
			.await)
		.await
		.unwrap(),
		1
	);
	assert!(
		service
			.personal("alpha", "alice", "api")
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(
		service
			.personal("alpha", "bob", "api")
			.await
			.unwrap()
			.unwrap()
			.id,
		bob.id
	);
	assert_eq!(
		service.shared("alpha", "api").await.unwrap().unwrap().id,
		shared.id
	);
	assert!(
		!store
			.state
			.lock()
			.await
			.contains_key(&store.secret_resource(alice.id))
	);
}

fn tool_call() -> SecretCall {
	SecretCall {
		destination: endpoint_destination(ENDPOINT).unwrap(),
		methods: vec!["POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run {
			run: "personal-run".into(),
			call: Uuid::from_u128(99),
		},
		max_response_bytes: Some(256_000),
	}
}

#[rstest::rstest]
#[case::alice_any(
	Some("alice"),
	aidash_domain::tool::SecretOwner::Any,
	Some("alice-canary")
)]
#[case::alice_personal(
	Some("alice"),
	aidash_domain::tool::SecretOwner::Personal,
	Some("alice-canary")
)]
#[case::other_person_any(
	Some("bob"),
	aidash_domain::tool::SecretOwner::Any,
	Some("shared-canary")
)]
#[case::ownerless_any(None, aidash_domain::tool::SecretOwner::Any, Some("shared-canary"))]
#[case::other_person_personal(Some("bob"), aidash_domain::tool::SecretOwner::Personal, None)]
#[case::ownerless_personal(None, aidash_domain::tool::SecretOwner::Personal, None)]
#[tokio::test]
async fn named_tool_secrets_obey_the_person_and_secret_owner_policy(
	#[case] subject: Option<&str>,
	#[case] owner: aidash_domain::tool::SecretOwner,
	#[case] expected: Option<&str>,
) {
	let (s, _, _) = service();
	let shared = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"api",
			put(Some("shared-canary"), Some(&["api.example.com"]), 0),
			"admin",
		)
		.await
	})
	.await
	.unwrap();
	let personal = crate::OutsideTx::test_root(async |outside| {
		s.put_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			put(Some("alice-canary"), Some(&["api.example.com"]), 0),
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	let s = Arc::new(s);
	let result = s
		.call_secret_for("alpha", subject, "api", owner, ENDPOINT, tool_call())
		.await;
	if let Some(expected) = expected {
		let CallSecret::Value { record, value, .. } = result.unwrap() else {
			panic!("self-hosted value")
		};
		assert_eq!(value.expose_secret(), expected);
		assert_eq!(
			record.id,
			if expected == "alice-canary" {
				personal.id
			} else {
				shared.id
			}
		);
	} else {
		let Err(Error::Invalid(message)) = result else {
			panic!("personal-only selection must fail")
		};
		let error: serde_json::Value = serde_json::from_str(&message).unwrap();
		assert_eq!(error["error"], UNAVAILABLE);
		assert!(error["hint"].as_str().unwrap().contains("personal secret"));
	}
	assert_eq!(
		s.shared("alpha", "api").await.unwrap().unwrap().id,
		shared.id
	);
	let CallSecret::Value { record, .. } = s
		.call_secret("alpha", "api", ENDPOINT, tool_call())
		.await
		.unwrap()
	else {
		panic!("shared value")
	};
	assert_eq!(
		record.id, shared.id,
		"legacy registration/workbench resolution stays shared-only"
	);
}

#[tokio::test]
async fn personal_dispatch_enforces_its_own_hosts_without_falling_back_to_shared() {
	let (s, _, _) = service();
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"api",
			put(Some("shared-canary"), Some(&["api.example.com"]), 0),
			"admin",
		)
		.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.put_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			put(Some("alice-canary"), Some(&["personal.example.com"]), 0),
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	let s = Arc::new(s);
	let shared = s.shared("alpha", "api").await.unwrap().unwrap();
	admit("api", ENDPOINT, Some(&shared.hosts)).unwrap();
	assert!(
		matches!(s.call_secret_for("alpha", Some("alice"), "api", aidash_domain::tool::SecretOwner::Any, ENDPOINT, tool_call()).await,
        Err(Error::Invalid(code)) if code == UNAVAILABLE)
	);
}

#[tokio::test]
async fn a_personal_broker_source_keeps_its_row_and_rechecks_hosts() {
	let (s, grants, _) = service_with_calls(FakeStore {
		seals: true,
		..Default::default()
	});
	crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"api",
			put(Some("shared-canary"), Some(&["api.example.com"]), 0),
			"admin",
		)
		.await
	})
	.await
	.unwrap();
	let personal = crate::OutsideTx::test_root(async |outside| {
		s.put_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			put(Some("alice-canary"), Some(&["api.example.com"]), 0),
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	let s = Arc::new(s);
	let row = s.personal("alpha", "alice", "api").await.unwrap().unwrap();
	let CallSecret::Brokered { record, source, .. } = s
		.call_secret_row(&row, ENDPOINT, tool_call())
		.await
		.unwrap()
	else {
		panic!("brokered row")
	};
	assert_eq!(record.id, personal.id);
	source.route().await.unwrap();
	source.route().await.unwrap();
	assert!(
		grants
			.0
			.lock()
			.await
			.iter()
			.all(|grant| grant.secret == personal.id)
	);
	let changed = crate::OutsideTx::test_root(async |outside| {
		s.put_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			put(
				Some("alice-canary"),
				Some(&["personal.example.com"]),
				personal.revision,
			),
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	assert!(matches!(source.route().await, Err(Error::Invalid(code)) if code == UNAVAILABLE));
	assert_eq!(
		grants.0.lock().await.len(),
		2,
		"host refusal must not mint a shared grant"
	);
	crate::OutsideTx::test_root(async |outside| {
		s.delete_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			changed.revision,
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	let replacement = crate::OutsideTx::test_root(async |outside| {
		s.put_owned(
			outside,
			"alpha",
			Some("alice"),
			"api",
			put(Some("new-alice-canary"), Some(&["api.example.com"]), 0),
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	assert_ne!(replacement.id, personal.id);
	assert!(matches!(source.route().await, Err(Error::Invalid(code)) if code == UNAVAILABLE));
}

#[tokio::test]
async fn an_aidash_subject_credential_is_never_a_tenant_secret() {
	let (s, _, _) = service();
	for value in [
		"aidash_subject_owner.0123456789abcdef",
		"Bearer aidash_subject_owner.0123456789abcdef",
	] {
		let result = crate::OutsideTx::test_root(async |outside| {
			s.put(
				outside,
				"alpha",
				"aidash",
				put(Some(value), Some(&["a.example"]), 0),
				"actor",
			)
			.await
		})
		.await;
		assert!(invalid(&result), "{value}: {result:?}");
	}
}

/// The domain mirrors the broker's header rule because it cannot depend on the
/// capability crate. Agent Plugin server secrets and External services rely on
/// the two agreeing, so a header the domain accepts is one the broker attaches.
#[rstest::rstest]
#[case("Authorization")]
#[case("authorization")]
#[case("X-Api-Key")]
#[case("x-api-key-2")]
#[case("")]
#[case("Host")]
#[case("Connection")]
#[case("Transfer-Encoding")]
#[case("Content-Length")]
#[case("Cookie")]
#[case("Proxy-Authorization")]
#[case("Upgrade")]
#[case("TE")]
#[case("Trailer")]
#[case("Expect")]
#[case("Sec-Fetch-Mode")]
#[case("X-Forwarded-For")]
#[case("X-Aidash-Tenant")]
#[case("X_Api_Key")]
#[case("X Api")]
#[case("Accept")]
#[case("Mcp-Session-Id")]
#[case("Ünicode")]
fn the_domain_header_rule_matches_the_broker(#[case] name: &str) {
	assert_eq!(
		aidash_domain::tenant_secrets::header_valid(name),
		aidash_capability::tenant_secret::header_valid(name),
		"{name}"
	);
}

#[tokio::test]
async fn a_missing_fingerprint_key_is_a_server_fault() {
	let (mut service, _, _) = service();
	service.fingerprint_key = None;
	let result = crate::OutsideTx::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"search",
				put(Some("first-value-aaaa"), Some(&["api.example.com"]), 0),
				"actor",
			)
			.await
	})
	.await;
	assert!(matches!(result, Err(Error::Internal(_))));
}

/// Listing the Store outlasted the claim and a replacement committed meanwhile.
#[tokio::test]
async fn a_cleanup_whose_claim_expired_keeps_the_replacement() {
	// Arrange
	let (s, repo, store) = service();
	let created = crate::OutsideTx::test_root(async |outside| {
		s.put(
			outside,
			"alpha",
			"search",
			put(Some("value-1234"), Some(&["a.example"]), 0),
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	*store.overtaking.lock().await = Some(repo.clone());
	// Act
	let result = crate::OutsideTx::test_root(async |outside| s.reconcile_page(outside, None).await)
		.await
		.unwrap();
	// Assert
	assert_eq!(result.failed, 1);
	let pinned = repo.0.lock().await.rows[&created.id].pinned_version.clone();
	let state = store.state.lock().await;
	let versions = &state[&store.secret_resource(created.id)];
	assert_eq!(versions.len(), 2);
	assert_eq!(versions[&pinned.unwrap()].1, "enabled");
}
