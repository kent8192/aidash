//! Marketplace event payloads have no manifests. Their referenced resource is
//! still reauthorized at polling, replay and each bounded frame handoff.
use super::storage;
use crate::{
	Error, Result,
	authorization::{access::Access, identity::SubjectIdentity},
	domain::Event,
	store::Store,
};
use reinhardt::Response;

#[cfg(test)]
pub(crate) fn recipient_event(event: Event) -> Event {
	aidash_domain::marketplace::events::recipient_event(event)
}

pub(crate) async fn visible(access: &mut Access, event: &Event, node: &str) -> Result<bool> {
	aidash_application::marketplace::events::visible(
		&mut crate::bootstrap::marketplace_distribution_scope(access),
		event,
		node,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn response(
	store: &Store,
	identity: &SubjectIdentity,
	page: aidash_application::authorization::projection::EventRead,
) -> Result<Response> {
	let aidash_application::authorization::projection::EventRead {
		events,
		cursor,
		partial,
		mut unconfirmed,
	} = page;
	let mut access = Access::begin(store, identity).await?;
	access.lists = true;
	// Distribution precedes catalog reads; repeat candidate filtering at handoff.
	storage::lock(&mut access.tx, false).await?;
	let result = aidash_application::marketplace::events::poll_events(
		&mut crate::bootstrap::marketplace_distribution_scope(&mut access),
		events,
		store.deployment.as_str(),
	)
	.await
	.map(|(events, left_out)| {
		// The second filter runs under a new authority and can meet a Node that
		// has stopped answering since the first one passed the event.
		unconfirmed.merge(left_out);
		crate::apps::execution::serializers::management::EventPage {
			events,
			cursor,
			partial,
			unconfirmed: unconfirmed.into_entries(),
		}
	})
	.map_err(Into::into);
	super::management::handoff(store, access, result).await
}
pub(crate) async fn frame(
	store: &Store,
	identity: &SubjectIdentity,
	event: &Event,
) -> Result<Option<String>> {
	let mut access = Access::begin(store, identity).await?;
	storage::lock(&mut access.tx, false).await?;
	let result = async {
		let Some(payload) = aidash_application::marketplace::events::frame(
			&mut crate::bootstrap::marketplace_distribution_scope(&mut access),
			event,
			store.deployment.as_str(),
		)
		.await?
		else {
			return Ok(None);
		};
		storage::credential_current(&mut access).await?;
		let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
		sender.try_send(payload).map_err(|_| {
			Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
		})?;
		// Commit the bounded insertion while revocation remains blocked.
		Ok(receiver.try_recv().ok())
	}
	.await;
	access.finish(result).await
}

#[cfg(test)]
#[path = "../tests/events.rs"]
mod tests;
