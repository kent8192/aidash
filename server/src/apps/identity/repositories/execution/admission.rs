//! Inference admission and usage attribution under the current execution authority.
use crate::{
	Error,
	apps::identity::services::execution::WorkerAuthority,
	domain::Run,
	generation::{
		budget::InferenceReservation,
		remote::{Purpose, protocol},
	},
	store::Store,
};
use aidash_application::{Result, ports::execution::admission::InferenceAdmissionRepository};
use async_trait::async_trait;
use uuid::Uuid;
pub(crate) struct Admissions<'a> {
	pub(crate) store: &'a Store,
	pub(crate) authority: &'a WorkerAuthority,
	pub(crate) run: &'a Run,
	/// Home admission purpose; local calls capture their generated ancestors.
	pub(crate) purpose: Purpose,
}
#[async_trait]
impl InferenceAdmissionRepository<InferenceReservation> for Admissions<'_> {
	fn remote(&self) -> bool {
		self.authority.remote().is_some()
	}
	async fn admit_remote(
		&self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
		digest: String,
		summary: bool,
	) -> Result<InferenceReservation> {
		let federation = self.authority.remote().ok_or_else(|| {
			Error::Internal("a remote reservation was asked for a Run that is not remote".into())
		})?;
		self.authority.release().await?;
		protocol::admit(
			outside,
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
	async fn local_attribution(
		&self,
		outside: &mut aidash_application::OutsideTx,
		attempt: Uuid,
	) -> Result<Option<InferenceReservation>> {
		let mut phase = self.authority.phase(outside).await?;
		let captured =
			crate::generation::budget::capture(&mut phase, self.store, self.run.id, attempt).await;
		phase
			.finish(captured)
			.await
			.map(|reservation| reservation.map(InferenceReservation::Local))
			.map_err(Into::into)
	}
}
