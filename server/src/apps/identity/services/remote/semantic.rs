//! Home-side authority for explicitly disclosed remote semantic context.
use super::Inspection;
use crate::semantic::remote::{Operation, Receipt};
use crate::{
	Error, Result,
	authorization::access::Access,
	domain::Task,
	federation::Federation,
	semantic::remote::{Binding, Failure, Request},
};

use uuid::Uuid;

pub(crate) async fn binding(
	f: &Federation,
	access: &mut Access,
	task: &Task,
	node: &str,
	inspection: &Inspection,
	request: &Request,
) -> Result<Binding> {
	aidash_application::authorization::source::semantic::binding(
		&mut crate::bootstrap::source_semantic_binding_scope(f, access),
		task,
		node,
		inspection,
		request,
	)
	.await
	.map_err(Into::into)
}

pub(crate) fn failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		Error::Forbidden
		| Error::Unauthorized
		| Error::AccountSuspended { .. }
		| Error::CredentialForbidden(_)
		| Error::CredentialUnauthorized(_) => Failure::Authority,
		Error::Invalid(_) | Error::NotFound(_) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}

pub(crate) async fn search(
	f: Federation,
	admitted: Admitted,
	operation: Operation,
) -> Result<Receipt> {
	let node = admitted.sender.to_string();
	let receiver = admitted.receiver;
	// The remote grant this Home issued names the Tenant of the search.
	let scope = f
		.store
		.remote_tenancy(operation.admission_id, operation.grant_id)
		.await?;
	// The search commits its description lease for the query embedding and
	// reads its candidates again afterwards (ADR 0224).
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async move |outside| {
			search_with_outside(outside, &f, &receiver, scope, &node, operation).await
		},
	))
	.await
}

/// Keep `Repository` construction outside `search_boxed`'s `async move` so
/// `Repository<'r>` stays a concrete lifetime for `SemanticSearchRepository`
/// and `Send` proofs (`local::call`).
async fn search_with_outside(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	receiver: &aidash_domain::nodes::NodeAddress,
	scope: aidash_application::tenancy::TenancyScope,
	node: &str,
	operation: Operation,
) -> Result<Receipt> {
	let repo = crate::bootstrap::source_semantic_search_repository(f, receiver, scope);
	search_boxed(outside, &repo, node, operation).await
}

fn search_boxed<'o, 'r>(
	outside: &'o mut aidash_application::OutsideTx,
	repo: &'o crate::apps::identity::repositories::remote_grants::search::Repository<'r>,
	node: &'o str,
	operation: Operation,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Receipt>> + Send + 'o>> {
	Box::pin(async move {
		aidash_application::authorization::source::search::search(outside, repo, node, operation)
			.await
			.map_err(Into::into)
	})
}

impl Access {
	pub(crate) async fn remote_semantic_sources(&mut self, grant: Uuid) -> Result<()> {
		crate::apps::knowledge::repositories::remote_memory_reads::visible(self, grant).await?;
		aidash_application::authorization::source::provenance::verify(
			&mut crate::bootstrap::source_semantic_provenance_scope(self),
			grant,
		)
		.await
		.map_err(Into::into)
	}
}
use aidash_application::federation::inbound::Admitted;
