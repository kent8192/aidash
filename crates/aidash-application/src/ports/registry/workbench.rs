//! Draft authority ports borrow the caller's transaction and current credential.
use super::{DefinitionLookup, DefinitionWriter};
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation, PolicyBundle},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait DraftAuthority: DefinitionLookup {
	fn principal(&self) -> Principal;
	async fn lock_identity(&mut self) -> Result<()>;
	async fn share(&mut self, draft: Uuid, subject: &str) -> Result<Option<(bool, String)>>;
	async fn evaluate(&mut self, tenant: &str, evaluation: &Evaluation) -> Result<Decision>;
	async fn bundle(&mut self, tenant: &str) -> Result<PolicyBundle>;
}

use aidash_domain::registry::{
	Entry,
	workbench::{Draft, ShareRecord},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
/// The scope retains draft row locks, current identity and atomic writes until the closure returns.
#[async_trait]
pub trait DraftScope: DraftAuthority {
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Draft>;
	async fn insert(&mut self, draft: &Draft, managed_id: &str) -> Result<Draft>;
	async fn save_content(
		&mut self,
		id: Uuid,
		entry: Value,
		documents: Value,
		notes: &str,
	) -> Result<Draft>;
	async fn page(
		&mut self,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Draft>>;
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()>;
	async fn shares(&mut self, draft: Uuid) -> Result<Vec<ShareRecord>>;
	async fn save_share(
		&mut self,
		draft: Uuid,
		subject: &str,
		can_edit: bool,
		digest: &str,
	) -> Result<()>;
	async fn remove_share(&mut self, draft: Uuid, subject: &str) -> Result<()>;
	async fn transfer(&mut self, id: Uuid, owner: &str) -> Result<()>;
	async fn archive(&mut self, id: Uuid, archived: bool) -> Result<()>;
}
/// Work that borrows one [`PublicationScope`] and leaves the transaction with its scope.
pub type PublicationScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn PublicationScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// Work that borrows one [`DraftScope`] and leaves the transaction with its scope.
pub type DraftScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn DraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait DraftRepository: Send + Sync {
	fn principal(&self) -> Principal;
	fn node_id(&self) -> &str;
	/// Run `work` inside a closure-scoped draft transaction bound to `outside`.
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: DraftScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// Publication may carry approvals; the preview identifies a possible source.
	fn with_publication_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		_preview: Option<&Entry>,
		work: PublicationScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// Embed after the preflight scope is committed, before the write scope opens.
	fn embed_reference_images<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		_reference: &'o aidash_domain::registry::EntityRef,
		_images: &'o [aidash_domain::registry::knowledge::ValidatedImage],
	) -> BoxFuture<'o, Result<(Entry, Vec<Vec<f32>>)>> {
		Box::pin(async {
			Err(crate::Error::Internal(
				"this host does not implement the operation".into(),
			))
		})
	}
}

pub async fn with_draft<'o, T: Send + 'static>(
	repository: &'o dyn DraftRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn DraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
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
					*slot_for_work.lock().expect("draft scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("draft scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("draft scope lost its value".into()))
}

pub async fn with_publication<'o, T: Send + 'static>(
	repository: &'o dyn DraftRepository,
	outside: &'o mut OutsideTx,
	preview: Option<&Entry>,
	work: impl for<'s> FnOnce(&'s mut dyn PublicationScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_publication_scope(
			outside,
			preview,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("publication scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("publication scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("publication scope lost its value".into()))
}

use aidash_domain::registry::workbench::{RegistrationEvidence, RegistrationRecord};
/// Publication holds the authored revision through evidence, immutable content and outbox writes.
#[async_trait]
pub trait PublicationScope: DraftScope + DefinitionWriter {
	fn carry_results(&self) -> Vec<aidash_domain::registry::workbench::RegistrationCarryResult> {
		Vec::new()
	}
	async fn registrations(&mut self, draft: Uuid, agent: &str) -> Result<Vec<RegistrationRecord>>;
	async fn registered_evidence(&mut self, entry: &Entry) -> Result<Option<RegistrationEvidence>>;
	async fn completed_test(&mut self, draft: &Draft) -> Result<bool>;
	async fn insert_documents(&mut self, entry: &Entry, documents: Value) -> Result<()>;
	async fn image_index(&mut self, _entry: &Entry) -> Result<Option<Value>> {
		Ok(None)
	}
	async fn insert_image_index(&mut self, _entry: &Entry, _index: Value) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn insert_image_data(&mut self, _entry: &Entry, _data: Value) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Store the extracted texts the canonical records of `entry` describe.
	async fn insert_texts(
		&mut self,
		_entry: &Entry,
		_texts: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn validate_prepared_embedding(&mut self, entry: &Entry) -> Result<()> {
		if self.definition(&entry.id, &entry.version).await? != *entry {
			return Err(crate::Error::Conflict(
				"reference embedding definition changed".into(),
			));
		}
		Ok(())
	}
	async fn record_registration(
		&mut self,
		draft: &Draft,
		entry: &Entry,
		actor: &str,
		behavioral_tested: bool,
	) -> Result<()>;
}

pub mod audit;

pub mod permissions;

pub mod inspection;

pub mod incidents;

pub mod report;

pub mod profile;

pub mod sandbox;
