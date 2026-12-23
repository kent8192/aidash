//! Durable source lineage retains every origin's live authority and ancestor budget.
use super::{Models, definition};
use crate::apps::knowledge::repositories::{access::Lease, unit_origins};
use crate::{
	Error, Result,
	authorization::{
		access::{Access, PinnedAuthority},
		execution::with_run_access_boxed,
	},
};
use aidash_application::OutsideTx;
use aidash_domain::{RunMetadata, memory::Unit, registry::EntityRef, semantic::EmbeddingConfig};
use futures_util::future::BoxFuture;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(super) struct OriginLease {
	pub run: Option<Uuid>,
	pub authority: PinnedAuthority,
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
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
}

/// Models prepared under the caller's lease. Their Run origins are read in
/// transactions of their own, so the caller closes its lease and then calls
/// [`Self::resolve_origins`] (#2144). Until then every model call that needs
/// an origin is refused.
#[must_use = "resolve the Run origins once the caller's lease is closed"]
pub(crate) struct PreparedModels {
	pub(super) models: Models,
	/// The Run whose authority and allowance the model calls use.
	pub(super) origin: Option<RunMetadata>,
	/// Every Run a stored Unit came from, `origin` included.
	pub(super) lineage: BTreeSet<Uuid>,
}

impl PreparedModels {
	/// For reads under the caller's own lease, which need no origin.
	pub(crate) fn models(&self) -> &Models {
		&self.models
	}

	pub(crate) fn resolve_origins(self, outside: &mut OutsideTx) -> BoxFuture<'_, Result<Models>> {
		Box::pin(async move {
			let Self {
				mut models,
				origin,
				lineage,
			} = self;
			outside.assert_current_task("PreparedModels::resolve_origins");
			if let Some(run) = origin {
				match models.pin_run(outside, &run, None).await? {
					Some(authority) => models.inference.get_mut().leases.push(OriginLease {
						run: Some(run.id),
						authority,
					}),
					None if models.agent_model.is_some() => {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::AuthorityChanged,
						));
					}
					// The Run stays recorded without a lease, which refuses its paid
					// calls and still allows a recall that needs none.
					None => {}
				}
			}
			models.add_origins(outside, lineage).await?;
			Ok(models)
		})
	}
}

