use super::*;
use aidash_domain::ForbiddenReason;
use serde_json::json;
use std::sync::Mutex;

/// The generation and owner token of each person's claim, by Tenant and person.
type Claims = BTreeMap<(String, String), (i64, Option<Uuid>)>;

#[derive(Clone, Default)]
struct Memory {
	rows: Arc<Mutex<Vec<SiteSignin>>>,
	claims: Arc<Mutex<Claims>>,
	// resource -> version number -> value
	values: Arc<Mutex<BTreeMap<String, BTreeMap<u32, String>>>>,
	/// The caller's authority ended before the deletion.
	refused: Arc<std::sync::atomic::AtomicBool>,
	/// The next commit fails: rolled back, or applied without an answer.
	failing: Arc<Mutex<Option<Failing>>>,
	/// While the next save lists the Store, its claim expires and another save
	/// stores and pins this value.
	overtaking: Arc<Mutex<Option<String>>>,
}
#[derive(Clone, Copy)]
enum Failing {
	RolledBack,
	Unanswered,
}
impl Memory {
	fn check_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()> {
		let claims = self.claims.lock().unwrap();
		match claims.get(&(tenant.into(), subject.into())) {
			Some((generation, Some(token)))
				if *generation == claim.generation && *token == claim.owner_token =>
			{
				Ok(())
			}
			_ => Err(Error::Conflict("Saved Site Sign-in claim lost".into())),
		}
	}
	fn maybe_fail(&self, apply: impl FnOnce(&mut Vec<SiteSignin>)) -> Result<()> {
		let failure = self.failing.lock().unwrap().take();
		match failure {
			None => {
				apply(&mut self.rows.lock().unwrap());
				Ok(())
			}
			Some(Failing::RolledBack) => Err(Error::Internal("connection lost".into())),
			Some(Failing::Unanswered) => {
				apply(&mut self.rows.lock().unwrap());
				Err(Error::Internal("connection lost".into()))
			}
		}
	}
}
#[async_trait]
impl Repository for Memory {
	async fn list(&self, tenant: &str, subject: &str) -> Result<Vec<SiteSignin>> {
		Ok(self
			.rows
			.lock()
			.unwrap()
			.iter()
			.filter(|r| r.tenant == tenant && r.subject == subject)
			.cloned()
			.collect())
	}
	async fn acquire_claim(
		&self,
		tenant: &str,
		subject: &str,
		_lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		let mut claims = self.claims.lock().unwrap();
		let entry = claims
			.entry((tenant.into(), subject.into()))
			.or_insert((0, None));
		if entry.1.is_some() {
			return Ok(ClaimOutcome::Busy);
		}
		entry.0 += 1;
		let token = Uuid::new_v4();
		entry.1 = Some(token);
		Ok(ClaimOutcome::Acquired(Claim {
			owner_token: token,
			generation: entry.0,
		}))
	}
	async fn release_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()> {
		let mut claims = self.claims.lock().unwrap();
		if let Some(entry) = claims.get_mut(&(tenant.into(), subject.into()))
			&& entry.0 == claim.generation
			&& entry.1 == Some(claim.owner_token)
		{
			entry.1 = None;
		}
		Ok(())
	}
	async fn list_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
	) -> Result<Vec<SiteSignin>> {
		self.check_claim(tenant, subject, claim)?;
		self.list(tenant, subject).await
	}
	async fn upsert_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		row: &SiteSignin,
	) -> Result<()> {
		self.check_claim(tenant, subject, claim)?;
		let row = row.clone();
		self.maybe_fail(|rows| {
			rows.retain(|r| r.id != row.id);
			rows.push(row);
		})
	}
	async fn mark_deleted_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		ids: &[Uuid],
	) -> Result<()> {
		if self.refused.load(std::sync::atomic::Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		self.check_claim(tenant, subject, claim)?;
		self.maybe_fail(|rows| {
			for row in rows
				.iter_mut()
				.filter(|r| r.tenant == tenant && r.subject == subject && ids.contains(&r.id))
			{
				row.pinned_version.clear();
				row.size_bytes = 0;
			}
		})
	}
	async fn remove_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<()> {
		self.check_claim(tenant, subject, claim)?;
		self.rows.lock().unwrap().retain(|r| r.id != id);
		Ok(())
	}
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>> {
		let mut subjects: Vec<_> = self
			.rows
			.lock()
			.unwrap()
			.iter()
			.filter(|r| r.tenant == tenant)
			.map(|r| r.subject.clone())
			.collect();
		subjects.sort();
		subjects.dedup();
		Ok(subjects)
	}
}
#[async_trait]
impl Store for Memory {
	fn resource(&self, id: Uuid) -> String {
		format!("test/{id}")
	}
	async fn create(&self, _outside: &mut crate::OutsideTx, _: &str, _: Uuid) -> Result<()> {
		unreachable!()
	}
	async fn create_site_signin(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		id: Uuid,
	) -> Result<()> {
		self.values
			.lock()
			.unwrap()
			.insert(self.site_signin_resource(id), BTreeMap::new());
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		resource: &str,
		value: &SecretString,
	) -> Result<String> {
		let mut values = self.values.lock().unwrap();
		let versions = values.get_mut(resource).unwrap();
		let n = versions.keys().max().map_or(1, |n| n + 1);
		versions.insert(n, value.expose_secret().to_owned());
		Ok(format!("{resource}/versions/{n}"))
	}
	async fn versions(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		let overtaking = self.overtaking.lock().unwrap().take();
		if let Some(value) = overtaking {
			for (generation, owner) in self.claims.lock().unwrap().values_mut() {
				*generation += 1;
				*owner = Some(Uuid::new_v4());
			}
			let mut values = self.values.lock().unwrap();
			let versions = values.get_mut(resource).unwrap();
			let number = versions.keys().max().map_or(1, |number| number + 1);
			versions.insert(number, value);
			for row in self.rows.lock().unwrap().iter_mut() {
				if row.secret_resource == resource {
					row.pinned_version = format!("{resource}/versions/{number}");
				}
			}
		}
		Ok(self
			.values
			.lock()
			.unwrap()
			.get(resource)
			.map(|v| {
				v.keys()
					.map(|n| format!("{resource}/versions/{n}"))
					.collect()
			})
			.unwrap_or_default())
	}
	async fn disable(&self, _outside: &mut crate::OutsideTx, _: &str, _: &str) -> Result<()> {
		Ok(())
	}
	async fn destroy(&self, _outside: &mut crate::OutsideTx, _: &str, version: &str) -> Result<()> {
		let (resource, n) = version.rsplit_once("/versions/").unwrap();
		if let Some(v) = self.values.lock().unwrap().get_mut(resource) {
			v.remove(&n.parse().unwrap());
		}
		Ok(())
	}
	async fn delete(&self, _outside: &mut crate::OutsideTx, _: &str, resource: &str) -> Result<()> {
		self.values.lock().unwrap().remove(resource);
		Ok(())
	}
}
#[async_trait]
impl KeyMaterialReader for Memory {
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
		let n: u32 = version.rsplit('/').next().unwrap().parse().unwrap();
		self.values
			.lock()
			.unwrap()
			.get(resource)
			.and_then(|v| v.get(&n))
			.map(|v| SecretString::from(v.clone()))
			.ok_or_else(|| Error::Invalid("missing".into()))
	}
}

