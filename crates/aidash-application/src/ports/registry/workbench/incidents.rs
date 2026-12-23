//! Incident commands retain current identity and row locks until the record and history commit together.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{
		EntityRef, Entry,
		workbench::incident::{Incident, IncidentEvent},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait IncidentScope: Send {
	fn principal(&self) -> Principal;
	async fn lock_identity(&mut self) -> Result<()>;
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision>;
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()>;
	/// The version in the incident's Tenant, which the caller names.
	async fn effective(&mut self, tenant: &str, reference: &EntityRef) -> Result<Entry>;
	async fn target_enabled(&mut self, tenant: &str, subject: &str) -> Result<()>;
	/// Preserve exclusive incident locks for updates and event history, unlocked projections for get.
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Incident>;
	/// Preserve the 100-row keyset page and tenant predicate before visibility filtering.
	async fn page(
		&mut self,
		reference: &EntityRef,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Incident>>;
	async fn insert(&mut self, incident: &Incident) -> Result<()>;
	/// Increment the revision and update the timestamp atomically under the existing incident lock.
	async fn save(&mut self, incident: &Incident) -> Result<()>;
	async fn record_event(&mut self, id: Uuid, actor: &str, change: Value) -> Result<()>;
	async fn events(&mut self, id: Uuid, limit: usize) -> Result<Vec<IncidentEvent>>;
	async fn evidence_days(&mut self, tenant: &str) -> Result<i32>;
}
/// Work that borrows one [`IncidentScope`] and leaves the transaction with its scope.
pub type IncidentScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn IncidentScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait IncidentRepository: Send + Sync {
	fn principal(&self) -> Principal;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: IncidentScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}
#[async_trait]
pub trait IncidentRetentionScope: Send {
	/// Retain the 100-row FOR UPDATE SKIP LOCKED batch and current expiry predicates.
	async fn expired(&mut self) -> Result<Vec<Incident>>;
	async fn discard(&mut self, id: Uuid, evidence: Value) -> Result<()>;
}
/// Work that borrows one [`IncidentRetentionScope`] and leaves the transaction with its scope.
pub type IncidentRetentionScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn IncidentRetentionScope,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait IncidentRetentionRepository: Send + Sync {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: IncidentRetentionScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_incident<'o, T: Send + 'static>(
	repository: &'o dyn IncidentRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn IncidentScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("incident scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("incident scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("incident scope lost its value".into()))
}

pub async fn with_retention<'o, T: Send + 'static>(
	repository: &'o dyn IncidentRetentionRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn IncidentRetentionScope,
		Within<'s, 'o>,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("incident retention slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("incident retention slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("incident retention scope lost its value".into()))
}
