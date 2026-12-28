//! Operation-local answers for authorities discovered by a borrowed access.
//! Never look up an authority remotely from a transaction, even on a miss.
use super::SubjectIdentity;
use crate::apps::identity::models::{DashboardExecutionOrigin, DashboardMapping};
use crate::authorization::execution::conductor::plan::authoring;
use crate::database::native::{Opening, Pool, ended, with_disposal_fence};
use crate::{Error, Result};
use aidash_application::{OutsideTx, ports::accounts::Authority, tenancy::TenancyScope};
use aidash_domain::{ForbiddenReason, accounts::DurableOrigin};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

#[derive(Clone, Copy)]
enum Denial {
	Suspended(u64),
	Disabled,
	Refused(ForbiddenReason),
	Unavailable,
}

impl From<aidash_application::Error> for Denial {
	fn from(error: aidash_application::Error) -> Self {
		use aidash_application::Error as E;
		match error {
			E::AccountSuspended { epoch } => Self::Suspended(epoch),
			E::IdentityDisabled => Self::Disabled,
			E::ForbiddenBecause(reason) => Self::Refused(reason),
			_ => Self::Unavailable,
		}
	}
}
impl From<Denial> for Error {
	fn from(error: Denial) -> Self {
		use aidash_application::Error as E;
		match error {
			Denial::Suspended(epoch) => E::AccountSuspended { epoch },
			Denial::Disabled => E::IdentityDisabled,
			Denial::Refused(reason) => E::ForbiddenBecause(reason),
			Denial::Unavailable => E::IdentityStatusUnavailable,
		}
		.into()
	}
}

type Answer<T> = std::result::Result<T, Denial>;
type Bound = (Uuid, Option<Uuid>, Option<u64>, Option<u64>);

fn key(origin: &DurableOrigin) -> Bound {
	(
		origin.identity_id,
		origin.account_id,
		origin.suspension_epoch,
		origin.source_disable_epoch,
	)
}

#[derive(Default)]
pub(crate) struct OriginChecks {
	mappings: BTreeMap<Uuid, (Uuid, Uuid, i64)>,
	sources: BTreeMap<Uuid, Answer<Option<DurableOrigin>>>,
	legacy: BTreeMap<Uuid, (Uuid, Uuid)>,
	saved: BTreeMap<Uuid, (Uuid, Bound)>,
	answers: BTreeMap<Bound, Answer<()>>,
}

fn changed() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

#[derive(Clone, Copy)]
enum Boundary {
	Ordinary,
	Run(Uuid, Option<Uuid>),
	Refresh(Uuid),
}

impl OriginChecks {
	pub(crate) async fn for_run(
		opening: &Opening,
		pool: &Pool,
		scope: &TenancyScope,
		subject: &str,
		run: Uuid,
		card: Option<Uuid>,
	) -> Result<Option<Arc<Self>>> {
		Self::load(
			opening,
			pool,
			scope,
			Some(subject),
			Boundary::Run(run, card),
		)
		.await
	}

	pub(crate) async fn for_worker(
		opening: &Opening,
		pool: &Pool,
		scope: &TenancyScope,
		subject: &str,
		run: Uuid,
	) -> Result<Option<Arc<Self>>> {
		Self::load(opening, pool, scope, Some(subject), Boundary::Refresh(run)).await
	}

	pub(crate) async fn prepare(
		opening: &Opening,
		pool: &Pool,
		scope: &TenancyScope,
		subject: &str,
	) -> Result<Option<Arc<Self>>> {
		Self::load(opening, pool, scope, Some(subject), Boundary::Ordinary).await
	}

	/// [`Self::prepare`] on the copy that serves a moved Node, for a caller that
	/// holds the token and has checked the Binding at home.
	pub(crate) async fn on_copy(
		outside: &mut OutsideTx,
		pool: &Pool,
		identity: &SubjectIdentity,
	) -> Result<Option<Arc<Self>>> {
		let scope = identity.tenancy()?;
		with_disposal_fence(outside, "OriginChecks::on_copy", async |opening| {
			ended(Self::prepare(&opening, pool, &scope, &identity.subject).await)
		})
		.await
	}

	/// [`Self::for_run`] with the Binding of `identity`, for a caller that holds
	/// the token.
	pub(crate) async fn for_run_with(
		outside: &mut OutsideTx,
		pool: &Pool,
		identity: &SubjectIdentity,
		run: Uuid,
	) -> Result<Option<Arc<Self>>> {
		let scope = identity.tenancy()?;
		with_disposal_fence(outside, "OriginChecks::for_run", async |opening| {
			ended(
				async {
					identity.check_binding_opening(&opening, pool).await?;
					Self::for_run(&opening, pool, &scope, &identity.subject, run, None).await
				}
				.await,
			)
		})
		.await
	}