fn service() -> (Service, Memory) {
	let memory = Memory::default();
	(
		Service {
			repository: Arc::new(memory.clone()),
			store: Arc::new(memory.clone()),
			reader: Some(Arc::new(memory.clone())),
		},
		memory,
	)
}
fn cookie(name: &str, domain: &str, value: &str) -> Value {
	json!({"name":name,"value":value,"domain":domain,"path":"/","expires":-1,
		"httpOnly":true,"secure":true,"sameSite":"Lax"})
}
fn state(cookies: Vec<Value>) -> Value {
	json!({"cookies":cookies,"origins":[]})
}
fn names(state: &Value) -> Vec<String> {
	let mut names: Vec<_> = state["cookies"]
		.as_array()
		.unwrap()
		.iter()
		.map(|c| {
			format!(
				"{}={}",
				c["name"].as_str().unwrap(),
				c["value"].as_str().unwrap()
			)
		})
		.collect();
	names.sort();
	names
}

#[tokio::test]
async fn nothing_is_loaded_for_a_person_without_sign_ins() {
	// Arrange
	let (service, _) = service();
	// Act
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap();
	// Assert
	assert!(loaded.is_none());
}

#[rstest::rstest]
#[case::rolled_back(Failing::RolledBack, "old")]
#[case::unanswered(Failing::Unanswered, "new")]
#[tokio::test]
async fn a_failed_save_leaves_only_the_values_that_are_pinned(
	#[case] failing: Failing,
	#[case] kept: &str,
) {
	// Arrange
	let (service, memory) = service();
	let old = state(vec![cookie("a", "example.com", "old")]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &old).await
	})
	.await
	.unwrap();
	let new = state(vec![
		cookie("a", "example.com", "new"),
		cookie("b", "other.org", "new"),
	]);
	*memory.failing.lock().unwrap() = Some(failing);
	// Act
	assert!(
		crate::OutsideTx::test_root(async |outside| service
			.save(outside, "t", "alice", None, &new)
			.await)
		.await
		.is_err()
	);
	// Assert
	let rows = memory.rows.lock().unwrap().len();
	let values = memory.values.lock().unwrap().clone();
	assert_eq!(values.len(), rows, "a resource without a row is gone");
	assert!(values.values().all(|versions| versions.len() == 1));
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert!(names(&loaded).contains(&format!("a={kept}")));
}

