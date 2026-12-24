//! The Home's saved memory binding of a Remote Grant, for the memory tools it serves (ADR 0241).
//!
//! The banks come from that binding, revalidated against the Home's current state, and never
//! from the request.
use crate::apps::knowledge::repositories::access::Lease;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, store::Store};
use aidash_domain::semantic::{
	Failure,
	remote::{Binding as Semantic, NativeBinding},
};
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use uuid::Uuid;

/// The grant's native binding, still current on the Home.
pub(crate) async fn binding(
	store: &Store,
	lease: &mut Lease<'_>,
	grant: Uuid,
) -> Result<NativeBinding> {
	let mut query = Query::select();
	query
		.column(Alias::new("semantic"))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("id").eq(Expr::value(grant)));
	let saved: Option<serde_json::Value> = lock_order::scalar_optional(
		lease.tx().as_mut(),
		LockResource::AuthorizationRemoteGrants,
		vec![LockKey::Uuid(grant)],
		LockMode::Share,
		None,
		query,
	)
	.await?;
	let semantic: Semantic = serde_json::from_value(saved.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?)?;
	let binding = semantic
		.native()
		.ok_or_else(|| Error::Invalid("this Remote Grant carries no Home memory".into()))?
		.clone();
	let current = super::bind(
		store.deployment.as_str(),
		lease,
		binding.participant.bank.thread,
		&binding.selection,
		binding.generation.as_ref(),
	)
	.await?
	.pinned_by(&binding);
	if current != binding {
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	}
	Ok(binding)
}
