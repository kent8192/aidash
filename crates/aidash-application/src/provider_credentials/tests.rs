use super::testing::{KeyMaterialWritePort as _, NoExchange};
use super::*;
use std::collections::BTreeMap;
use tokio::sync::Mutex;
#[derive(Clone, Default)]
struct Data {
	commit_failure: bool,
	/// The next commit takes effect and then loses its answer.
	lost_answer: bool,
	/// Another worker took the claim over: the current holder's reads fail.
	claim_lost: bool,
	/// Another worker holds the claim.
	claim_busy: bool,
	events: Vec<(Uuid, String, i64)>,
	rows: BTreeMap<Uuid, ProviderCredential>,
	bindings: BTreeMap<String, Binding>,
}
#[derive(Clone, Default)]
struct Repo(Arc<Mutex<Data>>, Arc<std::sync::atomic::AtomicBool>);
#[async_trait]
impl Repository for Repo {
	async fn get(&self, tenant: &str, id: Uuid) -> Result<ProviderCredential> {
		self.0
			.lock()
			.await
			.rows
			.get(&id)
			.filter(|r| r.tenant == tenant)
			.cloned()
			.ok_or_else(|| Error::NotFound("Provider Credential".into()))
	}
	async fn list(
		&self,
		tenant: &str,
		offset: usize,
		limit: usize,
	) -> Result<Vec<ProviderCredential>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|r| r.tenant == tenant)
			.skip(offset)
			.take(limit)
			.cloned()
			.collect())
	}
	async fn count(&self, tenant: &str) -> Result<usize> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|r| r.tenant == tenant && r.state != State::Deleted)
			.count())
	}
	async fn bindings(&self, tenant: &str) -> Result<Vec<Binding>> {
		Ok(self
			.0
			.lock()
			.await
			.bindings
			.values()
			.filter(|b| b.tenant == tenant)
			.cloned()
			.collect())
	}
	async fn acquire_claim(&self, _tenant: &str, _lease_seconds: i64) -> Result<ClaimOutcome> {
		if self.0.lock().await.claim_busy {
			return Ok(ClaimOutcome::Busy);
		}
		Ok(ClaimOutcome::Acquired(Claim {
			owner_token: Uuid::new_v4(),
			generation: 1,
		}))
	}
	async fn release_claim(&self, _tenant: &str, _claim: Claim) -> Result<()> {
		Ok(())
	}
	async fn get_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		id: Uuid,
	) -> Result<ProviderCredential> {
		if self.0.lock().await.claim_lost {
			return Err(Error::Conflict("claim lost".into()));
		}
		self.get(tenant, id).await
	}
	async fn bindings_fenced(&self, tenant: &str, _claim: Claim) -> Result<Vec<Binding>> {
		self.bindings(tenant).await
	}
	async fn insert_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		max_per_tenant: usize,
		row: &ProviderCredential,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		let count = data
			.rows
			.values()
			.filter(|r| r.tenant == tenant && r.state != State::Deleted)
			.count();
		if count >= max_per_tenant {
			return Err(Error::Conflict("Provider Credential quota reached".into()));
		}
		assert!(!data.rows.contains_key(&row.id));
		data.rows.insert(row.id, row.clone());
		Ok(())
	}
	async fn save_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		expected_revision: i64,
		row: &ProviderCredential,
		event: &str,
		_actor: &str,
	) -> Result<()> {
		assert_eq!(row.tenant, tenant);
		let mut data = self.0.lock().await;
		if data.commit_failure || self.1.load(std::sync::atomic::Ordering::SeqCst) {
			return Err(Error::Internal("database commit failed".into()));
		}
		let existing = data
			.rows
			.get(&row.id)
			.filter(|r| r.tenant == tenant)
			.ok_or_else(|| Error::NotFound("Provider Credential".into()))?;
		if existing.revision != expected_revision {
			return Err(Error::Conflict("stale Provider Credential revision".into()));
		}
		data.rows.insert(row.id, row.clone());
		data.events.push((row.id, event.into(), row.revision));
		if std::mem::take(&mut data.lost_answer) {
			return Err(Error::TemporaryDatabase("the commit had no answer".into()));
		}
		Ok(())
	}
	async fn bind_fenced(
		&self,
		tenant: &str,
		_claim: Claim,
		expected_revision: i64,
		b: &Binding,
		_actor: &str,
	) -> Result<()> {
		assert_eq!(b.tenant, tenant);
		let mut data = self.0.lock().await;
		let current = data
			.bindings
			.values()
			.find(|existing| existing.tenant == tenant && existing.provider == b.provider);
		if current.map_or(0, |existing| existing.revision) != expected_revision {
			return Err(Error::Conflict(
				"stale Provider Credential Binding revision".into(),
			));
		}
		data.bindings
			.insert(format!("{}:{}", b.tenant, b.provider.id()), b.clone());
		Ok(())
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<ProviderCredential>> {
		Ok(self
			.0
			.lock()
			.await
			.rows
			.values()
			.filter(|row| {
				(row.state != State::Deleted || row.pinned_version.is_some())
					&& after.is_none_or(|id| row.id > id)
			})
			.take(limit.clamp(1, RECONCILIATION_BATCH_SIZE))
			.cloned()
			.collect())
	}
}

