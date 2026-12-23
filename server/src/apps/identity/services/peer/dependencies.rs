//! Bounded dependency traversal. A peer evaluates only its local graph and
//! returns the remaining node-qualified edges; it never calls another peer.
//! The initiating reader must have an explicit mapping at every authority.
use crate::{Result, authorization::access::Access, federation::Federation};

use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use uuid::Uuid;

#[derive(Clone)]
pub struct PeerDependencies {
	runtime: Federation,
}

#[reinhardt::injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> PeerDependencies {
	PeerDependencies { runtime }
}

impl PeerDependencies {
	pub(crate) async fn verify(&self, admitted: Admitted, input: Input) -> Result<Checked> {
		verify(self.runtime.clone(), admitted, input).await
	}
}

pub(crate) async fn verify(f: Federation, admitted: Admitted, input: Input) -> Result<Checked> {
	aidash_application::federation::dependencies::require_local_target(
		&input.reference,
		&admitted.receiver.to_string(),
	)?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async move |outside| {
			let admitted_for_work = admitted.clone();
			super::with_access(outside, &f, &admitted, false, move |access, _within| {
				Box::pin(async move {
					access.set_node(admitted_for_work.receiver.node.clone());
					aidash_application::federation::dependencies::verify_peer(
						&mut crate::bootstrap::dependency_scope(access),
						&input.reference,
					)
					.await
					.map_err(Into::into)
				})
			})
			.await
		},
	))
	.await
}

impl Access {
	/// Append an edge even when the local graph has already visited a source.
	/// Deduplication happens at the coordinator, after each edge's authority is checked.
	pub(crate) async fn received_semantic_visible(&mut self, run: Uuid) -> Result<bool> {
		let bound: Option<(String, Uuid, String)> = if let Some(bound) = self.state_received(run) {
			bound
		} else {
			let query_bind_1 = run;
			let query_bind_2 = &self.identity.tenant;
			crate::database::native::query_as(
				&Query::select()
					.columns(["source_node", "grant_id", "node"].map(Alias::new))
					.from(Alias::new("authorization_remote_admissions"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND tenant=? AND description->'semantic'->>'mode'='required_home')"
							.to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["source_node", "grant_id", "node"])
			.fetch_optional(&mut **self.tx)
			.await?
		};
		let Some((node_id, grant_id, node)) = bound else {
			return Ok(true);
		};
		let reference = Reference::Grant {
			node_id,
			// The Node this Run executes at, which the Home's grant names.
			execution_node: format!("{}/{node}", self.node_id),
			grant_id,
			admission_id: run,
		};
		if let Some(pending) = &mut self.dependency_frontier {
			pending.push(reference);
			return Ok(pending.len() <= LIMIT);
		}
		self.verify_dependencies(vec![reference]).await
	}

	pub(crate) async fn verify_dependencies(&mut self, pending: Vec<Reference>) -> Result<bool> {
		use aidash_application::ports::federation::dependencies::DependencyTransport;
		let reach = crate::bootstrap::dependency_transport(self);
		let cached = self.grant_dependency_checks.clone();
		let transport: &dyn DependencyTransport = match &cached {
			Some(checks) => checks,
			None => &reach,
		};
		aidash_application::federation::dependencies::verify_all(
			&mut crate::bootstrap::dependency_scope(self),
			transport,
			pending,
		)
		.await
		.map_err(Into::into)
	}
}

use reinhardt::query::QueryStatementBuilder as _;

use aidash_application::federation::inbound::Admitted;

use reinhardt::query::SimpleExpr;

pub(crate) use aidash_domain::federation::dependencies::{Checked, Input, LIMIT, Reference};

impl Access {
	pub(crate) async fn foreign_run_base_visible(
		&mut self,
		run: &crate::domain::RunMetadata,
	) -> Result<bool> {
		aidash_application::federation::foreign_reads::visible(
			&mut crate::bootstrap::foreign_run_read_scope(self),
			run,
		)
		.await
		.map_err(Into::into)
	}
}
