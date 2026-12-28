//! The Tenants of Runs, Threads, tasks and remote grants, remembered once
//! found (#263).
//!
//! Work that names one of these only by id looks its Tenant up before opening
//! the Tenant's scope. A record's Tenant never changes once it is recorded,
//! and Tenant names are never reused, so a found Tenant stays right for the
//! process's lifetime. A record without a Tenant is not remembered: its grant
//! may still be on the way.
use aidash_domain::tenancy::TenantName;
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

/// Ids remembered per kind. A full map starts over rather than evicting.
const CAPACITY: usize = 16_384;

#[derive(Default)]
pub(crate) struct Tenancies {
	runs: Ids<TenantName>,
	threads: Ids<TenantName>,
	grants: Ids<TenantName>,
}

impl Tenancies {
	pub(crate) fn run(&self, id: Uuid) -> Option<TenantName> {
		self.runs.get(id)
	}
	pub(crate) fn remember_run(&self, id: Uuid, tenant: TenantName) {
		self.runs.insert(id, tenant);
	}
	pub(crate) fn thread(&self, id: Uuid) -> Option<TenantName> {
		self.threads.get(id)
	}
	pub(crate) fn remember_thread(&self, id: Uuid, tenant: TenantName) {
		self.threads.insert(id, tenant);
	}
	pub(crate) fn grant(&self, id: Uuid) -> Option<TenantName> {
		self.grants.get(id)
	}
	pub(crate) fn remember_grant(&self, id: Uuid, tenant: TenantName) {
		self.grants.insert(id, tenant);
	}
}

struct Ids<V>(Mutex<HashMap<Uuid, V>>);

impl<V> Default for Ids<V> {
	fn default() -> Self {
		Self(Mutex::new(HashMap::new()))
	}
}

impl<V: Clone> Ids<V> {
	fn get(&self, id: Uuid) -> Option<V> {
		self.lock().get(&id).cloned()
	}
	fn insert(&self, id: Uuid, value: V) {
		let mut map = self.lock();
		if map.len() >= CAPACITY {
			map.clear();
		}
		map.insert(id, value);
	}
	/// The map holds plain values, so a panic elsewhere cannot leave it
	/// inconsistent; a poisoned lock is still usable.
	fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, V>> {
		self.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
}