/// A slow cleanup outlives its claim. What another save pinned meanwhile stays.
#[tokio::test]
async fn a_cleanup_whose_claim_expired_keeps_the_newer_value() {
	// Arrange
	let (service, memory) = service();
	let first = state(vec![cookie("a", "example.com", "first")]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &first).await
	})
	.await
	.unwrap();
	let newer = state(vec![cookie("a", "example.com", "newer")]);
	*memory.overtaking.lock().unwrap() = Some(newer.to_string());
	// Act
	let second = state(vec![cookie("a", "example.com", "second")]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &second).await
	})
	.await
	.unwrap();
	// Assert
	assert!(memory.overtaking.lock().unwrap().is_none());
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(names(&loaded), ["a=newer"]);
}

/// A save that removes one site and changes another is refused as a whole: the
/// removed site keeps its value, because its row still names it.
#[tokio::test]
async fn a_failed_save_keeps_the_site_it_was_going_to_remove() {
	// Arrange
	let (service, memory) = service();
	let old = state(vec![
		cookie("a", "example.com", "old"),
		cookie("b", "other.org", "old"),
	]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &old).await
	})
	.await
	.unwrap();
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	let new = state(vec![cookie("b", "other.org", "new")]);
	*memory.failing.lock().unwrap() = Some(Failing::RolledBack);
	// Act
	let failed = crate::OutsideTx::test_root(async |outside| {
		service
			.save(outside, "t", "alice", Some(&loaded), &new)
			.await
	})
	.await;
	// Assert
	assert!(failed.is_err());
	let kept =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(names(&kept), ["a=old", "b=old"]);
	// Act
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(outside, "t", "alice", Some(&loaded), &new)
			.await
	})
	.await
	.unwrap();
	// Assert
	let kept =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(names(&kept), ["b=new"]);
	assert_eq!(memory.rows.lock().unwrap().len(), 1);
	assert_eq!(memory.values.lock().unwrap().len(), 1);
}

/// A deletion that did not commit destroys nothing. One whose answer was lost
/// hides the sign-in at once and is finished by the next save.
#[rstest::rstest]
#[case::rolled_back(Failing::RolledBack, 1)]
#[case::unanswered(Failing::Unanswered, 0)]
#[tokio::test]
async fn a_failed_deletion_destroys_only_what_it_recorded(
	#[case] failing: Failing,
	#[case] listed: usize,
) {
	// Arrange
	let (service, memory) = service();
	let example = state(vec![cookie("a", "example.com", "1")]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &example).await
	})
	.await
	.unwrap();
	*memory.failing.lock().unwrap() = Some(failing);
	// Act
	let failed = crate::OutsideTx::test_root(async |outside| {
		service.delete_person(outside, "t", "alice").await
	})
	.await;
	// Assert
	assert!(failed.is_err());
	assert_eq!(service.list("t", "alice").await.unwrap().len(), listed);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.is_some(),
		listed == 1
	);
	assert_eq!(memory.values.lock().unwrap().len(), 1);
	// Act
	let other = state(vec![cookie("b", "other.org", "2")]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &other).await
	})
	.await
	.unwrap();
	// Assert
	assert_eq!(memory.rows.lock().unwrap().len(), listed + 1);
	assert_eq!(memory.values.lock().unwrap().len(), listed + 1);
}

