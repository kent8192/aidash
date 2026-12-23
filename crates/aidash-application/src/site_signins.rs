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

/// One person's Saved Site Sign-in rows. A scope holds the person's lock for
/// its whole life, so concurrent saves, deletions and loads of one person
/// serialize across processes.
#[async_trait]
pub trait Scope: Send {
	async fn list(&mut self) -> Result<Vec<SiteSignin>>;
	/// Inserts the row, or replaces the pin and size of the person's row for
	/// the same domain.
	async fn upsert(&mut self, row: &SiteSignin) -> Result<()>;
	async fn remove(&mut self, id: Uuid) -> Result<()>;
	/// Decides again whether the caller may delete, before the first value is
	/// destroyed. What it read stays locked until the scope ends.
	async fn confirm(&mut self) -> Result<()> {
		Ok(())
	}
	async fn commit(self: Box<Self>) -> Result<()>;
}
#[async_trait]
pub trait Repository: Send + Sync {
	async fn begin(&self, tenant: &str, subject: &str) -> Result<Box<dyn Scope>>;
	/// Every person who holds a Saved Site Sign-in in the Tenant.
	async fn subjects(&self, tenant: &str) -> Result<Vec<String>>;
}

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
impl Service {
	/// The sites the person is signed in to, by domain.
	pub async fn list(&self, tenant: &str, person: &str) -> Result<Vec<Summary>> {
		check(tenant, person)?;
		let mut scope = self.repository.begin(tenant, person).await?;
		let mut rows = scope.list().await?;
		scope.commit().await?;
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
		let mut scope = self.repository.begin(tenant, person).await?;
		let rows: Vec<_> = scope.list().await?.into_iter().filter(which).collect();
		let deletion = Deletion {
			deleted: rows.len(),
		};
		if rows.is_empty() {
			scope.commit().await?;
			return Ok(deletion);
		}
		scope.confirm().await?;
		for row in rows {
			Self::mark_deleted(scope.as_mut(), row).await?;
		}
		scope.commit().await?;
		self.finish_deletions(tenant, person).await?;
		Ok(deletion)
	}
	/// Records that a sign-in is deleted. A destroyed value cannot be restored,
	/// so [`Self::finish_deletions`] destroys it only after this committed.
	async fn mark_deleted(scope: &mut dyn Scope, row: SiteSignin) -> Result<()> {
		scope
			.upsert(&SiteSignin {
				pinned_version: String::new(),
				size_bytes: 0,
				..row
			})
			.await
	}
	/// Destroys the contents of the person's deleted sign-ins and then removes
	/// their rows. After a failure the rows remain, so repeating the deletion
	/// or the next save finishes it.
	async fn finish_deletions(&self, tenant: &str, person: &str) -> Result<()> {
		let mut scope = self.repository.begin(tenant, person).await?;
		for row in scope.list().await?.into_iter().filter(deleted) {
			self.destroy_contents(&row.tenant, &row.secret_resource)
				.await?;
			scope.remove(row.id).await?;
		}
		scope.commit().await
	}
	async fn destroy_contents(&self, tenant: &str, resource: &str) -> Result<()> {
		for version in self.store.versions(tenant, resource).await? {
			self.store.destroy(tenant, &version).await?;
		}
		self.store.delete_emptied(tenant, resource).await
	}
	/// The stored slice of one site. A value that cannot be read or parsed is
	/// treated as absent: a load then signs the person in to fewer sites, and
	/// a save replaces it, instead of failing every Run of the person.
	async fn read_slice(
		&self,
		reader: &dyn KeyMaterialReader,
		row: &SiteSignin,
	) -> Option<StorageState> {
		let value = reader
			.read(&row.tenant, &row.secret_resource, &row.pinned_version)
			.await
			.inspect_err(|_| tracing::warn!("a Saved Site Sign-in cannot be read"))
			.ok()?;
		serde_json::from_str(value.expose_secret())
			.inspect_err(|_| tracing::warn!("a Saved Site Sign-in cannot be parsed"))
			.ok()
	}
	/// After a save ended, also when it failed or its commit was not answered: destroys what the
	/// resources it wrote hold beside their pins. A destroyed version cannot be restored, so this
	/// runs under the person's lock again and keeps the pin the store holds now (a later save may
	/// have moved it) — never one this save merely remembers. A failure leaves stale versions for
	/// the next save.
	async fn drop_unpinned_versions(&self, tenant: &str, person: &str, moved: Vec<String>) {
		let result = async {
			let mut scope = self.repository.begin(tenant, person).await?;
			let rows = scope.list().await?;
			for resource in &moved {
				match rows.iter().find(|row| &row.secret_resource == resource) {
					Some(row) => {
						self.drop_old_versions(tenant, resource, &row.pinned_version)
							.await;
					}
					// The save that made the resource was refused, or the row was
					// deleted meanwhile.
					None => self.destroy_contents(tenant, resource).await?,
				}
			}
			scope.commit().await
		}
		.await;
		if result.is_err() {
			tracing::warn!("old Saved Site Sign-in versions were not checked");
		}
	}
	/// Destroys every version of a resource but the pinned one. Called with the person's lock
	/// held. A failure leaves a stale version for the next save.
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
		// The person's lock is held until the pinned versions are read, so a concurrent save
		// cannot destroy a version this load is about to read.
		let mut scope = self.repository.begin(tenant, person).await?;
		let rows = scope.list().await?;
		let mut slices = Vec::new();
		for row in rows.iter().filter(|row| !deleted(row)) {
			if let Some(slice) = self.read_slice(reader.as_ref(), row).await {
				slices.push(slice);
			}
		}
		scope.commit().await?;
		let state = StorageState::join(slices).without_expired(now());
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
		let mut scope = self.repository.begin(tenant, person).await?;
		let mut rows = scope.list().await?;
		if rows.iter().any(deleted) {
			scope.commit().await?;
			// A site whose contents cannot be destroyed now is skipped below;
			// the others are still saved.
			if self.finish_deletions(tenant, person).await.is_err() {
				tracing::warn!("a removed Saved Site Sign-in is not destroyed yet");
			}
			scope = self.repository.begin(tenant, person).await?;
			rows = scope.list().await?;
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
				Some(row) => self
					.read_slice(reader.as_ref(), row)
					.await
					.unwrap_or_default(),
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
					removals.push(row.clone());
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
		// The scope ends with this block, so the cleanup below can lock again.
		let saved = async {
			for row in removals {
				Self::mark_deleted(scope.as_mut(), row).await?;
			}
			for (domain, row, encoded) in writes {
				let id = row.map_or_else(Uuid::now_v7, |row| row.id);
				let resource = match row {
					Some(row) => row.secret_resource.clone(),
					None => self.store.site_signin_resource(id),
				};
				moved.push(resource.clone());
				if row.is_none() {
					self.store.create_site_signin(tenant, id).await?;
				}
				let size = encoded.len() as i64;
				let pinned = self
					.store
					.add_version(tenant, &resource, &SecretString::from(encoded))
					.await?;
				scope
					.upsert(&SiteSignin {
						id,
						tenant: tenant.into(),
						subject: person.into(),
						domain,
						secret_resource: resource,
						pinned_version: pinned,
						size_bytes: size,
						saved_at: Utc::now(),
					})
					.await?;
			}
			scope.commit().await
		}
		.await;
		if !moved.is_empty() {
			self.drop_unpinned_versions(tenant, person, moved).await;
		}
		// The rows decide, also when the commit was not answered.
		if removed && self.finish_deletions(tenant, person).await.is_err() {
			tracing::warn!("a removed Saved Site Sign-in is not destroyed yet");
		}
		saved
	}
}

#[cfg(test)]
mod tests;