#[derive(Clone, Default)]
struct FakeStore {
	/// While the Store is listed next, the claim is taken over and a newer
	/// version is stored and pinned in this repository.
	overtaking: Arc<Mutex<Option<Repo>>>,
	state: Arc<Mutex<StoredSecrets>>,
	disable_failure: Arc<Mutex<Option<String>>>,
	version_lists: Arc<Mutex<Vec<String>>>,
	destroy_failure: Arc<Mutex<Option<String>>>,
	delete_failure: Arc<Mutex<bool>>,
	fail_commit_after_delete: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
}
type StoredSecrets = BTreeMap<String, BTreeMap<String, (SecretString, &'static str)>>;
#[async_trait]
impl Store for FakeStore {
	fn resource(&self, id: Uuid) -> String {
		format!("fake/{id}")
	}
	async fn create(&self, _outside: &mut crate::OutsideTx, _tenant: &str, id: Uuid) -> Result<()> {
		self.state
			.lock()
			.await
			.insert(self.resource(id), BTreeMap::new());
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		let mut state = self.state.lock().await;
		let versions = state.get_mut(resource).unwrap();
		let name = format!("{resource}/versions/{}", versions.len() + 1);
		versions.insert(name.clone(), (key.clone(), "enabled"));
		Ok(name)
	}
	async fn versions(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		self.version_lists.lock().await.push(resource.into());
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
	async fn disable(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		version: &str,
	) -> Result<()> {
		if let Some(error) = self.disable_failure.lock().await.as_ref() {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"disable secret",
				error.clone(),
			));
		}
		let mut state = self.state.lock().await;
		for versions in state.values_mut() {
			if let Some(v) = versions.get_mut(version) {
				v.1 = "disabled";
				return Ok(());
			}
		}
		panic!("unknown version")
	}
	async fn destroy(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		version: &str,
	) -> Result<()> {
		if self.destroy_failure.lock().await.as_deref() == Some(version) {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"destroy secret",
				"destroy-error-canary",
			));
		}
		let mut state = self.state.lock().await;
		for versions in state.values_mut() {
			if let Some(v) = versions.get_mut(version) {
				v.0 = SecretString::from(String::new());
				v.1 = "destroyed";
				return Ok(());
			}
		}
		panic!("unknown version")
	}
	async fn delete(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		resource: &str,
	) -> Result<()> {
		if *self.delete_failure.lock().await {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"delete secret",
				"delete-error-canary",
			));
		}
		self.state.lock().await.remove(resource);
		if let Some(flag) = self.fail_commit_after_delete.lock().await.as_ref() {
			flag.store(true, std::sync::atomic::Ordering::SeqCst);
		}
		Ok(())
	}
}
struct Validator;
#[async_trait]
impl KeyValidator for Validator {
	async fn validate(&self, _: Provider, key: &SecretString) -> Result<Validation> {
		if key.expose_secret() == "invalid-key" {
			return Err(Error::Invalid("invalid Provider Credential".into()));
		}
		Ok(Validation {
			warnings: vec!["No spending limit is configured".into()],
		})
	}
}
fn service() -> (Service, Repo, FakeStore) {
	let repo = Repo::default();
	let store = FakeStore::default();
	(
		Service {
			repository: Arc::new(repo.clone()),
			store: Arc::new(store.clone()),
			validator: Arc::new(Validator),
			exchange: Arc::new(NoExchange),
			fingerprint_key: "test-fingerprint-root-key".into(),
			max_per_tenant: 2,
			supplied_keys: false,
		},
		repo,
		store,
	)
}
async fn create(s: &Service, tenant: &str) -> Validated {
	s.create(
		tenant,
		Uuid::now_v7(),
		Provider::Openrouter,
		"valid-provider-key-1234".into(),
		"actor",
	)
	.await
	.unwrap()
}
#[tokio::test]
async fn lifecycle_rotates_disables_revokes_irreversibly_and_keeps_tombstone() {
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await;
	let id = first.provider_credential.id;
	assert_eq!(first.warnings.len(), 1);
	assert_eq!(first.provider_credential.last4, "1234");
	let rotated = s
		.rotate("alpha", id, 2, "replacement-key-5678".into(), "actor")
		.await
		.unwrap();
	assert_eq!(rotated.provider_credential.revision, 3);
	let state = store.state.lock().await;
	let versions = state.get(&store.resource(id)).unwrap();
	assert_eq!(versions.len(), 2);
	assert_eq!(versions[&format!("fake/{id}/versions/1")].1, "disabled");
	assert_eq!(versions[&format!("fake/{id}/versions/2")].1, "enabled");
	drop(state);
	assert!(matches!(
		s.rotate("alpha", id, 2, "replacement-key-9999".into(), "actor")
			.await,
		Err(Error::Domain(aidash_domain::Error::Conflict(_)))
	));
	let revoked = crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", id, 3, "actor").await
	})
	.await
	.unwrap();
	assert_eq!(revoked.state, State::Revoked);
	assert!(
		s.rotate("alpha", id, 4, "replacement-key-9999".into(), "actor")
			.await
			.is_err()
	);
	let deleted = crate::OutsideTx::test_root(async |outside| {
		s.delete(outside, "alpha", id, 4, "actor").await
	})
	.await
	.unwrap();
	assert_eq!(deleted.state, State::Deleted);
	assert!(store.state.lock().await.is_empty());
	assert!(repo.0.lock().await.rows.contains_key(&id));
}
#[tokio::test]
async fn invalid_key_is_never_stored_and_metadata_never_serializes_secret_references() {
	let (s, repo, store) = service();
	let id = Uuid::now_v7();
	assert!(
		s.create(
			"alpha",
			id,
			Provider::Openrouter,
			"invalid-key".into(),
			"actor"
		)
		.await
		.is_err()
	);
	assert!(store.state.lock().await.is_empty());
	assert_eq!(repo.0.lock().await.rows[&id].state, State::Deleted);
	let v = create(&s, "alpha").await;
	let json = serde_json::to_string(&v).unwrap();
	assert!(!json.contains("secret_resource"));
	assert!(!json.contains("pinned_version"));
	assert!(!json.contains("valid-provider-key"));
}
#[tokio::test]
async fn tenant_fingerprints_and_quota_are_isolated_and_bindings_require_active_local_rows() {
	let (s, _, _) = service();
	let a = create(&s, "alpha").await;
	let b = create(&s, "beta").await;
	assert_ne!(
		a.provider_credential.fingerprint,
		b.provider_credential.fingerprint
	);
	assert_eq!(a.provider_credential.fingerprint.len(), 16);
	assert!(
		s.bind(
			"alpha",
			Provider::Openrouter,
			b.provider_credential.id,
			0,
			"actor"
		)
		.await
		.is_err()
	);
	let binding = s
		.bind(
			"alpha",
			Provider::Openrouter,
			a.provider_credential.id,
			0,
			"actor",
		)
		.await
		.unwrap();
	assert_eq!(binding.revision, 1);
	assert!(
		s.bind(
			"alpha",
			Provider::Openrouter,
			a.provider_credential.id,
			0,
			"actor"
		)
		.await
		.is_err()
	);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| s
			.delete(outside, "alpha", a.provider_credential.id, 2, "actor")
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", a.provider_credential.id, 2, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(
		s.bind(
			"alpha",
			Provider::Openrouter,
			a.provider_credential.id,
			1,
			"actor"
		)
		.await
		.is_err()
	);
	create(&s, "alpha").await;
	assert!(matches!(
		s.create(
			"alpha",
			Uuid::now_v7(),
			Provider::Openrouter,
			"valid-provider-key".into(),
			"actor"
		)
		.await,
		Err(Error::Conflict(_))
	));
}
#[tokio::test]
async fn pending_reconciliation_uses_rows_and_cleans_only_expired_pending_resources() {
	let (s, repo, store) = service();
	let active = create(&s, "alpha").await;
	let active_id = active.provider_credential.id;
	let mut pending = repo.0.lock().await.rows[&active_id].clone();
	pending.id = Uuid::now_v7();
	pending.secret_resource = store.resource(pending.id);
	pending.state = State::Pending;
	pending.created_at = Utc::now() - Duration::minutes(6);
	let id = pending.id;
	repo.0.lock().await.rows.insert(id, pending);
	crate::OutsideTx::test_root(async |outside| store.create(outside, "alpha", id).await)
		.await
		.unwrap();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
			.await
			.unwrap(),
		1
	);
	assert_eq!(repo.0.lock().await.rows[&id].state, State::Deleted);
	assert!(
		store
			.state
			.lock()
			.await
			.contains_key(&store.resource(active_id))
	);
}

