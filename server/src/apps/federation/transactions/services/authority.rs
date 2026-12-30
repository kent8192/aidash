//! Native adapters delegate authority decisions and durable orchestration to application.
use crate::{Error, Result, authorization::access::Access, federation::Federation};
use aidash_application::federation::inbound::Admitted;
use aidash_application::transactions::authority::control as application;
use aidash_domain::transactions::{authority::Status, share::Share};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use uuid::Uuid;

pub(in crate::apps::federation::transactions) async fn preflight(
	f: &Federation,
	admitted: &Admitted,
	input: &Preflight,
) -> Result<()> {
	application::preflight(
		Arc::new(crate::bootstrap::transaction_authority_repository_as(
			f, admitted,
		)),
		&admitted.sender.to_string(),
		&input.into(),
	)
	.await
	.map_err(Into::into)
}

pub(in crate::apps::federation::transactions) async fn issue(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	state: &Status,
	node: &str,
) -> Result<()> {
	application::issue(
		outside,
		Arc::new(crate::bootstrap::transaction_authority_repository(f)),
		state,
		node,
	)
	.await
	.map_err(Into::into)
}

pub(in crate::apps::federation::transactions) async fn ticket(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: &Admitted,
	id: Uuid,
) -> Result<Preflight> {
	application::ticket(
		outside,
		Arc::new(crate::bootstrap::transaction_authority_repository_as(
			f, admitted,
		)),
		id,
		&admitted.sender.to_string(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub(in crate::apps::federation::transactions) async fn with_admission<T: Send + 'static>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: Option<&Admitted>,
	caller: &str,
	share: &Share,
	work: impl for<'a> FnOnce(&'a mut Access) -> BoxFuture<'a, Result<T>> + Send + 'static,
) -> Result<Option<T>> {
	let repository = match admitted {
		Some(admitted) => crate::bootstrap::transaction_authority_repository_as(f, admitted),
		None => crate::bootstrap::transaction_authority_repository(f),
	};
	let Some(bound) = application::prepare_admission(outside, &repository, caller, share).await?
	else {
		return Ok(None);
	};
	let caller_owned = caller.to_owned();
	// The participant must retain this exact locked transaction for its write.
	let value = persistence::with_mapped_scoped(
		f,
		admitted,
		&bound.request.clone().into(),
		move |access| {
			Box::pin(async move {
				application::check_admission(
					&mut crate::bootstrap::transaction_authority_scope(access),
					&repository,
					&bound,
					&caller_owned,
				)
				.await
				.map_err(Error::from)?;
				work(access).await
			})
		},
	)
	.await?;
	Ok(Some(value))
}

pub(in crate::apps::federation::transactions) async fn read_access(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: &Admitted,
	input: &Preflight,
) -> Result<()> {
	application::read_access(
		outside,
		Arc::new(crate::bootstrap::transaction_authority_repository_as(
			f, admitted,
		)),
		&admitted.sender.to_string(),
		&input.into(),
	)
	.await
	.map_err(Into::into)
}

use crate::apps::federation::transactions::repositories::authority::persistence;
pub(crate) use crate::apps::federation::transactions::serializers::authority::{Origin, Preflight};
pub(crate) use persistence::{control, pending};
pub(in crate::apps::federation::transactions) use persistence::{scoped, settle};
