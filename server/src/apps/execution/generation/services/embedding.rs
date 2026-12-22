//! HTTP and worker embedding callers share the application authority and accounting flow.
use crate::{
	Result,
	authorization::access::{Access, PinnedAuthority},
	semantic::EmbeddingConfig,
	store::Store,
};
use aidash_application::{OutsideTx, generation::embedding as application};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) use application::{Origin, Reservation};

pub(crate) async fn reserve_input(
	access: &mut Access,
	store: &Store,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Option<Reservation>> {
	let tenancy = access.tenancy()?;
	application::reserve_input(
		&mut crate::bootstrap::generation_embedding_authority_scope(access),
		Arc::new(crate::bootstrap::generation_embedding_repository(
			store, tenancy,
		)),
		thread,
		config,
		input,
		origin,
	)
	.await
	.map_err(Into::into)
}

/// `tenancy` is the scope of the reservation: the Tenant whose bank or Run
/// asks for the embedding, which holds even when no origin lease applies.
/// Each authority is checked in its own short transaction before the
/// reservation opens one.
#[allow(clippy::too_many_arguments)] // The optional arm keeps the same origin and scope.
pub(crate) fn reserve_many<'a>(
	outside: &'a mut OutsideTx,
	authorities: &'a [&'a PinnedAuthority],
	store: &'a Store,
	tenancy: aidash_application::tenancy::TenancyScope,
	thread: Uuid,
	config: &'a EmbeddingConfig,
	text: &'a str,
	origin: Origin,
	optional: bool,
) -> BoxFuture<'a, Result<Option<Reservation>>> {
	Box::pin(async move {
		let mut approved = vec![];
		for authority in authorities {
			approved.extend(approve(outside, authority, store, config, optional).await?);
		}
		super::budget::charge(
			outside,
			"generation::embedding::reserve_many",
			Box::pin(application::reserve_approved(
				approved,
				Arc::new(crate::bootstrap::generation_embedding_repository(
					store, tenancy,
				)),
				thread,
				aidash_domain::semantic::EmbeddingInput::Text(text),
				origin,
			)),
		)
		.await
	})
}

fn approve<'a>(
	outside: &'a mut OutsideTx,
	authority: &'a PinnedAuthority,
	store: &'a Store,
	config: &'a EmbeddingConfig,
	optional: bool,
) -> BoxFuture<'a, Result<Option<application::Approved>>> {
	authority.scoped(outside, move |access, _| {
		Box::pin(async move {
			application::authorize_for_search(
				&mut crate::bootstrap::generation_embedding_authority_scope(access),
				store.deployment.as_str(),
				config,
				optional,
			)
			.await
			.map_err(Into::into)
		})
	})
}