#[tokio::test]
async fn access_uses_the_admitted_tenant_id_and_never_falls_back_to_environment() {
	use crate::provider_access::{Context, KeylessAccess, Source, TenantAccess};
	let (s, repo, _) = service();
	let a = create(&s, "alpha").await;
	let b = create(&s, "beta").await;
	let access = TenantAccess {
		keyless: KeylessAccess::default(),
		repository: Arc::new(repo),
		reader: None,
		issuer: None,
	};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	let mut context = Context {
		data_protection: Default::default(),
		tenant: "beta".into(),
		run: Some(Uuid::now_v7()),
		maintenance: None,
		observation: None,
		provider_credential_id: Some(a.provider_credential.id),
		inference: None,
	};
	assert!(matches!(
		run_resolve(&access, &context, Provider::Openrouter.base_url(), &source).await,
		Err(Error::NotFound(_))
	));
	context.tenant = "alpha".into();
	let error = run_resolve(&access, &context, Provider::Openrouter.base_url(), &source)
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "credential broker not configured");
	s.bind(
		"alpha",
		Provider::Openrouter,
		a.provider_credential.id,
		0,
		"actor",
	)
	.await
	.unwrap();
	let other = create(&s, "alpha").await;
	s.bind(
		"alpha",
		Provider::Openrouter,
		other.provider_credential.id,
		1,
		"actor",
	)
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", a.provider_credential.id, 2, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(
		run_resolve(&access, &context, Provider::Openrouter.base_url(), &source)
			.await
			.unwrap_err()
			.to_string()
			.contains("not active")
	);
	context.tenant = "beta".into();
	context.provider_credential_id = Some(b.provider_credential.id);
	s.rotate(
		"beta",
		b.provider_credential.id,
		2,
		"rotated-provider-key-4321".into(),
		"actor",
	)
	.await
	.unwrap();
	assert_eq!(
		run_resolve(&access, &context, Provider::Openrouter.base_url(), &source)
			.await
			.unwrap_err()
			.to_string(),
		"credential broker not configured"
	);
}

async fn run_resolve(
	access: &impl crate::provider_access::ProviderAccess,
	context: &crate::provider_access::Context,
	endpoint: &str,
	source: &crate::provider_access::Source,
) -> Result<crate::provider_access::Access> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| access.resolve(outside, context, endpoint, source).await,
	))
	.await
}

#[tokio::test]
async fn unbind_preserves_revision_and_allows_deleting_the_last_credential() {
	let (s, _, _) = service();
	let row = create(&s, "alpha").await.provider_credential;
	s.bind("alpha", Provider::Openrouter, row.id, 0, "actor")
		.await
		.unwrap();
	assert!(matches!(
		s.bind("alpha", Provider::Openrouter, None, 0, "actor")
			.await,
		Err(Error::Conflict(_))
	));
	let unbound = s
		.bind("alpha", Provider::Openrouter, None, 1, "actor")
		.await
		.unwrap();
	assert_eq!(unbound.revision, 2);
	assert_eq!(unbound.provider_credential_id, None);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s
			.delete(outside, "alpha", row.id, row.revision, "actor")
			.await)
		.await
		.unwrap()
		.state,
		State::Deleted
	);
}
/// A plan-only Provider Catalog entry has no Provider Credential to bind.
#[tokio::test]
async fn bindings_refuse_plan_only_providers() {
	let (s, repo, _) = service();
	assert!(
		s.bind("alpha", Provider::Chatgpt, None, 0, "actor")
			.await
			.is_err()
	);
	assert!(repo.0.lock().await.bindings.is_empty());
}
#[tokio::test]
async fn reconciler_destroys_the_version_a_rotation_crash_left_unpinned() {
	let (s, repo, store) = service();
	let row = create(&s, "alpha").await.provider_credential;
	let metadata = repo.0.lock().await.rows[&row.id].clone();
	let abandoned = crate::OutsideTx::test_root(async |outside| {
		store
			.add_version(
				outside,
				"alpha",
				&metadata.secret_resource,
				&SecretString::from("uncommitted-key-1234"),
			)
			.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
		.await
		.unwrap();
	let states = store.state.lock().await;
	assert_eq!(states[&metadata.secret_resource][&abandoned].1, "destroyed");
	assert_eq!(
		states[&metadata.secret_resource][metadata.pinned_version.as_ref().unwrap()].1,
		"enabled"
	);
}

#[async_trait]
impl crate::provider_access::KeyMaterialReader for FakeStore {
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
		let state = self.state.lock().await;
		let (key, status) = state.get(resource).and_then(|v| v.get(version)).unwrap();
		if *status != "enabled" {
			return Err(Error::Invalid("disabled version".into()));
		}
		Ok(key.clone())
	}
}
#[tokio::test]
async fn reader_resolves_current_pin_after_metadata_checks() {
	use crate::provider_access::{Context, KeylessAccess, Source, TenantAccess};
	let (s, repo, store) = service();
	let row = create(&s, "alpha").await.provider_credential;
	let access = TenantAccess {
		keyless: KeylessAccess::default(),
		repository: Arc::new(repo),
		reader: Some(Arc::new(store)),
		issuer: None,
	};
	let mut context = Context {
		data_protection: Default::default(),
		tenant: "alpha".into(),
		run: Some(Uuid::now_v7()),
		provider_credential_id: Some(row.id),
		..Default::default()
	};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	let endpoint = Provider::Openrouter.base_url();
	assert_eq!(
		run_resolve(&access, &context, endpoint, &source)
			.await
			.unwrap()
			.bearer
			.expose_secret(),
		"valid-provider-key-1234"
	);
	s.rotate(
		"alpha",
		row.id,
		2,
		"replacement-provider-key-5678".into(),
		"actor",
	)
	.await
	.unwrap();
	assert_eq!(
		run_resolve(&access, &context, endpoint, &source)
			.await
			.unwrap()
			.bearer
			.expose_secret(),
		"replacement-provider-key-5678"
	);
	assert!(
		run_resolve(&access, &context, "https://example.com", &source)
			.await
			.is_err()
	);
	context.tenant = "beta".into();
	assert!(
		run_resolve(&access, &context, endpoint, &source)
			.await
			.is_err()
	);
	context.tenant = "alpha".into();
	crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", row.id, 3, "actor").await
	})
	.await
	.unwrap();
	assert!(
		run_resolve(&access, &context, endpoint, &source)
			.await
			.is_err()
	);
}

