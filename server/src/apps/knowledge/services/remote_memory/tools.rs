//! Remote grant memory binding resolution for Built-in Memory tools served by Home (ADR 0217).
use crate::apps::knowledge::repositories::access::Lease;
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::semantic::{
	Failure,
	remote::{Binding as Semantic, NativeBinding},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// The grant's native binding, still current on the Home.
pub(crate) async fn binding(
	store: &Store,
	lease: &mut Lease<'_>,
	grant: Uuid,
) -> Result<NativeBinding> {
	let saved: Option<serde_json::Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("semantic"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(grant)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?;
	let semantic: Semantic = serde_json::from_value(saved.ok_or(Error::Forbidden)?)?;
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
	.await?;
	if current != binding {
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	}
	Ok(binding)
}
