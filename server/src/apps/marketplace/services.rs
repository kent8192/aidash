//! Tenant-owned distribution and immutable, separately approved installations.
//! Legacy node-wide Marketplace routes remain in the registry app.
mod distribution;
pub(crate) use distribution::{deliver, resume_deliveries};
pub(crate) mod duty_templates;
pub(crate) mod events;
pub(crate) mod installations;
pub(crate) mod management;
pub(crate) mod migration_seed;
pub mod recalls;
pub(crate) mod storage;

pub(crate) use installations::{active, propagate_provenance};
pub(crate) use storage::lock as lock_catalog;

use crate::registry::{EntityRef, Entry};
use uuid::Uuid;

use serde_json::Value;

/// Recheck the immutable dependency graph at each worker boundary.
pub(crate) async fn check_pinned(
	access: &mut crate::authorization::access::Access,
	entry: &Entry,
) -> crate::Result<()> {
	aidash_application::marketplace::installations::check_pinned(
		&mut crate::bootstrap::marketplace_definitions_scope(access),
		entry,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn registry_response(
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	entries: Vec<Entry>,
	single: bool,
) -> crate::Result<Response> {
	use crate::Error;
	if entries.iter().all(|entry| entry.installation.is_none()) {
		return if single {
			Ok(Response::ok().with_json(&entries.into_iter().next().ok_or(
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
			)?)?)
		} else {
			Ok(Response::ok().with_json(&entries)?)
		};
	}
	let store = store.clone();
	let identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			let deployment = store.deployment.clone();
			management::with_locked_handoff_boxed(
				outside,
				&store,
				&identity,
				false,
				move |access| {
					Box::pin(async move {
						let output = aidash_application::marketplace::events::registry_entries(
							&mut crate::bootstrap::marketplace_distribution_scope(access),
							entries,
							single,
							deployment.as_str(),
						)
						.await?;
						if single {
							Ok(serde_json::to_value(output.into_iter().next().ok_or(
								Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
							)?)?)
						} else {
							Ok(serde_json::to_value(output)?)
						}
					})
				},
			)
			.await
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value
}
pub(crate) async fn state_response(
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	mut state: crate::apps::execution::serializers::state::StateResponse,
) -> crate::Result<Response> {
	use crate::Error;
	if state
		.registry
		.iter()
		.all(|entry| entry.installation.is_none())
		&& !state
			.events
			.iter()
			.any(|event| event.kind.starts_with("marketplace."))
	{
		return Ok(Response::ok().with_json(&state)?);
	}
	let store = store.clone();
	let identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			let deployment = store.deployment.clone();
			management::with_locked_handoff_boxed(
				outside,
				&store,
				&identity,
				false,
				move |access| {
					Box::pin(async move {
						access.begin_state_registry_preload();
						let mut catalog = crate::bootstrap::catalog_scope(access);
						aidash_application::ports::catalog::CatalogScope::documents(&mut catalog)
							.await?;
						let mut scope = crate::bootstrap::marketplace_distribution_scope(access);
						state.registry = aidash_application::marketplace::events::state_registry(
							&mut scope,
							state.registry,
							deployment.as_str(),
						)
						.await?;
						state.events = aidash_application::marketplace::events::state_events(
							&mut scope,
							state.events,
							deployment.as_str(),
						)
						.await?;
						Ok(state)
					})
				},
			)
			.await
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value
}

pub use super::serializers::contracts::{
	Activate, Audience, AudienceInput, Configure, DependencyBinding, Detail, Install, Installation,
	InstallationRevision, Projection, PublicationPreview, Publish, Summary,
};
use reinhardt::Response;