/// The value of a refused rotation is destroyed, at once or by the reconciler.
/// A rotation whose commit only lost its answer keeps the value it pinned.
#[rstest::rstest]
#[case::refused(false, false)]
#[case::refused_and_not_destroyed(false, true)]
#[case::unanswered(true, false)]
#[tokio::test]
async fn a_failed_rotation_destroys_only_what_it_did_not_pin(
	#[case] committed: bool,
	#[case] destroy_fails: bool,
) {
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await.provider_credential;
	let resource = store.resource(first.id);
	let old = format!("{resource}/versions/1");
	let new = format!("{resource}/versions/2");
	if committed {
		repo.0.lock().await.lost_answer = true;
	} else {
		repo.1.store(true, std::sync::atomic::Ordering::SeqCst);
	}
	if destroy_fails {
		*store.destroy_failure.lock().await = Some(new.clone());
	}
	assert!(
		s.rotate(
			"alpha",
			first.id,
			first.revision,
			"replacement-key-5678".into(),
			"actor",
		)
		.await
		.is_err()
	);
	repo.1.store(false, std::sync::atomic::Ordering::SeqCst);
	if destroy_fails {
		assert_eq!(store.state.lock().await[&resource][&new].1, "enabled");
		*store.destroy_failure.lock().await = None;
	}
	crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
		.await
		.unwrap();
	let pinned = repo.0.lock().await.rows[&first.id]
		.pinned_version
		.clone()
		.unwrap();
	let state = store.state.lock().await;
	if committed {
		assert_eq!(pinned, new);
		assert_eq!(state[&resource][&new].1, "enabled");
		assert_eq!(state[&resource][&old].1, "disabled");
	} else {
		assert_eq!(pinned, old);
		assert_eq!(state[&resource][&new].1, "destroyed");
		assert_eq!(state[&resource][&old].1, "enabled");
	}
}

/// A later rotation can commit before a refused one is settled. The refused
/// version then has a lower number than the pin, and is still destroyed.
#[tokio::test]
async fn a_refused_version_is_destroyed_after_a_later_rotation() {
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await.provider_credential;
	let resource = store.resource(first.id);
	let mut refused = repo.0.lock().await.rows[&first.id].clone();
	refused.pinned_version = Some(
		crate::OutsideTx::test_root(async |outside| {
			store
				.add_version(outside, "alpha", &resource, &"refused-key-5678".into())
				.await
		})
		.await
		.unwrap(),
	);
	s.rotate(
		"alpha",
		first.id,
		first.revision,
		"replacement-key-5678".into(),
		"actor",
	)
	.await
	.unwrap();
	let ClaimOutcome::Acquired(claim) = s
		.repository
		.acquire_claim("alpha", CLAIM_LEASE_SECONDS)
		.await
		.unwrap()
	else {
		panic!("the rotation released its claim");
	};
	crate::OutsideTx::test_root(async |outside| {
		s.settle_failed_write(outside, claim, &refused).await
	})
	.await;
	let state = store.state.lock().await;
	let states: Vec<_> = (1..=3)
		.map(|n| state[&resource][&format!("{resource}/versions/{n}")].1)
		.collect();
	assert_eq!(states, ["disabled", "destroyed", "enabled"]);
}

