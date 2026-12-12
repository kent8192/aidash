//! Durable remote metadata dependencies and live checks on subsequent delivery.
use super::super::access::Access;
use crate::{
	Result,
	federation::{DiscoveredAgent, Federation},
	registry::digest,
};
use reinhardt::injectable;
use reinhardt::query::Alias;
use reinhardt::query::Expr;
use reinhardt::query::OnConflict;
use reinhardt::query::PostgresQueryBuilder;
use reinhardt::query::Query;
use reinhardt::query::SimpleExpr;

use reinhardt::query::QueryStatementBuilder as _;

use uuid::Uuid;

impl Access {
	/// Record what a Run found by discovery. `same_tenant` names the Nodes of the Run's own Tenant
	/// among them: a later read of their Agents is decided here, without asking the Node.
	pub(crate) async fn track_discovery(
		&mut self,
		agents: &[DiscoveredAgent],
		same_tenant: &std::collections::BTreeSet<String>,
		run_only: bool,
	) -> Result<()> {
		let Some(run) = self.read_run else {
			return Ok(());
		};
		let own = self.node_reference().to_owned();
		let (ids, versions) = agents
			.iter()
			.filter(|card| card.node_id == own)
			.map(|card| (card.entity.id.clone(), card.entity.version.clone()))
			.unzip();
		crate::bootstrap::run_visibility_scope(self)
			.record_registry_reads(run, ids, versions, run_only)
			.await?;
		// This independent commit precedes invocation/context persistence, so a
		// killed worker cannot retain metadata without its visibility dependency.
		let mut tx = self.pool.begin(&self.tenancy()?).await?;
		for agent in agents.iter().filter(|agent| agent.node_id != own) {
			let metadata = serde_json::to_value(&agent.entity)?;
			let conflict =
				OnConflict::columns(["run_id", "node_id", "entry_id", "entry_version", "digest"]);
			let conflict = if run_only {
				conflict.do_nothing()
			} else {
				conflict
					.update_columns(["run_only"])
					.action_and_where(Expr::col(("authorization_run_remote_reads", "run_only")))
			};
			{
				let query_bind_1 = run;
				let query_bind_2 = &agent.node_id;
				let query_bind_3 = &agent.entity.id;
				let query_bind_4 = &agent.entity.version;
				let query_bind_5 = digest(&metadata);
				let query_bind_6 = metadata;
				let query_bind_7 = same_tenant.contains(&agent.node_id);
				crate::database::native::query(
					&Query::insert()
						.into_table(Alias::new("authorization_run_remote_reads"))
						.columns([
							Alias::new("run_id"),
							Alias::new("node_id"),
							Alias::new("entry_id"),
							Alias::new("entry_version"),
							Alias::new("digest"),
							Alias::new("metadata"),
							Alias::new("tenant"),
							Alias::new("same_tenant"),
							Alias::new("run_only"),
						])
						.from_subquery(
							Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_4.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_5.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_6.to_owned()).into()],
								))
								.expr(crate::database::scope::tenant())
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_7).into()],
								))
								.expr(Expr::value(run_only))
								.to_owned(),
						)
						.on_conflict(conflict)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
		}
		tx.commit().await?;
		Ok(())
	}

	pub(crate) async fn remote_reads(
		&mut self,
		run: Uuid,
	) -> Result<aidash_application::ports::federation::registry_reads::RemoteReads> {
		let transport = crate::bootstrap::dependency_transport(self);
		aidash_application::federation::registry_reads::reads(
			&mut crate::bootstrap::run_visibility_scope(self),
			&transport,
			run,
		)
		.await
		.map_err(Into::into)
	}
}

pub(crate) use crate::apps::identity::serializers::peer_reads::VerifyInput;

use aidash_application::federation::inbound::Admitted;

#[derive(Clone)]
pub struct PeerReads {
	pub(crate) runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide_reads(#[inject] runtime: Federation) -> PeerReads {
	PeerReads { runtime }
}

impl PeerReads {
	pub(crate) async fn verify(&self, admitted: Admitted, input: VerifyInput) -> Result<bool> {
		let f = self.runtime.clone();
		aidash_domain::federation::registry_reads::validate(&input.references)?;
		let mut access = super::access(&f, &admitted).await?;
		let result = aidash_application::federation::registry_reads::verify(
			&mut crate::bootstrap::registry_verification_scope(
				&mut access,
				&admitted.receiver.node,
			),
			&input.references,
		)
		.await
		.map_err(Into::into);
		access.finish(result).await
	}
}
