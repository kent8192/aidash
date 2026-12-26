//! Inference admission and usage attribution under the current execution authority.
use crate::{
	Error,
	apps::identity::services::execution::AuthoritySlot,
	domain::Run,
	federation::Federation,
	generation::{
		budget::InferenceReservation,
		remote::{Purpose, protocol},
	},
	store::Store,
};
use aidash_application::{Result, ports::execution::admission::InferenceAdmissionRepository};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;
pub(crate) struct Admissions<'a> {
	pub(crate) store: &'a Store,
	pub(crate) remote: Option<&'a Federation>,
	pub(crate) access: &'a Arc<RwLock<AuthoritySlot>>,
	pub(crate) run: &'a Run,
	/// Home admission purpose; local calls capture their generated ancestors.
	pub(crate) purpose: Purpose,
}
#[async_trait]
impl InferenceAdmissionRepository<InferenceReservation> for Admissions<'_> {
	fn remote(&self) -> bool {
		self.remote.is_some()
	}
	async fn admit_remote(
		&self,
		attempt: Uuid,
		digest: String,
		summary: bool,
	) -> Result<InferenceReservation> {
		let federation = self.remote.ok_or_else(|| {
			Error::Internal("a remote reservation was asked for a Run that is not remote".into())
		})?;
		self.access.write().await.release().await?;
		protocol::admit(
			federation,
			self.run,
			attempt,
			if summary {
				Purpose::Summary
			} else {
				self.purpose
			},
			digest,
		)
		.await
		.map(|reservation| InferenceReservation::Remote(Box::new(reservation)))
		.map_err(Into::into)
	}
	async fn local_attribution(&self, attempt: Uuid) -> Result<Option<InferenceReservation>> {
		let mut slot = self.access.write().await;
		let access = slot.active_mut()?;
		crate::generation::budget::capture(access, self.store, self.run.id, attempt)
			.await
			.map(|reservation| reservation.map(InferenceReservation::Local))
			.map_err(Into::into)
	}
}