#[tokio::test]
async fn committed_rotation_returns_metadata_and_reconciles_failed_old_version_cleanup() {
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await.provider_credential;
	let original = repo.0.lock().await.rows[&first.id].clone();
	*store.disable_failure.lock().await = Some("rotation-cleanup-error-canary".into());
	let rotated = s
		.rotate(
			"alpha",
			first.id,
			first.revision,
			"replacement-key-5678".into(),
			"actor",
		)
		.await
		.unwrap();
	assert_eq!(rotated.provider_credential.revision, first.revision + 1);
	assert_eq!(rotated.provider_credential.last4, "5678");
	assert_eq!(rotated.provider_credential.state, State::Active);
	assert_eq!(
		rotated.warnings,
		[
			"No spending limit is configured",
			"Provider Credential rotation committed; previous version cleanup is pending",
		]
	);
	// Only the provider's own finding concerns the key the user must review.
	assert_eq!(
		rotated.key_warnings().collect::<Vec<_>>(),
		["No spending limit is configured"]
	);
	let serialized = serde_json::to_string(&rotated).unwrap();
	assert!(!serialized.contains("rotation-cleanup-error-canary"));
	assert!(!serialized.contains("replacement-key"));
	let committed = repo.0.lock().await.rows[&first.id].clone();
	assert_eq!(committed.revision, rotated.provider_credential.revision);
	assert_ne!(committed.pinned_version, original.pinned_version);
	let old = original.pinned_version.unwrap();
	let new = committed.pinned_version.unwrap();
	assert!(
		crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
			.await
			.is_err()
	);
	{
		let versions = store.state.lock().await;
		assert_eq!(versions[&committed.secret_resource][&old].1, "enabled");
		assert_eq!(versions[&committed.secret_resource][&new].1, "enabled");
	}
	*store.disable_failure.lock().await = None;
	crate::OutsideTx::test_root(async |outside| s.reconcile(outside).await)
		.await
		.unwrap();
	let versions = store.state.lock().await;
	assert_eq!(versions[&committed.secret_resource][&old].1, "disabled");
	assert_eq!(versions[&committed.secret_resource][&new].1, "enabled");
	assert_eq!(
		repo.0.lock().await.rows[&first.id].revision,
		committed.revision
	);
}

#[tokio::test]
async fn reconciliation_pages_bound_work_and_reach_later_tenants_after_failures() {
	let (mut s, repo, store) = service();
	s.max_per_tenant = 100;
	let mut rows = Vec::new();
	for tenant in ["tenant-a", "tenant-b"] {
		for _ in 0..16 {
			rows.push(create(&s, tenant).await.provider_credential.id);
		}
	}
	rows.sort();
	// Leave an unpinned version on the first candidate, and simulate an outage.
	let first = repo.0.lock().await.rows[&rows[0]].clone();
	let uncommitted = crate::OutsideTx::test_root(async |outside| {
		store
			.add_version(
				outside,
				&first.tenant,
				&first.secret_resource,
				&"uncommitted-version-key".into(),
			)
			.await
	})
	.await
	.unwrap();
	// It follows the pinned version, so it is destroyed rather than disabled.
	*store.destroy_failure.lock().await = Some(uncommitted);
	let first_page =
		crate::OutsideTx::test_root(async |outside| s.reconcile_page(outside, None).await)
			.await
			.unwrap();
	assert_eq!(first_page.cleaned, 0);
	assert_eq!(first_page.failed, 1);
	assert_eq!(first_page.next, Some(rows[24]));
	assert_eq!(store.version_lists.lock().await.len(), 25);
	let second_page = crate::OutsideTx::test_root(async |outside| {
		s.reconcile_page(outside, first_page.next).await
	})
	.await
	.unwrap();
	assert_eq!(second_page.failed, 0);
	assert_eq!(second_page.next, None);
	let visited = store.version_lists.lock().await.clone();
	assert_eq!(visited.len(), 32);
	assert_eq!(
		visited
			.iter()
			.collect::<std::collections::BTreeSet<_>>()
			.len(),
		32
	);
	*store.destroy_failure.lock().await = None;
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile_page(outside, None).await)
			.await
			.unwrap()
			.failed,
		0
	);
}

#[tokio::test]
async fn revocation_commit_failure_has_no_external_effect_and_committed_cleanup_is_recoverable() {
	use crate::provider_access::{Context, KeylessAccess, Source, TenantAccess};
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await.provider_credential;
	let original = repo.0.lock().await.rows[&first.id].clone();
	crate::OutsideTx::test_root(async |outside| {
		store
			.add_version(
				outside,
				&original.tenant,
				&original.secret_resource,
				&"unpinned-key-5678".into(),
			)
			.await
	})
	.await
	.unwrap();
	repo.0.lock().await.commit_failure = true;
	assert!(
		crate::OutsideTx::test_root(async |outside| s
			.revoke(outside, "alpha", first.id, first.revision, "actor")
			.await)
		.await
		.is_err()
	);
	assert!(store.version_lists.lock().await.is_empty());
	{
		let data = repo.0.lock().await;
		assert_eq!(data.rows[&first.id].state, State::Active);
		assert_eq!(data.rows[&first.id].revision, first.revision);
		let versions = store.state.lock().await;
		assert!(
			versions[&original.secret_resource]
				.values()
				.all(|v| v.1 == "enabled")
		);
	}
	repo.0.lock().await.commit_failure = false;
	*store.disable_failure.lock().await = Some("cleanup-error-canary".into());
	let revoked = crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", first.id, first.revision, "actor")
			.await
	})
	.await
	.unwrap();
	assert_eq!(revoked.state, State::Revoked);
	assert_eq!(revoked.revision, first.revision + 1);
	assert_eq!(repo.0.lock().await.rows[&first.id].state, State::Revoked);
	assert!(
		!serde_json::to_string(&revoked)
			.unwrap()
			.contains("cleanup-error-canary")
	);
	let access = TenantAccess {
		keyless: KeylessAccess::default(),
		repository: Arc::new(repo.clone()),
		reader: Some(Arc::new(store.clone())),
		issuer: None,
	};
	let error = run_resolve(
		&access,
		&Context {
			data_protection: Default::default(),
			tenant: "alpha".into(),
			run: Some(Uuid::now_v7()),
			provider_credential_id: Some(first.id),
			maintenance: None,
			observation: None,
			inference: None,
		},
		Provider::Openrouter.base_url(),
		&Source::Tenant {
			provider: "openrouter".into(),
		},
	)
	.await
	.unwrap_err();
	assert!(error.to_string().contains("not active"));
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile_page(outside, None).await)
			.await
			.unwrap()
			.failed,
		1
	);
	*store.disable_failure.lock().await = None;
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| s.reconcile_page(outside, None).await)
			.await
			.unwrap()
			.failed,
		0
	);
	assert!(
		store.state.lock().await[&original.secret_resource]
			.values()
			.all(|v| v.1 == "disabled")
	);
	assert_eq!(
		repo.0.lock().await.rows[&first.id].revision,
		revoked.revision
	);
}