#[tokio::test]
async fn a_saved_state_loads_for_that_person_only() {
	// Arrange
	let (service, _) = service();
	let current = state(vec![
		cookie("a", "example.com", "1"),
		cookie("b", "other.org", "2"),
	]);
	// Act
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &current).await
	})
	.await
	.unwrap();
	let alice =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	// Assert
	assert_eq!(names(&alice), ["a=1", "b=2"]);
	assert!(
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "bob").await)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		crate::OutsideTx::test_root(async |outside| service
			.load(outside, "other-tenant", "alice")
			.await)
		.await
		.unwrap()
		.is_none()
	);
}

#[tokio::test]
async fn list_names_domains_and_never_values() {
	// Arrange
	let (service, _) = service();
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				None,
				&state(vec![cookie("a", ".login.example.com", "SECRET")]),
			)
			.await
	})
	.await
	.unwrap();
	// Act
	let listed = service.list("t", "alice").await.unwrap();
	// Assert
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].domain, "example.com");
	assert!(!serde_json::to_string(&listed).unwrap().contains("SECRET"));
}

#[tokio::test]
async fn saving_merges_with_what_another_run_saved_and_drops_removed_cookies() {
	// Arrange
	let (service, _) = service();
	let first = state(vec![
		cookie("a", "example.com", "1"),
		cookie("gone", "example.com", "x"),
	]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &first).await
	})
	.await
	.unwrap();
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	// another Run saves a new cookie meanwhile
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				Some(&loaded),
				&state(vec![
					cookie("a", "example.com", "1"),
					cookie("gone", "example.com", "x"),
					cookie("other-run", "example.com", "y"),
				]),
			)
			.await
	})
	.await
	.unwrap();
	// Act: this Run's browser lost `gone` and renewed `a`
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				Some(&loaded),
				&state(vec![cookie("a", "example.com", "2")]),
			)
			.await
	})
	.await
	.unwrap();
	let merged =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	// Assert
	assert_eq!(names(&merged), ["a=2", "other-run=y"]);
}

#[tokio::test]
async fn a_save_keeps_one_version_per_site() {
	// Arrange
	let (service, memory) = service();
	// Act
	for value in ["1", "2", "3"] {
		crate::OutsideTx::test_root(async |outside| {
			service
				.save(
					outside,
					"t",
					"alice",
					None,
					&state(vec![cookie("a", "example.com", value)]),
				)
				.await
		})
		.await
		.unwrap();
	}
	// Assert
	let values = memory.values.lock().unwrap();
	assert_eq!(values.len(), 1);
	assert_eq!(values.values().next().unwrap().len(), 1);
}

