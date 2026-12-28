//! Local accounting is shared application logic; native code composes its ORM ports.
use crate::{Result, authorization::access::Access, provider::ModelResponse, store::Store};
use aidash_application::OutsideTx;
pub(crate) use aidash_application::generation::inference::Attribution;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) async fn capture(
	access: &mut Access,
	store: &Store,
	run: Uuid,
	attempt: Uuid,
) -> Result<Option<Attribution>> {
	let tenancy = access.tenancy()?;
	aidash_application::generation::inference::Attribution::capture(
		&mut crate::bootstrap::generation_inference_authority_scope(access),
		Arc::new(crate::bootstrap::generation_inference_repository(
			store, tenancy,
		)),
		run,
		attempt,
	)
	.await
	.map_err(Into::into)
}

pub(crate) enum InferenceReservation {
	Local(Attribution),
	Remote(Box<super::remote::protocol::Reservation>),
}
impl InferenceReservation {
	pub(crate) async fn settle(
		self,
		outside: &mut OutsideTx,
		response: &ModelResponse,
	) -> Result<()> {
		match self {
			Self::Local(reservation) => reservation
				.settle(outside, response)
				.await
				.map_err(Into::into),
			Self::Remote(reservation) => reservation.settle(outside, response).await,
		}
	}
	pub(crate) async fn abort(self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		match self {
			Self::Local(_) => Ok(()),
			Self::Remote(reservation) => reservation.abort(outside).await,
		}
	}
}