/// The futures here are boxed so that a model call's own `Send` proof stops at
/// each of them (see [`Access::scoped_boxed`]).
impl Models {
	pub(super) fn add_source_origins<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		units: impl Iterator<Item = &'a Unit> + Send + 'a,
	) -> BoxFuture<'a, Result<()>> {
		Box::pin(async move {
			if self.managed_pin().is_some() {
				// The managed Requester already holds current read authority on the
				// selected Units and pays for the consolidation with their Duty.
				return Ok(());
			}
			let runs = self
				.store
				.pool
				.scoped_with(
					outside,
					&aidash_application::tenancy::TenancyScope::tenant(&self.bank.tenant)?,
					async |tx| {
						let mut lease = Lease::BorrowedWithoutSubject(tx);
						let mut runs = BTreeSet::new();
						for unit in units {
							let origin = unit_origins::load(&mut lease, unit.id).await?.ok_or(
								Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
							)?;
							if origin.revision != unit.revision {
								return Err(Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::AuthorityChanged,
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
					},
				)
				.await?;
			self.add_origins(outside, runs).await
		})
	}
	pub(super) fn add_origins<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		runs: BTreeSet<Uuid>,
	) -> BoxFuture<'a, Result<()>> {
		Box::pin(async move {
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
				let authority =
					self.current_origin(outside, run)
						.await?
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::AuthorityChanged,
						))?;
				leases.push(OriginLease {
					run: Some(run),
					authority,
				});
				admitted.insert(run);
			}
			authorities.leases.extend(leases);
			authorities.runs.extend(admitted);
			Ok(())
		})
	}
	fn current_origin<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		run: Uuid,
	) -> BoxFuture<'a, Result<Option<PinnedAuthority>>> {
		Box::pin(async move {
			let scope = self.store.run_tenancy_with(outside, run).await?;
			let record: aidash_domain::Run = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(self.store.control_pool.in_scope_with(outside, &scope))
			.await?;
			let foreign =
				record.home_node != self.bank.home || record.thread_id != self.bank.thread;
			if foreign && !self.node_query {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let reader = foreign.then_some(record.home_node.as_str());
			self.pin_run(outside, &record.metadata(), reader).await
		})
	}
	/// Pin the current authority of `run`, or `None` without a grant. `reader`
	/// is the Run's Node when it reads this bank from outside its Thread.
	fn pin_run<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		run: &'a RunMetadata,
		reader: Option<&'a str>,
	) -> BoxFuture<'a, Result<Option<PinnedAuthority>>> {
		with_run_access_boxed(outside, &self.store, run, move |access, _| {
			self.admit_origin(access, reader)
		})
	}
	/// Admit every role and the provider under the Run's own authority, then
	/// pin it. A caller's catalog admissions grant an origin nothing.
	fn admit_origin<'a>(
		&'a self,
		access: &'a mut Access,
		reader: Option<&'a str>,
	) -> BoxFuture<'a, Result<PinnedAuthority>> {
		Box::pin(async move {
			if let Some(node) = reader
				&& !crate::apps::knowledge::repositories::sharing::can_read_published_node(
					&mut Lease::Inherited(access),
					&self.bank,
					node,
					&self.bank.tenant,
				)
				.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let mut dependencies = Vec::with_capacity(self.roles.len() + 1);
			for role in &self.roles {
				dependencies.push(
					definition(
						&mut Lease::Inherited(access),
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
					&mut Lease::Inherited(access),
					&self.bank.tenant,
					&self.provider,
					"memory",
				)
				.await?,
			);
			access.track_memory_registry(&dependencies).await?;
			access.pinned(&self.store.control_pool)
		})
	}
	/// Check before cached results, provider I/O, and publication after I/O.
	pub(crate) fn require_origins<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		model: Option<&'a EntityRef>,
	) -> BoxFuture<'a, Result<()>> {
		Box::pin(async move {
			let mut authorities = self.inference.lock().await;
			authorities.require_leases()?;
			for OriginLease { run, authority } in &mut authorities.leases {
				let run = *run;
				if let Some(run) = run {
					*authority =
						self.current_origin(outside, run)
							.await?
							.ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							))?;
				}
				authority
					.scoped(outside, move |access, _| {
						self.require_current(access, run, model)
					})
					.await?;
			}
			Ok(())
		})
	}
	fn require_current<'a>(
		&'a self,
		access: &'a mut Access,
		run: Option<Uuid>,
		model: Option<&'a EntityRef>,
	) -> BoxFuture<'a, Result<()>> {
		Box::pin(async move {
			if let Some(run) = run {
				self.require_origin_live(access, run).await?;
			}
			if let Some(reference) = model {
				let resource =
					crate::authorization::catalog::resource(access, self.role(reference, "model")?);
				access.require(&resource, "model.infer").await?;
			}
			Ok(())
		})
	}
	pub(crate) fn model_attribution<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		attempt: Uuid,
	) -> BoxFuture<'a, Result<Option<crate::generation::budget::Attribution>>> {
		Box::pin(async move {
			let authorities = self.inference.lock().await;
			authorities.require_leases()?;
			let Some(run) = self.run.or_else(|| authorities.runs.first().copied()) else {
				return Ok(None);
			};
			let origins: Vec<_> = authorities
				.leases
				.iter()
				.filter(|origin| origin.run.is_some())
				.map(|origin| &origin.authority)
				.collect();
			crate::generation::budget::capture_many(outside, &origins, &self.store, run, attempt)
				.await
		})
	}
	pub(crate) fn reserve_embedding<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		config: &'a EmbeddingConfig,
		text: &'a str,
		origin: crate::generation::embedding::Origin,
		optional: bool,
	) -> BoxFuture<'a, Result<Option<crate::generation::embedding::Reservation>>> {
		Box::pin(async move {
			let authorities = self.inference.lock().await;
			authorities.require_leases()?;
			let origins: Vec<_> = authorities
				.leases
				.iter()
				.map(|origin| &origin.authority)
				.collect();
			crate::generation::embedding::reserve_many(
				outside,
				&origins,
				&self.store,
				aidash_application::tenancy::TenancyScope::tenant(&self.bank.tenant)?,
				self.bank.thread,
				config,
				aidash_domain::semantic::EmbeddingInput::Text(text),
				origin,
				optional,
			)
			.await
		})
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
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged
			))
		));
		let manual = Authorities {
			runs: BTreeSet::new(),
			leases: vec![],
		};
		assert!(manual.require_leases().is_ok());
	}
}