	/// [`Self::for_worker`] with the Binding of `identity`, which stays as it is
	/// when it was removed, for a caller that holds the token.
	pub(crate) async fn for_worker_with(
		outside: &mut OutsideTx,
		pool: &Pool,
		scope: &TenancyScope,
		identity: &SubjectIdentity,
		run: Uuid,
	) -> Result<Option<Arc<Self>>> {
		with_disposal_fence(outside, "OriginChecks::for_worker", async |opening| {
			ended(
				async {
					identity
						.check_binding_read_only_opening(&opening, pool)
						.await?;
					Self::for_worker(&opening, pool, scope, &identity.subject, run).await
				}
				.await,
			)
		})
		.await
	}

	pub(crate) async fn credentials(
		outside: &mut OutsideTx,
		pool: &Pool,
		scope: &TenancyScope,
	) -> Result<Option<Arc<Self>>> {
		with_disposal_fence(outside, "OriginChecks::credentials", async |opening| {
			ended(Self::load(&opening, pool, scope, None, Boundary::Ordinary).await)
		})
		.await
	}

	pub(crate) async fn candidate_subjects(
		db: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		subject: &str,
	) -> Result<Vec<String>> {
		// Producer::lend can enter a different subject while walking
		// dependencies, including on a reopened worker. Restrict
		// candidates to grants the reader could actually borrow.
		// orm-query-exception: Select bound grant IDs as an IN subquery of the live producer query.
		let bindings = Query::select()
			.column(Alias::new("grant_id"))
			.from(Alias::new("authorization_remote_execution"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.to_owned();
		let query = Query::select()
			.distinct()
			.column(Alias::new("root_subject"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").in_subquery(bindings))
			.and_where(
				crate::apps::identity::repositories::remote_grants::live_condition(
					"authorization_remote_grants",
				),
			)
			.to_string(PostgresQueryBuilder);
		let mut subjects = crate::database::native::query_scalar::<String>(&query)
			.scalar_all(db)
			.await?;
		subjects.push(subject.to_owned());
		Ok(subjects)
	}

	async fn load(
		opening: &Opening,
		pool: &Pool,
		scope: &TenancyScope,
		subject: Option<&str>,
		boundary: Boundary,
	) -> Result<Option<Arc<Self>>> {
		let Some(authority) = pool.dashboard_policy().and_then(|p| p.authority) else {
			return Ok(None);
		};
		let Some(tenant) = scope.tenant_name() else {
			return Ok(None);
		};
		let tenant = tenant.as_str();
		// Recipients, publishers and peer credentials can differ from the caller.
		// Read their candidate keys together, then release the connection before I/O.
		let mut checks = pool
			.open_atomic(opening, scope, async |db| {
				let mut checks = Self::default();
				if let Some(subject) = subject {
					let focus = match boundary {
						Boundary::Ordinary => None,
						Boundary::Run(id, card) => Some((id, card)),
						Boundary::Refresh(id) => Some((id, None)),
					};
					let ids = match focus {
						Some((id, card)) => {
							DashboardExecutionOrigin::coordination_ids(db, tenant, id, card).await?
						}
						None => {
							DashboardExecutionOrigin::candidate_ids(db, tenant, subject).await?
						}
					};
					for (run, mapping, source) in DashboardExecutionOrigin::legacy_bindings(
						db,
						tenant,
						subject,
						focus.map(|_| ids.as_slice()),
					)
					.await?
					{
						checks.legacy.insert(run, (mapping, source));
					}
					if !ids.is_empty() {
						let origins = DashboardExecutionOrigin::objects()
							.filter(DashboardExecutionOrigin::field_run_id().is_in(ids))
							.filter(DashboardExecutionOrigin::field_tenant().eq(tenant));
						for row in origins.all_with_db(db).await? {
							if let Ok(bound) = row.bound() {
								checks
									.saved
									.insert(row.run_id(), (row.mapping_id(), key(&bound)));
							}
						}
					}
				}
				let enabled = || {
					DashboardMapping::objects()
						.filter(DashboardMapping::field_tenant().eq(tenant))
						.filter(DashboardMapping::field_enabled().eq(true))
				};
				let mut mappings = enabled();
				if let Some(subject) = subject {
					let mut subjects = Self::candidate_subjects(db, tenant, subject).await?;
					if let Boundary::Run(run, _) | Boundary::Refresh(run) = boundary {
						subjects.extend(authoring::pending_requester(db, tenant, run).await?);
					}
					mappings = mappings.filter(DashboardMapping::field_subject().is_in(subjects));
				}
				let mut rows = mappings.all_with_db(db).await?;
				if !matches!(boundary, Boundary::Ordinary) {
					let mut needed = checks
						.saved
						.values()
						.map(|v| v.0)
						.chain(checks.legacy.values().map(|v| v.0))
						.collect::<std::collections::BTreeSet<_>>();
					for row in &rows {
						needed.remove(&row.id);
					}
					if !needed.is_empty() {
						rows.extend(
							enabled()
								.filter(
									DashboardMapping::field_id()
										.is_in(needed.into_iter().collect::<Vec<_>>()),
								)
								.all_with_db(db)
								.await?,
						);
					}
				}
				for row in rows {
					checks.mappings.insert(
						row.id,
						(row.identity_id(), row.credential_id(), row.revision),
					);
				}
				Ok(checks)
			})
			.await?;
		if checks.mappings.is_empty() && checks.saved.is_empty() && checks.legacy.is_empty() {
			return Ok(Some(Arc::new(checks)));
		}
		let runs = subject.is_some();
		// Recipient proof requires online validation even if it shares the worker binding.
		let within_t = matches!(boundary, Boundary::Refresh(id)
            if checks.saved.keys().chain(checks.legacy.keys()).all(|other| *other == id));
		crate::database::provider_io::require_no_transaction("credential preflight");
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				checks
					.check(outside, authority.as_ref(), runs, within_t)
					.await;
				Some(Arc::new(checks))
			})
		})
		.await
		.map_err(|error| Error::Unavailable(error.to_string()))
	}

