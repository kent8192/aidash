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
	async fn load(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
	) -> Result<Option<Value>>;
	/// Saves what the browser holds now. `loaded` is what [`SiteSignins::load`]
	/// returned when the browser started, so cookies the site removed since
	/// then are removed; every other cookie is merged per (name, domain, path),
	/// the newest first (D16).
	async fn save(
		&self,
		outside: &mut crate::OutsideTx,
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
	/// Records that the listed sign-ins are deleted by clearing their pin and
	/// size in one short transaction while `claim` remains current. An
	/// authorized repository re-checks the caller's authority inside this
	/// transaction before any Secret Store content is destroyed.
	async fn mark_deleted_fenced(
		&self,
		tenant: &str,
		subject: &str,
		claim: Claim,
		ids: &[Uuid],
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
/// Whether the sign-in was deleted. Its row then names no version; it stays
/// until the Store's contents are gone, so that a value never outlives it.
fn deleted(row: &SiteSignin) -> bool {
	row.pinned_version.is_empty()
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
			.filter(|row| !deleted(row))
			.map(|row| Summary {
				domain: row.domain,
				saved_at: row.saved_at,
			})
			.collect())
	}
	/// Deletes the person's sign-in to one site.
	pub async fn delete_domain(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
		domain: &str,
	) -> Result<Deletion> {
		check(tenant, person)?;
		let domain = model::parse_domain(domain)?;
		self.delete_where(outside, tenant, person, |row| row.domain == domain)
			.await
	}
	/// Deletes every sign-in of one person: they left the Tenant, or an
	/// administrator deleted them.
	pub async fn delete_person(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
	) -> Result<Deletion> {
		check(tenant, person)?;
		self.delete_where(outside, tenant, person, |_| true).await
	}
	/// Deletes everyone's sign-ins in the Tenant.
	pub async fn delete_tenant(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
	) -> Result<Deletion> {
		let mut deleted = 0;
		for person in self.repository.subjects(tenant).await? {
			deleted += self.delete_person(outside, tenant, &person).await?.deleted;
		}
		Ok(Deletion { deleted })
	}
	async fn delete_where(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
		which: impl Fn(&SiteSignin) -> bool,
	) -> Result<Deletion> {
		self.with_claim(tenant, person, async |claim| {
			let rows: Vec<_> = self
				.repository
				.list_fenced(tenant, person, claim)
				.await?
				.into_iter()
				.filter(which)
				.collect();
			if rows.is_empty() {
				return Ok(Deletion { deleted: 0 });
			}
			let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
			self.repository
				.mark_deleted_fenced(tenant, person, claim, &ids)
				.await?;
			self.finish_deletions_fenced(outside, tenant, person, claim)
				.await?;
			Ok(Deletion {
				deleted: rows.len(),
			})
		})
		.await
	}
	/// Destroys the contents of the person's deleted sign-ins and then removes
	/// their rows while holding `claim`. After a failure the rows remain, so
	/// repeating the deletion or the next save finishes it.
	async fn finish_deletions_fenced(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
		claim: Claim,
	) -> Result<()> {
		for row in self
			.repository
			.list_fenced(tenant, person, claim)
			.await?
			.into_iter()
			.filter(deleted)
		{
			self.destroy_contents(outside, &row.tenant, &row.secret_resource)
				.await?;
			self.repository
				.remove_fenced(tenant, person, claim, row.id)
				.await?;
		}
		Ok(())
	}
	async fn destroy_contents(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		for version in self.store.versions(outside, tenant, resource).await? {
			self.store.destroy(outside, tenant, &version).await?;
		}
		self.store.delete_emptied(outside, tenant, resource).await
	}
	/// The stored slice of one site, distinguishing read errors (which may
	/// indicate a concurrent pin rotation) from corrupt payloads.
	async fn read_slice_status(
		&self,
		outside: &mut crate::OutsideTx,
		reader: &dyn KeyMaterialReader,
		row: &SiteSignin,
	) -> ReadSlice {
		let Ok(value) = reader
			.read(
				outside,
				&row.tenant,
				&row.secret_resource,
				&row.pinned_version,
			)
			.await
		else {
			return ReadSlice::ReadError;
		};
		match serde_json::from_str(value.expose_secret()) {
			Ok(state) => ReadSlice::Ok(state),
			Err(_) => ReadSlice::ParseError,
		}
	}
	/// After a save ended, also when it failed or its commit was not answered:
	/// destroys what the resources it wrote hold beside their pins while still
	/// holding `claim`. A destroyed version cannot be restored, so this keeps
	/// only the pin PostgreSQL holds now — never one this save merely
	/// remembers. A failure leaves stale versions for the next save.
	async fn drop_unpinned_versions(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
		claim: Claim,
		moved: Vec<String>,
	) {
		let result = async {
			// The Store is listed before the pins are read. While the claim is still
			// ours, only an earlier holder or this save wrote a listed version, and
			// neither can pin it any more: what is destroyed below stays unpinned
			// even if the claim expires and another save commits meanwhile.
			let mut listed = Vec::with_capacity(moved.len());
			for resource in moved {
				let versions = self.store.versions(outside, tenant, &resource).await?;
				listed.push((resource, versions));
			}
			let rows = self.repository.list_fenced(tenant, person, claim).await?;
			for (resource, versions) in &listed {
				match rows.iter().find(|row| &row.secret_resource == resource) {
					Some(row) if !deleted(row) => {
						self.drop_old_versions(outside, tenant, versions, &row.pinned_version)
							.await;
					}
					// The save that made the resource was refused, or the row was
					// deleted meanwhile.
					Some(_) | None => self.destroy_contents(outside, tenant, resource).await?,
				}
			}
			Result::Ok(())
		}
		.await;
		if result.is_err() {
			tracing::warn!("old Saved Site Sign-in versions were not checked");
		}
	}
	/// Destroys every listed version but the pinned one. `listed` was read before
	/// the pin (see [`Self::drop_unpinned_versions`]); a version written later is
	/// not touched. A failure leaves a stale version for the next save.
	async fn drop_old_versions(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		listed: &[String],
		keep: &str,
	) {
		let result = async {
			for version in listed {
				if version != keep {
					self.store.destroy(outside, tenant, version).await?;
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
	async fn load(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
	) -> Result<Option<Value>> {
		check(tenant, person)?;
		let Some(reader) = &self.reader else {
			return Ok(None);
		};
		// No DB lock is held across Secret Store reads. If a concurrent save
		// rotates and destroys a pinned version mid-read, re-read the metadata
		// and retry only the row whose pin changed instead of dropping cookies.
		let mut rows: Vec<_> = self
			.repository
			.list(tenant, person)
			.await?
			.into_iter()
			.filter(|row| !deleted(row))
			.collect();
		let mut slices = BTreeMap::new();
		for attempt in 0..=LOAD_PIN_RETRIES {
			let mut failed = Vec::new();
			for row in &rows {
				if slices.contains_key(&row.id) {
					continue;
				}
				match self.read_slice_status(outside, reader.as_ref(), row).await {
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
			let by_id: BTreeMap<Uuid, &SiteSignin> = refreshed
				.iter()
				.filter(|row| !deleted(row))
				.map(|row| (row.id, row))
				.collect();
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
		let state = StorageState::join(slices.into_values()).without_expired(now());
		Ok((!state.is_empty()).then(|| state.to_value()))
	}

	async fn save(
		&self,
		outside: &mut crate::OutsideTx,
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
			let mut rows = self.repository.list_fenced(tenant, person, claim).await?;
			if rows.iter().any(deleted) {
				// A site whose contents cannot be destroyed now is skipped below;
				// the others are still saved.
				if self
					.finish_deletions_fenced(outside, tenant, person, claim)
					.await
					.is_err()
				{
					tracing::warn!("a removed Saved Site Sign-in is not destroyed yet");
				}
				rows = self.repository.list_fenced(tenant, person, claim).await?;
			}
			let existing: BTreeMap<&str, &SiteSignin> =
				rows.iter().map(|row| (row.domain.as_str(), row)).collect();
			let none = StorageState::default();
			let mut total: i64 = rows.iter().map(|row| row.size_bytes).sum();
			let mut removals = Vec::new();
			let mut writes = Vec::new();
			for domain in domains {
				let row = existing.get(domain.as_str()).copied();
				if row.is_some_and(deleted) {
					continue;
				}
				// A site this browser loaded that the store no longer holds was deleted while
				// the Run ran, by the person or a Tenant Administrator: it stays deleted (D15).
				if row.is_none() && loaded.contains_key(domain) {
					continue;
				}
				let saved = match row {
					Some(row) => {
						match self.read_slice_status(outside, reader.as_ref(), row).await {
							ReadSlice::Ok(state) => state,
							ReadSlice::ParseError => {
								tracing::warn!("a Saved Site Sign-in cannot be parsed");
								StorageState::default()
							}
							ReadSlice::ReadError => {
								tracing::warn!("a Saved Site Sign-in cannot be read");
								StorageState::default()
							}
						}
					}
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
						removals.push(row.id);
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
			let removed = !removals.is_empty();
			let mut moved = Vec::new();
			let saved = async {
				if removed {
					self.repository
						.mark_deleted_fenced(tenant, person, claim, &removals)
						.await?;
				}
				for (domain, row, encoded) in writes {
					let id = row.map_or_else(Uuid::now_v7, |row| row.id);
					let resource = match row {
						Some(row) => row.secret_resource.clone(),
						None => self.store.site_signin_resource(id),
					};
					moved.push(resource.clone());
					if row.is_none() {
						self.store.create_site_signin(outside, tenant, id).await?;
					}
					let size = encoded.len() as i64;
					let pinned = self
						.store
						.add_version(outside, tenant, &resource, &SecretString::from(encoded))
						.await?;
					self.repository
						.upsert_fenced(
							tenant,
							person,
							claim,
							&SiteSignin {
								id,
								tenant: tenant.into(),
								subject: person.into(),
								domain,
								secret_resource: resource,
								pinned_version: pinned,
								size_bytes: size,
								saved_at: Utc::now(),
							},
						)
						.await?;
				}
				Result::Ok(())
			}
			.await;
			if !moved.is_empty() {
				self.drop_unpinned_versions(outside, tenant, person, claim, moved)
					.await;
			}
			// The rows decide, also when the commit was not answered.
			if removed
				&& self
					.finish_deletions_fenced(outside, tenant, person, claim)
					.await
					.is_err()
			{
				tracing::warn!("a removed Saved Site Sign-in is not destroyed yet");
			}
			saved
		})
		.await
	}
}

#[cfg(test)]
mod tests;
