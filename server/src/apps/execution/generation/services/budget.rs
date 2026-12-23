//! Local accounting is shared application logic; native code composes its ORM ports.
use crate::{
	Result,
	authorization::access::{Access, PinnedAuthority},
	provider::ModelResponse,
	store::Store,
};
pub(crate) use aidash_application::generation::inference::Attribution;
use aidash_application::{OutsideTx, ports::generation::inference::GenerationInferenceAuthority};
use futures_util::future::BoxFuture;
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

/// Charge one attempt to the ancestors of every origin. Each authority is
/// checked in its own short transaction before the charge opens one.
pub(crate) fn capture_many<'a>(
	outside: &'a mut OutsideTx,
	authorities: &'a [&'a PinnedAuthority],
	store: &'a Store,
	run: Uuid,
	attempt: Uuid,
) -> BoxFuture<'a, Result<Option<Attribution>>> {
	struct Union(Vec<Uuid>);
	#[async_trait::async_trait]
	impl GenerationInferenceAuthority for Union {
		async fn requests(&mut self, _: &str) -> aidash_application::Result<Vec<Uuid>> {
			Ok(self.0.clone())
		}
	}
	Box::pin(async move {
		let mut requests = std::collections::BTreeSet::new();
		// Every lease of one Run belongs to the Run's Tenant.
		let tenancy = authorities
			.first()
			.ok_or(crate::Error::Internal(
				"an embedding charge has no authority".into(),
			))?
			.tenancy()?;
		for authority in authorities {
			requests.extend(ancestors(outside, authority, store).await?);
		}
		charge(
			outside,
			"generation::budget::capture_many",
			Box::pin(Attribution::capture(
				&mut Union(requests.into_iter().collect()),
				Arc::new(crate::bootstrap::generation_inference_repository(
					store, tenancy,
				)),
				run,
				attempt,
			)),
		)
		.await
	})
}

fn ancestors<'a>(
	outside: &'a mut OutsideTx,
	authority: &'a PinnedAuthority,
	store: &'a Store,
) -> BoxFuture<'a, Result<Vec<Uuid>>> {
	authority.scoped(outside, move |access, _| {
		Box::pin(async move {
			crate::bootstrap::generation_inference_authority_scope(access)
				.requests(store.deployment.as_str())
				.await
				.map_err(Into::into)
		})
	})
}

/// Open an application reservation's transaction on `outside`, so it counts as
/// the task's only one until it ends (ADR 0234).
pub(super) fn charge<'a, T: Send + 'a>(
	outside: &'a mut OutsideTx,
	operation: &'static str,
	reserve: BoxFuture<'a, aidash_application::Result<T>>,
) -> BoxFuture<'a, Result<T>> {
	use crate::database::native::{is_unconfirmed_disposal, with_disposal_fence};
	Box::pin(with_disposal_fence(outside, operation, async move || {
		let result = reserve.await.map_err(crate::Error::from);
		let disposed = result
			.as_ref()
			.err()
			.is_none_or(|error| !is_unconfirmed_disposal(error));
		(result, disposed)
	}))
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
			Self::Remote(reservation) => reservation.settle(response).await,
		}
	}
	pub(crate) async fn abort(self) -> Result<()> {
		match self {
			Self::Local(_) => Ok(()),
			Self::Remote(reservation) => reservation.abort().await,
		}
	}
}
