//! Durable source lineage retains every origin's live authority and ancestor budget.
use super::{Models, definition};
use crate::apps::knowledge::repositories::{access::Lease, unit_origins};
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::{memory::Unit, registry::EntityRef, semantic::EmbeddingConfig};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(super) struct OriginLease {
	pub run: Option<Uuid>,
	pub access: Access,
}
pub(super) struct Authorities {
	pub runs: BTreeSet<Uuid>,
	pub leases: Vec<OriginLease>,
}

impl Authorities {
	fn require_leases(&self) -> Result<()> {
		if self
			.runs
			.iter()
			.any(|run| !self.leases.iter().any(|lease| lease.run == Some(*run)))
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		Ok(())
	}
}

impl Models {
	pub(super) async fn add_source_origins<'a>(
		&self,
		units: impl Iterator<Item = &'a Unit> + Send,
	) -> Result<()> {
		if self.managed_pin().is_some() {
			// The managed Requester already holds current read authority on the
			// selected Units and pays for the consolidation with their Duty.
			return Ok(());
		}
		let mut lease = Lease::within(
			&self.store,
			&aidash_application::tenancy::TenancyScope::tenant(&self.bank.tenant)?,
		)
		.await?;
		let result = async {
			let mut runs = BTreeSet::new();
			for unit in units {
				let origin =
					unit_origins::load(&mut lease, unit.id)
						.await?
						.ok_or(Error::Forbidden(
							aidash_domain::settlement::ForbiddenReason::Unspecified,
						))?;
				if origin.revision != unit.revision {
					return Err(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					));
				}
				runs.extend(origin.runs);
				if runs.len() > self.policy.bounds.max_graph_visits {
					return Err(Error::Conflict(
						"memory origin lineage exceeds its allowance".into(),
					));
				}
			}
			Ok(runs)
		}
		.await;
		let runs = lease.finish(result).await?;
		self.add_origins(runs).await
	}
	pub(super) async fn add_origins(&self, runs: BTreeSet<Uuid>) -> Result<()> {
		let mut authorities = self.inference.lock().await;
		if authorities.runs.union(&runs).count() > self.policy.bounds.max_graph_visits {
			return Err(Error::Conflict(
				"memory origin lineage exceeds its allowance".into(),
			));
		}
		let mut leases = Vec::new();
		let mut admitted = BTreeSet::new();
		for run in runs {
			if authorities.runs.contains(&run)
				&& authorities
					.leases
					.iter()
					.any(|lease| lease.run == Some(run))
			{
				continue;
			}
			let access = self.current_origin(run).await?.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
			leases.push(OriginLease {
				run: Some(run),
				access,
			});
			admitted.insert(run);
		}
		authorities.leases.extend(leases);
		authorities.runs.extend(admitted);
		Ok(())
	}
	async fn current_origin(&self, run: Uuid) -> Result<Option<Access>> {
		let record: aidash_domain::Run = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(
			self.store
				.control_pool
				.in_scope(&self.store.run_tenancy(run).await?),
		)
		.await?;
		let foreign = record.home_node != self.bank.home || record.thread_id != self.bank.thread;
		if foreign && !self.node_query {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if let Some(mut parent) =
			crate::authorization::execution::access_for_run(&self.store, &record.metadata(), true)
				.await?
		{
			let result = async {
				if foreign
					&& !crate::apps::knowledge::repositories::sharing::can_read_published_node(
						&mut Lease::Inherited(&mut parent),
						&self.bank,
						&record.home_node,
						&self.bank.tenant,
					)
					.await?
				{
					return Err(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					));
				}
				let mut dependencies = Vec::with_capacity(self.roles.len() + 1);
				for role in &self.roles {
					dependencies.push(
						definition(
							&mut Lease::Inherited(&mut parent),
							&self.bank.tenant,
							&EntityRef {
								id: role.id.clone(),
								version: role.version.clone(),
							},
							&role.kind,
						)
						.await?,
					);
				}
				dependencies.push(
					definition(
						&mut Lease::Inherited(&mut parent),
						&self.bank.tenant,
						&self.provider,
						"memory",
					)
					.await?,
				);
				parent.track_memory_registry(&dependencies).await?;
				let mut child = Access::under_lease_on(&parent, &self.store.control_pool).await?;
				child.suspend().await?;
				Ok(child)
			}
			.await;
			return parent.finish(result).await.map(Some);
		}
		Ok(None)
	}
	/// Check before cached results, provider I/O, and publication after I/O.
	pub(crate) async fn require_origins(&self, model: Option<&EntityRef>) -> Result<()> {
		let mut authorities = self.inference.lock().await;
		authorities.require_leases()?;
		for OriginLease { run, access } in &mut authorities.leases {
			if let Some(run) = run {
				*access = self.current_origin(*run).await?.ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?;
			}

			access.resume_inherited().await?;
			let current: Result<()> = async {
				if let Some(run) = run {
					self.require_origin_live(access, *run).await?;
				}
				if let Some(reference) = model {
					let resource = crate::authorization::catalog::resource(
						access,
						self.role(reference, "model")?,
					);
					access.require(&resource, "model.infer").await?;
				}
				Ok(())
			}
			.await;
			access.suspend().await?;
			current?;
		}
		Ok(())
	}
	pub(super) async fn model_attribution(
		&self,
		attempt: Uuid,
	) -> Result<Option<crate::generation::budget::Attribution>> {
		let mut authorities = self.inference.lock().await;
		authorities.require_leases()?;
		let Some(run) = self.run.or_else(|| authorities.runs.first().copied()) else {
			return Ok(None);
		};
		let mut accesses: Vec<_> = authorities
			.leases
			.iter_mut()
			.filter(|origin| origin.run.is_some())
			.map(|origin| &mut origin.access)
			.collect();
		crate::generation::budget::capture_many(&mut accesses, &self.store, run, attempt).await
	}
	pub(super) async fn reserve_embedding(
		&self,
		config: &EmbeddingConfig,
		text: &str,
		origin: crate::generation::embedding::Origin,
		optional: bool,
	) -> Result<Option<crate::generation::embedding::Reservation>> {
		let mut authorities = self.inference.lock().await;
		authorities.require_leases()?;
		let mut accesses: Vec<_> = authorities
			.leases
			.iter_mut()
			.map(|origin| &mut origin.access)
			.collect();
		crate::generation::embedding::reserve_many(
			&mut accesses,
			&self.store,
			aidash_application::tenancy::TenancyScope::tenant(&self.bank.tenant)?,
			self.bank.thread,
			config,
			text,
			origin,
			optional,
		)
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_recorded_run_without_an_origin_lease_cannot_reach_provider_budgeting() {
		let authorities = Authorities {
			runs: BTreeSet::from([Uuid::now_v7()]),
			leases: vec![],
		};
		assert!(matches!(
			authorities.require_leases(),
			Err(Error::Forbidden(_))
		));
		let manual = Authorities {
			runs: BTreeSet::new(),
			leases: vec![],
		};
		assert!(manual.require_leases().is_ok());
	}
}
