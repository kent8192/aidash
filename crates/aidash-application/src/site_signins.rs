//! Saved Site Sign-ins (ADR 0164): a person's cookies and local storage from
//! the Agent Browser, kept per person and Tenant and loaded only into Runs
//! acting for that person.
use crate::{Error, Result, provider_access::KeyMaterialReader, provider_credentials::Store};
use aidash_domain::site_signins::{self as model, SiteSignin, StorageState};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};
use uuid::Uuid;

/// The Agent Browser's view of Saved Site Sign-ins. `state` values are
/// Playwright storage states (`{"cookies": [...], "origins": [...]}`).
/// Implementations never log or journal a state.
#[async_trait]
pub trait SiteSignins: Send + Sync {
	/// The merged storage state of every site the person is signed in to in
	/// this Tenant, or `None` when there is none.
	async fn load(&self, tenant: &str, person: &str) -> Result<Option<Value>>;
	/// Saves what the browser holds now. `loaded` is what [`SiteSignins::load`]
	/// returned when the browser started, so cookies the site removed since
	/// then are removed; every other cookie is merged per (name, domain, path),
	/// the newest first (D16).
	async fn save(
		&self,
		tenant: &str,
		person: &str,
		loaded: Option<&Value>,
		current: &Value,
	) -> Result<()>;
}

/// Durable per-person lease token for serializing Saved Site Sign-in writes
/// and old-version cleanup across processes without holding a DB transaction
/// across Secret Store I/O (ADR 0234).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
	pub owner_token: Uuid,
	pub generation: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
	Acquired(Claim),
	Busy,
}

#[async_trait]
pub trait Repository: Send + Sync {
	async fn list(&self, tenant: &str, subject: &str) -> Result<Vec<SiteSignin>>;
	async fn acquire_claim(
		&self,
		tenant: &str,
		subject: &str,
		lease_seconds: i64,
	) -> Result<ClaimOutcome>;
	async fn release_claim(&self, tenant: &str, subject: &str, claim: Claim) -> Result<()>;
	async fn list_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
	) -> Result<Vec<SiteSignin>>;
	/// Inserts the row, or replaces the pin and size of the person's row for
	/// the same domain, only while `claim` remains unexpired and current.
	async fn upsert_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		row: &SiteSignin,
	) -> Result<()>;
	async fn remove_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		id: Uuid,
	) -> Result<()>;
	/// Every person who holds a Saved Site Sign-in in the Tenant.
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>>;
}

const CLAIM_LEASE_SECONDS: i64 = 60;
const CLAIM_WAIT_ATTEMPTS: usize = 200;
const CLAIM_WAIT_MS: u64 = 25;
const LOAD_PIN_RETRIES: usize = 3;

/// What a person sees of a Saved Site Sign-in: never a value.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "SiteSignin")]
pub struct Summary {
	pub domain: String,
	pub saved_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Copy, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "SiteSigninDeletion")]
pub struct Deletion {
	/// Sites whose sign-in was deleted.
	pub deleted: usize,
}

