//! HTTP and worker embedding callers share the application authority and accounting flow.
use crate::{
	Result, apps::execution::generation::repositories::embedding::Approval,
	authorization::access::PinnedAuthority, semantic::EmbeddingConfig, store::Store,
};
use aidash_application::{OutsideTx, generation::embedding as application};
use aidash_domain::semantic::EmbeddingInput;
use futures_util::future::BoxFuture;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) use application::{Origin, Reservation};

/// `tenancy` is the scope of the reservation: the Tenant whose bank or Run
/// asks for the embedding, which holds even when no origin lease applies.
/// Each authority is checked in its own short transaction, which keeps a denial
/// on record. The reservation decides again in the transaction that charges.
#[allow(clippy::too_many_arguments)] // The optional arm keeps the same origin and scope.
pub(crate) fn reserve_many<'a>(
	outside: &'a mut OutsideTx,
	authorities: &'a [&'a PinnedAuthority],
	store: &'a Store,
	tenancy: aidash_application::tenancy::TenancyScope,
	thread: Uuid,
	config: &'a EmbeddingConfig,
	input: EmbeddingInput<'a>,
	origin: Origin,
	optional: bool,
) -> BoxFuture<'a, Result<Option<Reservation>>> {
	Box::pin(async move {
		let mut approved = vec![];
		for authority in authorities {
			approved.extend(approve(outside, authority, store, config, optional).await?);
		}
		application::reserve_approved(
			outside,
			approved,
			Arc::new(crate::bootstrap::generation_embedding_repository(
				store,
				tenancy,
				Approval {
					authorities: authorities.iter().map(|&pinned| pinned.clone()).collect(),
					config: config.clone(),
					optional,
				},
			)),
			thread,
			input,
			origin,
		)
		.await
		.map_err(Into::into)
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