#[tokio::test]
async fn a_state_over_the_cap_is_refused_and_changes_nothing() {
	// Arrange
	let (service, memory) = service();
	let big = "x".repeat(model::MAX_STATE_BYTES);
	// Act
	let refused = crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				None,
				&state(vec![cookie("a", "example.com", &big)]),
			)
			.await
	})
	.await;
	// Assert
	assert!(matches!(refused, Err(Error::Invalid(_))));
	assert!(memory.rows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_value_that_is_not_a_storage_state_is_refused_without_echoing_it() {
	// Arrange
	let (service, _) = service();
	// Act
	let refused = crate::OutsideTx::test_root(async |outside| {
		service
			.save(outside, "t", "alice", None, &json!({"cookies":"SECRET"}))
			.await
	})
	.await
	.unwrap_err();
	// Assert
	assert!(!refused.to_string().contains("SECRET"));
}

#[tokio::test]
async fn deleting_a_domain_destroys_its_value_and_keeps_other_sites() {
	// Arrange
	let (service, memory) = service();
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				None,
				&state(vec![
					cookie("a", "example.com", "1"),
					cookie("b", "other.org", "2"),
				]),
			)
			.await
	})
	.await
	.unwrap();
	// A deletion whose authority ended destroys nothing.
	memory
		.refused
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let refused = crate::OutsideTx::test_root(async |outside| {
		service.delete_person(outside, "t", "alice").await
	})
	.await;
	assert!(matches!(
		refused,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(memory.values.lock().unwrap().len(), 2);
	assert_eq!(service.list("t", "alice").await.unwrap().len(), 2);
	memory
		.refused
		.store(false, std::sync::atomic::Ordering::SeqCst);
	// Act
	let deleted = crate::OutsideTx::test_root(async |outside| {
		service
			.delete_domain(outside, "t", "alice", "Login.Example.com")
			.await
	})
	.await
	.unwrap();
	// Assert
	assert_eq!(deleted.deleted, 1);
	assert_eq!(memory.values.lock().unwrap().len(), 1);
	let kept =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(names(&kept), ["b=2"]);
}

#[tokio::test]
async fn a_site_deleted_while_a_run_ran_is_not_saved_back_at_its_end() {
	// Arrange: a Run loads two sites, and the person deletes one while it runs.
	let (service, _memory) = service();
	let first = state(vec![
		cookie("a", "example.com", "1"),
		cookie("b", "other.org", "2"),
	]);
	crate::OutsideTx::test_root(async |outside| {
		service.save(outside, "t", "alice", None, &first).await
	})
	.await
	.unwrap();
	let loaded =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		service
			.delete_domain(outside, "t", "alice", "example.com")
			.await
	})
	.await
	.unwrap();
	// Act: the Run ends with the browser still holding both, plus a new site.
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				Some(&loaded),
				&state(vec![
					cookie("a", "example.com", "1"),
					cookie("b", "other.org", "3"),
					cookie("c", "new.net", "4"),
				]),
			)
			.await
	})
	.await
	.unwrap();
	// Assert
	let kept =
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(names(&kept), ["b=3", "c=4"]);
}

#[tokio::test]
async fn deleting_a_person_or_a_tenant_removes_every_value() {
	// Arrange
	let (service, memory) = service();
	for person in ["alice", "bob"] {
		crate::OutsideTx::test_root(async |outside| {
			service
				.save(
					outside,
					"t",
					person,
					None,
					&state(vec![cookie("a", "example.com", "1")]),
				)
				.await
		})
		.await
		.unwrap();
	}
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"u",
				"alice",
				None,
				&state(vec![cookie("a", "example.com", "1")]),
			)
			.await
	})
	.await
	.unwrap();
	// Act
	let person = crate::OutsideTx::test_root(async |outside| {
		service.delete_person(outside, "t", "alice").await
	})
	.await
	.unwrap();
	let tenant =
		crate::OutsideTx::test_root(async |outside| service.delete_tenant(outside, "t").await)
			.await
			.unwrap();
	// Assert
	assert_eq!((person.deleted, tenant.deleted), (1, 1));
	assert_eq!(memory.rows.lock().unwrap().len(), 1);
	assert_eq!(memory.values.lock().unwrap().len(), 1);
	assert!(
		crate::OutsideTx::test_root(async |outside| service.load(outside, "u", "alice").await)
			.await
			.unwrap()
			.is_some()
	);
}

#[tokio::test]
async fn without_a_reader_nothing_is_loaded_or_saved() {
	// Arrange
	let (mut service, memory) = service();
	service.reader = None;
	// Act
	crate::OutsideTx::test_root(async |outside| {
		service
			.save(
				outside,
				"t",
				"alice",
				None,
				&state(vec![cookie("a", "example.com", "1")]),
			)
			.await
	})
	.await
	.unwrap();
	// Assert
	assert!(
		crate::OutsideTx::test_root(async |outside| service.load(outside, "t", "alice").await)
			.await
			.unwrap()
			.is_none()
	);
	assert!(memory.rows.lock().unwrap().is_empty());
}