pub struct Service {
	pub repository: Arc<dyn Repository>,
	pub store: Arc<dyn Store>,
	/// The Secret Store's read port. Without one, as on Cloud where the
	/// server cannot read the Store, nothing is loaded or saved.
	pub reader: Option<Arc<dyn KeyMaterialReader>>,
}
fn check(tenant: &str, person: &str) -> Result<()> {
	if tenant.is_empty() || person.is_empty() || person.len() > 256 {
		return Err(Error::Invalid("invalid Saved Site Sign-in owner".into()));
	}
	Ok(())
}
fn now() -> f64 {
	Utc::now().timestamp() as f64
}
enum ReadSlice {
	Ok(StorageState),
	ReadError,
	ParseError,
}
impl Service {
	async fn with_claim<T>(
		&self,
		tenant: &str,
		person: &str,
		work: impl AsyncFnOnce(Claim) -> Result<T>,
	) -> Result<T> {
		let claim = self.acquire_claim_waiting(tenant, person).await?;
		let result = work(claim).await;
		if let Err(error) = self.repository.release_claim(tenant, person, claim).await {
			tracing::warn!(%error, "Saved Site Sign-in claim could not be released");
		}
		result
	}
	async fn acquire_claim_waiting(&self, tenant: &str, person: &str) -> Result<Claim> {
		for _ in 0..CLAIM_WAIT_ATTEMPTS {
			match self
				.repository
				.acquire_claim(tenant, person, CLAIM_LEASE_SECONDS)
				.await?
			{
				ClaimOutcome::Acquired(claim) => return Ok(claim),
				ClaimOutcome::Busy => {
					tokio::time::sleep(std::time::Duration::from_millis(CLAIM_WAIT_MS)).await;
				}
			}
		}
		Err(Error::Conflict(
			"Saved Site Sign-in update is already in progress".into(),
		))
	}
	/// The sites the person is signed in to, by domain.
	pub async fn list(&self, tenant: &str, person: &str) -> Result<Vec<Summary>> {
		check(tenant, person)?;
		let mut rows = self.repository.list(tenant, person).await?;
		rows.sort_by(|a, b| a.domain.cmp(&b.domain));
		Ok(rows
			.into_iter()
			.map(|row| Summary {
				domain: row.domain,
				saved_at: row.saved_at,
			})
			.collect())
	}
	/// Deletes the person's sign-in to one site.
	pub async fn delete_domain(
		&self,
		tenant: &str,
		person: &str,
		domain: &str,
	) -> Result<Deletion> {
		check(tenant, person)?;
		let domain = model::parse_domain(domain)?;
		self.delete_where(tenant, person, |row| row.domain == domain)
			.await
	}
	/// Deletes every sign-in of one person: they left the Tenant, or an
	/// administrator deleted them.
	pub async fn delete_person(&self, tenant: &str, person: &str) -> Result<Deletion> {
		check(tenant, person)?;
		self.delete_where(tenant, person, |_| true).await
	}
	/// Deletes everyone's sign-ins in the Tenant.
	pub async fn delete_tenant(&self, tenant: &str) -> Result<Deletion> {
		let mut deleted = 0;
		for person in self.repository.subjects(tenant).await? {
			deleted += self.delete_person(tenant, &person).await?.deleted;
		}
		Ok(Deletion { deleted })
	}
	async fn delete_where(
		&self,
		tenant: &str,
		person: &str,
		which: impl Fn(&SiteSignin) -> bool,
	) -> Result<Deletion> {
		self.with_claim(tenant, person, async |claim| {
			let mut deleted = 0;
			let rows = self.repository.list_fenced(tenant, person, claim).await?;
			for row in rows.into_iter().filter(|row| which(row)) {
				// The Store's contents go first, so no value outlives its row.
				// Concurrent saves/deletes are blocked by the durable claim;
				// concurrent loads recheck the row pin on read error.
				self.destroy_contents(&row).await?;
				self.repository
					.remove_fenced(tenant, person, claim, row.id)
					.await?;
				deleted += 1;
			}
			Ok(Deletion { deleted })
		})
		.await
	}
	async fn destroy_contents(&self, row: &SiteSignin) -> Result<()> {
		for version in self
			.store
			.versions(&row.tenant, &row.secret_resource)
			.await?
		{
			self.store.destroy(&row.tenant, &version).await?;
		}
		self.store.delete(&row.tenant, &row.secret_resource).await
	}
	/// The stored slice of one site, distinguishing read errors (which may
	/// indicate a concurrent pin rotation) from corrupt payloads.
	async fn read_slice_status(
		&self,
		reader: &dyn KeyMaterialReader,
		row: &SiteSignin,
	) -> ReadSlice {
		let Ok(value) = reader
			.read(&row.tenant, &row.secret_resource, &row.pinned_version)
			.await
		else {
			return ReadSlice::ReadError;
		};
		match serde_json::from_str(value.expose_secret()) {
			Ok(state) => ReadSlice::Ok(state),
			Err(_) => ReadSlice::ParseError,
		}
	}
	/// After a save committed its new pins: destroys the other versions of the
	/// resources it wrote while still holding the durable claim, keeping only
	/// the pin currently recorded in PostgreSQL.
	async fn drop_unpinned_versions(
		&self,
		tenant: &str,
		person: &str,
		claim: Claim,
		moved: Vec<String>,
	) {
		let result = async {
			let rows = self.repository.list_fenced(tenant, person, claim).await?;
			for resource in &moved {
				// A row deleted meanwhile destroyed its whole resource already.
				if let Some(row) = rows.iter().find(|row| &row.secret_resource == resource) {
					self.drop_old_versions(tenant, resource, &row.pinned_version)
						.await;
				}
			}
			Result::Ok(())
		}
		.await;
		if result.is_err() {
			tracing::warn!("old Saved Site Sign-in versions were not checked");
		}
	}
	/// Destroys every version of a resource but the pinned one. Called while
	/// holding the person's durable claim. A failure leaves a stale version for
	/// the next save.
	async fn drop_old_versions(&self, tenant: &str, resource: &str, keep: &str) {
		let result = async {
			for version in self.store.versions(tenant, resource).await? {
				if version != keep {
					self.store.destroy(tenant, &version).await?;
				}
			}
			Result::Ok(())
		}
		.await;
		if result.is_err() {
			tracing::warn!("old Saved Site Sign-in versions were not all destroyed");
		}
	}
}