#[tokio::test]
async fn deletion_commit_failure_preserves_metadata_and_key_material() {
	let (s, repo, store) = service();
	let first = create(&s, "alpha").await.provider_credential;
	let original = repo.0.lock().await.rows[&first.id].clone();
	repo.0.lock().await.commit_failure = true;
	assert!(
		crate::OutsideTx::test_root(async |outside| s
			.delete(outside, "alpha", first.id, first.revision, "actor")
			.await)
		.await
		.is_err()
	);
	assert!(store.version_lists.lock().await.is_empty());
	let data = repo.0.lock().await;
	assert_eq!(data.rows[&first.id].state, State::Active);
	assert_eq!(data.rows[&first.id].revision, first.revision);
	assert_eq!(data.rows[&first.id].pinned_version, original.pinned_version);
	assert!(
		data.events
			.iter()
			.all(|(_, event, _)| event != "provider_credential.deleted")
	);
	assert!(
		store.state.lock().await[&original.secret_resource]
			.values()
			.all(|v| v.1 == "enabled")
	);
}

#[tokio::test]
async fn deleted_intent_recovers_partial_destruction_secret_deletion_and_final_commit_failures() {
	use std::sync::atomic::Ordering;
	for failure in ["destroy", "delete", "commit"] {
		let (s, repo, store) = service();
		let first = create(&s, "alpha").await.provider_credential;
		let original = repo.0.lock().await.rows[&first.id].clone();
		let extra = crate::OutsideTx::test_root(async |outside| {
			store
				.add_version(
					outside,
					&original.tenant,
					&original.secret_resource,
					&"extra-key-5678".into(),
				)
				.await
		})
		.await
		.unwrap();
		match failure {
			"destroy" => *store.destroy_failure.lock().await = Some(extra.clone()),
			"delete" => *store.delete_failure.lock().await = true,
			"commit" => *store.fail_commit_after_delete.lock().await = Some(repo.1.clone()),
			_ => unreachable!(),
		}
		let deleted = crate::OutsideTx::test_root(async |outside| {
			s.delete(outside, "alpha", first.id, first.revision, "actor")
				.await
		})
		.await
		.unwrap();
		assert_eq!(deleted.state, State::Deleted);
		assert_eq!(deleted.revision, first.revision + 1);
		assert!(
			!serde_json::to_string(&deleted)
				.unwrap()
				.contains("error-canary")
		);
		{
			let data = repo.0.lock().await;
			let row = &data.rows[&first.id];
			assert_eq!(row.state, State::Deleted);
			assert_eq!(row.pinned_version, original.pinned_version);
			assert!(row.require_active().is_err());
			assert_eq!(
				data.events
					.iter()
					.filter(|(_, e, _)| e == "provider_credential.deleted")
					.count(),
				1
			);
			assert_eq!(
				data.events
					.iter()
					.filter(|(_, e, _)| e == "provider_credential.cleanup_completed")
					.count(),
				0
			);
		}
		if failure == "destroy" {
			let secrets = store.state.lock().await;
			assert_eq!(
				secrets[&original.secret_resource][original.pinned_version.as_ref().unwrap()].1,
				"destroyed"
			);
			assert_eq!(secrets[&original.secret_resource][&extra].1, "enabled");
		} else if failure == "delete" {
			assert!(
				store.state.lock().await[&original.secret_resource]
					.values()
					.all(|v| v.1 == "destroyed")
			);
		} else {
			assert!(
				!store
					.state
					.lock()
					.await
					.contains_key(&original.secret_resource)
			);
		}
		*store.destroy_failure.lock().await = None;
		*store.delete_failure.lock().await = false;
		*store.fail_commit_after_delete.lock().await = None;
		repo.1.store(false, Ordering::SeqCst);
		// A restarted service has only persisted metadata as its cleanup inventory.
		let restarted = Service {
			repository: Arc::new(repo.clone()),
			store: Arc::new(store.clone()),
			validator: Arc::new(Validator),
			exchange: Arc::new(NoExchange),
			fingerprint_key: "test-fingerprint-root-key".into(),
			max_per_tenant: 2,
			supplied_keys: false,
		};
		let page = crate::OutsideTx::test_root(async |outside| {
			restarted.reconcile_page(outside, None).await
		})
		.await
		.unwrap();
		assert_eq!(page.cleaned, 1);
		assert_eq!(page.failed, 0);
		assert!(
			!store
				.state
				.lock()
				.await
				.contains_key(&original.secret_resource)
		);
		let data = repo.0.lock().await;
		assert_eq!(data.rows[&first.id].state, State::Deleted);
		assert_eq!(data.rows[&first.id].revision, deleted.revision);
		assert_eq!(data.rows[&first.id].pinned_version, None);
		assert_eq!(
			data.events
				.iter()
				.filter(|(_, e, _)| e == "provider_credential.deleted")
				.count(),
			1
		);
		assert_eq!(
			data.events
				.iter()
				.filter(|(_, e, _)| e == "provider_credential.cleanup_completed")
				.count(),
			1
		);
		drop(data);
		assert!(
			repo.reconciliation_candidates(None, 25)
				.await
				.unwrap()
				.is_empty()
		);
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| restarted
				.reconcile_page(outside, None)
				.await)
			.await
			.unwrap()
			.cleaned,
			0
		);
	}
}

