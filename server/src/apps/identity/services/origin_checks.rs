//! Operation-local answers for authorities discovered by a borrowed access.
//! Never look up an authority remotely from a transaction, even on a miss.
use crate::apps::identity::models::{DashboardExecutionOrigin, DashboardMapping};
use crate::{Error, Result, database::native::Pool};
use aidash_application::{OutsideTx, ports::accounts::Authority, tenancy::TenancyScope};
use aidash_domain::{ForbiddenReason, accounts::DurableOrigin};
use reinhardt::db::orm::Model;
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

impl OriginChecks {
	pub(crate) async fn for_worker(
		pool: &Pool,
		scope: &TenancyScope,
		subject: &str,
		run: Uuid,
	) -> Result<Option<Arc<Self>>> {
		Self::load(pool, scope, true, Some((subject, run))).await
	}

	pub(crate) async fn prepare(pool: &Pool, scope: &TenancyScope) -> Result<Option<Arc<Self>>> {
		Self::load(pool, scope, true, None).await
	}

	pub(crate) async fn credentials(
		pool: &Pool,
		scope: &TenancyScope,
	) -> Result<Option<Arc<Self>>> {
		Self::load(pool, scope, false, None).await
	}

	async fn load(
		pool: &Pool,
		scope: &TenancyScope,
		runs: bool,
		worker: Option<(&str, Uuid)>,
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
			.atomic(scope, async |db| {
				let mut checks = Self::default();
				let mut mappings = DashboardMapping::objects()
					.filter(DashboardMapping::field_tenant().eq(tenant))
					.filter(DashboardMapping::field_enabled().eq(true));
				if let Some((subject, _)) = worker {
					mappings = mappings.filter(DashboardMapping::field_subject().eq(subject));
				}
				for row in mappings.all_with_db(db).await? {
					checks.mappings.insert(
						row.id,
						(row.identity_id(), row.credential_id(), row.revision),
					);
				}
				if runs {
					for (run, mapping, source) in
						DashboardExecutionOrigin::legacy_bindings(db, tenant, worker.map(|w| w.1))
							.await?
					{
						checks.legacy.insert(run, (mapping, source));
					}
					let mut origins = DashboardExecutionOrigin::objects()
						.filter(DashboardExecutionOrigin::field_tenant().eq(tenant));
					if let Some((_, run)) = worker {
						origins = origins.filter(DashboardExecutionOrigin::field_run_id().eq(run));
					}
					for row in origins.all_with_db(db).await? {
						if let Ok(bound) = row.bound() {
							checks
								.saved
								.insert(row.run_id(), (row.mapping_id(), key(&bound)));
						}
					}
				}
				Ok(checks)
			})
			.await?;
		if checks.mappings.is_empty() && checks.saved.is_empty() && checks.legacy.is_empty() {
			return Ok(Some(Arc::new(checks)));
		}
		let within_t = worker.is_some();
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
				if !runs || within_t {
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