#[async_trait]
impl SiteSignins for Service {
	async fn load(&self, tenant: &str, person: &str) -> Result<Option<Value>> {
		check(tenant, person)?;
		let Some(reader) = &self.reader else {
			return Ok(None);
		};
		// No DB lock is held across Secret Store reads. If a concurrent save
		// rotates and destroys a pinned version mid-read, re-read the metadata
		// and retry only the row whose pin changed instead of dropping cookies.
		let mut rows = self.repository.list(tenant, person).await?;
		let mut slices = BTreeMap::new();
		for attempt in 0..=LOAD_PIN_RETRIES {
			let mut failed = Vec::new();
			for row in &rows {
				if slices.contains_key(&row.id) {
					continue;
				}
				match self.read_slice_status(reader.as_ref(), row).await {
					ReadSlice::Ok(slice) => {
						slices.insert(row.id, slice);
					}
					ReadSlice::ParseError => {
						tracing::warn!("a Saved Site Sign-in cannot be parsed");
					}
					ReadSlice::ReadError => {
						failed.push((row.id, row.pinned_version.clone()));
					}
				}
			}
			if failed.is_empty() {
				break;
			}
			let refreshed = self.repository.list(tenant, person).await?;
			let by_id: BTreeMap<Uuid, &SiteSignin> =
				refreshed.iter().map(|row| (row.id, row)).collect();
			let mut retry_rows = Vec::new();
			for (id, old_pin) in failed {
				let Some(latest) = by_id.get(&id) else {
					// The site was deleted concurrently; omit it cleanly.
					continue;
				};
				if latest.pinned_version != old_pin && attempt < LOAD_PIN_RETRIES {
					retry_rows.push((*latest).clone());
				} else {
					tracing::warn!("a Saved Site Sign-in cannot be read");
				}
			}
			if retry_rows.is_empty() {
				break;
			}
			rows = retry_rows;
		}
		let state = StorageState::join(slices.into_values().collect()).without_expired(now());
		Ok((!state.is_empty()).then(|| state.to_value()))
	}