/// A fake exchange that issues one key per code and rejects everything else.
struct CodeExchange {
	keys: std::sync::Mutex<BTreeMap<String, String>>,
	verifier: String,
	calls: std::sync::atomic::AtomicUsize,
}
impl CodeExchange {
	fn new(codes: &[(&str, &str)]) -> Self {
		Self {
			keys: std::sync::Mutex::new(
				codes
					.iter()
					.map(|(code, key)| (code.to_string(), key.to_string()))
					.collect(),
			),
			verifier: "fixture-verifier".into(),
			calls: Default::default(),
		}
	}
}
#[async_trait]
impl crate::provider_authorization::Exchange for CodeExchange {
	async fn exchange(
		&self,
		_: Provider,
		code: &str,
		verifier: &SecretString,
	) -> Result<SecretString> {
		self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		if verifier.expose_secret() != self.verifier {
			return Err(Error::Invalid("Provider Authorization was rejected".into()));
		}
		// Codes are single-use, as at the provider.
		self.keys
			.lock()
			.unwrap()
			.remove(code)
			.map(SecretString::from)
			.ok_or_else(|| Error::Invalid("Provider Authorization was rejected".into()))
	}
}
fn authorizing(codes: &[(&str, &str)]) -> (Service, Repo, FakeStore, Arc<CodeExchange>) {
	let (mut s, repo, store) = service();
	let exchange = Arc::new(CodeExchange::new(codes));
	s.exchange = exchange.clone();
	(s, repo, store, exchange)
}
#[tokio::test]
async fn authorization_connects_and_reconnects_with_a_deep_link_digest() {
	let (s, repo, store, _) = authorizing(&[
		("first-code", "sk-or-v1-first-issued-key"),
		("second-code", "sk-or-v1-second-issued-key"),
	]);
	let verifier = SecretString::from("fixture-verifier");
	let id = Uuid::now_v7();
	let connected = crate::OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id },
			"first-code",
			&verifier,
			"actor",
		)
		.await
	})
	.await
	.unwrap()
	.provider_credential;
	assert_eq!(connected.id, id);
	assert_eq!(connected.state, State::Active);
	let digest = crate::provider_authorization::key_digest(&"sk-or-v1-first-issued-key".into());
	assert_eq!(
		connected.key_settings_url.as_deref(),
		Some(format!("https://openrouter.ai/keys/{digest}").as_str())
	);
	let reconnected = crate::OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Reconnect {
				id,
				expected_revision: connected.revision,
			},
			"second-code",
			&verifier,
			"actor",
		)
		.await
	})
	.await
	.unwrap();
	// The replaced key stays live at the provider; its settings page is reported
	// once, because the row now records only the new digest.
	assert_eq!(
		reconnected.previous_key_settings_url,
		connected.key_settings_url
	);
	let reconnected = reconnected.provider_credential;
	assert_eq!(reconnected.id, id);
	assert!(reconnected.rotated_at.is_some());
	assert_ne!(reconnected.key_settings_url, connected.key_settings_url);
	assert_eq!(store.state.lock().await[&store.resource(id)].len(), 2);
	assert_eq!(
		repo.0.lock().await.rows[&id].key_digest.as_deref(),
		Some(
			crate::provider_authorization::key_digest(&"sk-or-v1-second-issued-key".into())
				.as_str()
		)
	);
}
#[tokio::test]
async fn rejected_or_replayed_codes_and_wrong_verifiers_store_nothing() {
	let (s, repo, store, _) = authorizing(&[("only-code", "sk-or-v1-issued-key")]);
	let wrong = SecretString::from("wrong-verifier");
	let failure = crate::OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id: Uuid::now_v7() },
			"only-code",
			&wrong,
			"actor",
		)
		.await
	})
	.await
	.unwrap_err();
	// No key was issued, so there is nothing to clean up at the provider.
	assert!(failure.key_settings_url.is_none());
	let failure = crate::OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id: Uuid::now_v7() },
			"expired-code",
			&"fixture-verifier".into(),
			"actor",
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(failure.key_settings_url.is_none());
	assert!(repo.0.lock().await.rows.is_empty());
	assert!(store.state.lock().await.is_empty());
}
#[tokio::test]
async fn failures_after_the_exchange_report_the_issued_key_settings_page() {
	// The provider issues a key that the write path then refuses.
	let (s, repo, store, _) = authorizing(&[("code", "bad")]);
	let failure = crate::OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id: Uuid::now_v7() },
			"code",
			&"fixture-verifier".into(),
			"actor",
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(matches!(failure.error, Error::Invalid(_)));
	let digest = crate::provider_authorization::key_digest(&"bad".into());
	assert_eq!(
		failure.key_settings_url.as_deref(),
		Some(format!("https://openrouter.ai/keys/{digest}").as_str())
	);
	assert!(repo.0.lock().await.rows.is_empty());
	assert!(store.state.lock().await.is_empty());
}
#[tokio::test]
async fn refusals_that_the_write_would_make_happen_before_a_key_is_issued() {
	let (s, _, _, exchange) = authorizing(&[]);
	create(&s, "alpha").await;
	let existing = create(&s, "alpha").await.provider_credential;
	let verifier = SecretString::from("fixture-verifier");
	// Quota reached (max_per_tenant = 2).
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| s
			.authorize(
				outside,
				"alpha",
				Provider::Openrouter,
				Target::Connect { id: Uuid::now_v7() },
				"code",
				&verifier,
				"actor",
			)
			.await)
		.await,
		Err(AuthorizationFailure {
			error: Error::Conflict(_),
			key_settings_url: None,
		})
	));
	// Stale reconnect revision.
	assert!(
		crate::OutsideTx::test_root(async |outside| s
			.authorize(
				outside,
				"alpha",
				Provider::Openrouter,
				Target::Reconnect {
					id: existing.id,
					expected_revision: existing.revision - 1,
				},
				"code",
				&verifier,
				"actor",
			)
			.await)
		.await
		.is_err()
	);
	assert_eq!(exchange.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn purge_ends_every_credential_of_one_tenant_bound_or_not_and_resumes_after_a_failure() {
	// Arrange: a bound credential, a revoked one and a pending one in alpha, one in beta.
	let (s, repo, store) = service();
	let (mut alpha, mut beta) = (None, None);
	for (tenant, slot) in [("alpha", &mut alpha), ("beta", &mut beta)] {
		*slot = Some(create(&s, tenant).await.provider_credential.id);
	}
	let (alpha, beta) = (alpha.unwrap(), beta.unwrap());
	s.bind("alpha", Provider::Openrouter, alpha, 0, "actor")
		.await
		.unwrap();
	let revoked = create(&s, "alpha").await.provider_credential.id;
	crate::OutsideTx::test_root(async |outside| {
		s.revoke(outside, "alpha", revoked, 2, "actor").await
	})
	.await
	.unwrap();
	let pending = Uuid::now_v7();
	let mut row = repo.0.lock().await.rows[&alpha].clone();
	row.id = pending;
	row.state = State::Pending;
	row.pinned_version = None;
	row.secret_resource = store.resource(pending);
	repo.0.lock().await.rows.insert(pending, row);
	crate::OutsideTx::test_root(async |outside| store.create(outside, "alpha", pending).await)
		.await
		.unwrap();
	// Act: the first attempt cannot delete the secrets.
	*store.delete_failure.lock().await = true;
	assert!(
		crate::OutsideTx::test_root(async |outside| s
			.purge_tenant(outside, "alpha", "purge")
			.await)
		.await
		.is_err()
	);
	*store.delete_failure.lock().await = false;
	crate::OutsideTx::test_root(async |outside| s.purge_tenant(outside, "alpha", "purge").await)
		.await
		.unwrap();
	// Assert: every alpha credential is deleted with no secret left, beta's is untouched.
	let data = repo.0.lock().await;
	for id in [alpha, revoked, pending] {
		assert_eq!(data.rows[&id].state, State::Deleted);
		assert!(data.rows[&id].pinned_version.is_none());
		assert!(!store.state.lock().await.contains_key(&store.resource(id)));
	}
	assert_eq!(data.rows[&beta].state, State::Active);
	assert!(store.state.lock().await.contains_key(&store.resource(beta)));
}
#[tokio::test(start_paused = true)]
async fn a_purge_fails_while_another_worker_holds_the_claim_of_a_deleted_credential() {
	// Arrange: the credential is marked Deleted, its Key Material is still stored.
	let (s, repo, store) = service();
	let id = create(&s, "alpha").await.provider_credential.id;
	{
		let mut data = repo.0.lock().await;
		let row = data.rows.get_mut(&id).unwrap();
		row.state = State::Deleted;
		row.revision += 1;
		assert!(row.pinned_version.is_some());
		data.claim_busy = true;
	}
	// Act and assert: the purge does not report success over the stored key.
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| s
			.purge_tenant(outside, "alpha", "purge")
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	assert!(store.state.lock().await.contains_key(&store.resource(id)));
	// The next purge finishes the work.
	repo.0.lock().await.claim_busy = false;
	crate::OutsideTx::test_root(async |outside| s.purge_tenant(outside, "alpha", "purge").await)
		.await
		.unwrap();
	assert!(repo.0.lock().await.rows[&id].pinned_version.is_none());
	assert!(!store.state.lock().await.contains_key(&store.resource(id)));
}
#[tokio::test]
async fn supplied_keys_are_refused_unless_the_deployment_accepts_them() {
	let (s, repo, store) = service();
	let refused = crate::OutsideTx::test_root(async |outside| {
		s.supply(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id: Uuid::now_v7() },
			"pasted-provider-key-1234".into(),
			KeyOrigin::Pasted,
			"actor",
		)
		.await
	})
	.await;
	assert!(
		matches!(refused, Err(Error::Conflict(ref code)) if code == "SUPPLIED_KEYS_UNAVAILABLE"),
		"{refused:?}"
	);
	assert!(repo.0.lock().await.rows.is_empty());
	assert!(store.state.lock().await.is_empty());
}
#[tokio::test]
async fn supplied_keys_record_their_origin_and_keep_no_digest() {
	let (mut s, repo, _store) = service();
	s.supplied_keys = true;
	let id = Uuid::now_v7();
	let pasted = crate::OutsideTx::test_root(async |outside| {
		s.supply(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Connect { id },
			"pasted-provider-key-1234".into(),
			KeyOrigin::Pasted,
			"alice",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(pasted.provider_credential.key_origin, KeyOrigin::Pasted);
	assert_eq!(pasted.provider_credential.last4, "1234");
	assert!(pasted.provider_credential.key_settings_url.is_none());
	assert!(repo.0.lock().await.rows[&id].key_digest.is_none());
	// A new version from the host replaces the recorded origin.
	let replaced = crate::OutsideTx::test_root(async |outside| {
		s.supply(
			outside,
			"alpha",
			Provider::Openrouter,
			Target::Reconnect {
				id,
				expected_revision: pasted.provider_credential.revision,
			},
			"host-provider-key-5678".into(),
			KeyOrigin::HostAccess,
			"host_access",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		replaced.provider_credential.key_origin,
		KeyOrigin::HostAccess
	);
	assert_eq!(replaced.provider_credential.last4, "5678");
	// Provider Authorization never arrives through this path, and a Plan
	// Connection entry holds no Provider Credential.
	for (provider, origin) in [
		(Provider::Openrouter, KeyOrigin::Authorization),
		(Provider::Chatgpt, KeyOrigin::Pasted),
	] {
		assert!(
			crate::OutsideTx::test_root(async |outside| s
				.supply(
					outside,
					"alpha",
					provider,
					Target::Connect { id: Uuid::now_v7() },
					"another-provider-key".into(),
					origin,
					"alice",
				)
				.await)
			.await
			.is_err()
		);
	}
	// Metadata never carries the key.
	let json = serde_json::to_string(&replaced).unwrap();
	assert!(json.contains("\"key_origin\":\"host_access\""));
	assert!(!json.contains("host-provider-key"));
}

/// Listing the Store outlasted the claim and a rotation committed meanwhile.
#[tokio::test]
async fn a_cleanup_whose_claim_expired_keeps_the_rotated_key() {
	// Arrange
	let (service, repo, store) = service();
	let id = create(&service, "alpha").await.provider_credential.id;
	*store.overtaking.lock().await = Some(repo.clone());
	// Act
	let result =
		crate::OutsideTx::test_root(async |outside| service.reconcile_page(outside, None).await)
			.await
			.unwrap();
	// Assert
	assert_eq!(result.failed, 1);
	let pinned = repo.0.lock().await.rows[&id].pinned_version.clone();
	let state = store.state.lock().await;
	let versions = &state[&store.resource(id)];
	assert_eq!(versions.len(), 2);
	assert_eq!(versions[&pinned.unwrap()].1, "enabled");
}