	async fn check(
		&mut self,
		outside: &mut OutsideTx,
		authority: &dyn Authority,
		runs: bool,
		within_t: bool,
	) {
		for &(id, _, _) in self.mappings.values() {
			if let std::collections::btree_map::Entry::Vacant(entry) = self.sources.entry(id) {
				// A refreshed worker can delegate. Its fresh admission binding must
				// remain separate from the saved epochs validated below.
				if !runs {
					let validated = outside
						.exclusive(async || authority.validate_origin(id).await)
						.await;
					entry.insert(validated.map(|()| None).map_err(Denial::from));
					continue;
				}
				let result = outside
					.exclusive(async || authority.origin_binding(id).await)
					.await;
				entry.insert(result.map_err(Denial::from).and_then(|origin| {
					if origin.identity_id == id {
						Ok(Some(origin))
					} else {
						Err(Denial::Refused(ForbiddenReason::WrongScope))
					}
				}));
			}
		}
		if runs {
			// Legacy grants can predate the separate origin row. A missing epoch
			// must be checked as missing, even if the Account is active today.
			let legacy = self.legacy.values().map(|&(_, id)| (id, None, None, None));
			for bound in self.saved.values().map(|&(_, bound)| bound).chain(legacy) {
				if let std::collections::btree_map::Entry::Vacant(entry) = self.answers.entry(bound)
				{
					let origin = DurableOrigin {
						identity_id: bound.0,
						account_id: bound.1,
						suspension_epoch: bound.2,
						source_disable_epoch: bound.3,
					};
					let result = outside
						.exclusive(async || {
							if within_t {
								authority.validate_bound_origin_within_t(&origin).await
							} else {
								authority.validate_bound_origin(&origin).await
							}
						})
						.await;
					entry.insert(result.map_err(Denial::from));
				}
			}
		}
	}

	pub(crate) fn require_source(&self, id: Uuid) -> Result<()> {
		self.sources
			.get(&id)
			.ok_or_else(changed)?
			.clone()
			.map(drop)
			.map_err(Into::into)
	}
	pub(crate) fn require_mapping(&self, id: Uuid, mapping: Uuid, revision: i64) -> Result<()> {
		if self
			.mappings
			.get(&mapping)
			.is_none_or(|&(source, _, rev)| source != id || rev != revision)
		{
			return Err(changed());
		}
		self.require_source(id)
	}
	pub(crate) fn source(&self, id: Uuid, mapping: Uuid, revision: i64) -> Result<DurableOrigin> {
		self.require_mapping(id, mapping, revision)?;
		self.sources
			.get(&id)
			.ok_or_else(changed)?
			.clone()
			.map_err(Error::from)?
			.ok_or_else(changed)
	}
	pub(crate) fn has_origin(&self, run: Uuid) -> bool {
		self.saved.contains_key(&run) || self.legacy.contains_key(&run)
	}
	pub(crate) fn was_mapped(&self, credential: Uuid) -> bool {
		self.mappings.values().any(|&(_, id, _)| id == credential)
	}
	pub(crate) fn unchanged(&self, row: &DashboardExecutionOrigin, saved: bool) -> Result<()> {
		let bound = key(&row.bound()?);
		let expected = self.saved.get(&row.run_id());
		if (saved && expected != Some(&(row.mapping_id(), bound)))
			|| (!saved
				&& (expected.is_some()
					|| self.legacy.get(&row.run_id())
						!= Some(&(row.mapping_id(), row.identity_id()))
					|| self
						.mappings
						.get(&row.mapping_id())
						.is_none_or(|m| m.0 != row.identity_id())))
		{
			return Err(changed());
		}
		Ok(())
	}
	pub(crate) fn current(&self, row: &DashboardExecutionOrigin, saved: bool) -> Result<()> {
		self.unchanged(row, saved)?;
		(*self.answers.get(&key(&row.bound()?)).ok_or_else(changed)?).map_err(Into::into)
	}
}