	async fn save(
		&self,
		tenant: &str,
		person: &str,
		loaded: Option<&Value>,
		current: &Value,
	) -> Result<()> {
		check(tenant, person)?;
		let Some(reader) = &self.reader else {
			tracing::warn!("Saved Site Sign-ins are unavailable on this Secret Store");
			return Ok(());
		};
		let current = StorageState::from_value(current)?.split();
		let loaded = loaded
			.map(StorageState::from_value)
			.transpose()?
			.map(|state| state.split())
			.unwrap_or_default();
		let domains: BTreeSet<&String> = current.keys().chain(loaded.keys()).collect();
		if domains.is_empty() {
			return Ok(());
		}
		self.with_claim(tenant, person, async |claim| {
			let rows = self.repository.list_fenced(tenant, person, claim).await?;
			let existing: BTreeMap<&str, &SiteSignin> =
				rows.iter().map(|row| (row.domain.as_str(), row)).collect();
			let none = StorageState::default();
			let mut total: i64 = rows.iter().map(|row| row.size_bytes).sum();
			let mut removals = Vec::new();
			let mut writes = Vec::new();
			for domain in domains {
				let row = existing.get(domain.as_str()).copied();
				// A site this browser loaded that the store no longer holds was deleted while
				// the Run ran, by the person or a Tenant Administrator: it stays deleted (D15).
				if row.is_none() && loaded.contains_key(domain) {
					continue;
				}
				let saved = match row {
					Some(row) => match self.read_slice_status(reader.as_ref(), row).await {
						ReadSlice::Ok(state) => state,
						ReadSlice::ParseError => {
							tracing::warn!("a Saved Site Sign-in cannot be parsed");
							StorageState::default()
						}
						ReadSlice::ReadError => {
							tracing::warn!("a Saved Site Sign-in cannot be read");
							StorageState::default()
						}
					},
					None => StorageState::default(),
				};
				let merged = model::merge(
					&saved,
					loaded.get(domain),
					current.get(domain).unwrap_or(&none),
				)
				.without_expired(now());
				if merged.is_empty() {
					if let Some(row) = row {
						total -= row.size_bytes;
						removals.push(row);
					}
					continue;
				}
				if row.is_some() && merged == saved {
					continue;
				}
				let encoded = serde_json::to_string(&merged)?;
				total += encoded.len() as i64 - row.map_or(0, |row| row.size_bytes);
				writes.push((domain.clone(), row, encoded));
			}
			if total > model::MAX_STATE_BYTES as i64 {
				return Err(Error::Invalid(
					"the saved site sign-ins of this person exceed 1 MiB".into(),
				));
			}
			for row in removals {
				self.destroy_contents(row).await?;
				self.repository
					.remove_fenced(tenant, person, claim, row.id)
					.await?;
			}
			let mut moved = Vec::new();
			for (domain, row, encoded) in writes {
				let id = row.map_or_else(Uuid::now_v7, |row| row.id);
				let resource = match row {
					Some(row) => row.secret_resource.clone(),
					None => {
						self.store.create_site_signin(tenant, id).await?;
						self.store.site_signin_resource(id)
					}
				};
				let size = encoded.len() as i64;
				let pinned = self
					.store
					.add_version(tenant, &resource, &SecretString::from(encoded))
					.await?;
				if let Err(error) = self
					.repository
					.upsert_fenced(
						tenant,
						person,
						claim,
						&SiteSignin {
							id,
							tenant: tenant.into(),
							subject: person.into(),
							domain,
							secret_resource: resource.clone(),
							pinned_version: pinned.clone(),
							size_bytes: size,
							saved_at: Utc::now(),
						},
					)
					.await
				{
					let _ = self.store.destroy(tenant, &pinned).await;
					return Err(error);
				}
				moved.push(resource);
			}
			if !moved.is_empty() {
				self.drop_unpinned_versions(tenant, person, claim, moved)
					.await;
			}
			Ok(())
		})
		.await
	}
}

#[cfg(test)]
mod tests;
