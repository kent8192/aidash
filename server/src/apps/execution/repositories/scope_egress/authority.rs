//! Random Run, Agent Browser and preparation credentials are checked against durable digests.
use aidash_application::egress::{ExternalAdmission, ScopeAuthority, ScopeSettings};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::egress::{AllowedHosts, AnomalyRule, DailyBudget, ScopeId};
use aidash_domain::scratch::{HostAllowlist, ScratchState};
use async_trait::async_trait;
use uuid::Uuid;

use crate::apps::execution::repositories::{
	egress::ServiceSecrets, egress_credentials as credentials,
};
use crate::apps::identity::repositories::{node_deletions, tenant_deletions};
use crate::apps::workspaces::repositories::scratch;
use crate::config::ScratchOperatorPolicy;
use crate::store::Store;

pub(crate) fn is_browser_credential(credential: &str) -> bool {
	credential
		.split_once('.')
		.is_some_and(|(kind, _)| kind == credentials::BROWSER)
}

/// Applies a Scratch Space's current settings under the operator's and Tenant's
/// current limits.
pub struct ScratchAuthority {
	store: Store,
	policy: ScratchOperatorPolicy,
	services: ServiceSecrets,
}
impl ScratchAuthority {
	pub fn new(store: Store, policy: ScratchOperatorPolicy) -> Self {
		Self {
			services: ServiceSecrets::new(store.clone()),
			store,
			policy,
		}
	}

	async fn issue(
		&self,
		kind: &'static str,
		tenant: &str,
		space: Uuid,
		owner: Uuid,
	) -> crate::Result<String> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		let credential = credentials::Owner {
			kind,
			tenant,
			space: Some(space),
			run: (kind != credentials::PREPARATION).then_some(owner),
			id: owner,
			subject: None,
			expires: None,
		}
		.issue(&mut tx)
		.await?;
		tx.commit().await?;
		Ok(credential)
	}
	pub async fn credential(&self, tenant: &str, space: Uuid, run: Uuid) -> crate::Result<String> {
		self.issue(credentials::RUN, tenant, space, run).await
	}
	pub async fn browser_credential(
		&self,
		tenant: &str,
		space: Uuid,
		run: Uuid,
	) -> crate::Result<String> {
		self.issue(credentials::BROWSER, tenant, space, run).await
	}
	pub async fn preparation_credential(
		&self,
		tenant: &str,
		space: Uuid,
		operation: Uuid,
	) -> crate::Result<String> {
		self.issue(credentials::PREPARATION, tenant, space, operation)
			.await
	}

	async fn settings(
		&self,
		tenant: &str,
		space: Uuid,
	) -> aidash_application::Result<Option<ScopeSettings>> {
		let found: crate::Result<_> = async {
			let mut tx = super::begin_timed(&self.store.pool, tenant).await?;
			let found = scratch::read(&mut *tx, tenant, space).await?;
			// Deleting a Tenant or a Node closes admission at once, although the
			// Scratch Space stays Active until its data is purged.
			let deleted = match &found {
				Some(found) => {
					tenant_deletions::is_deleted(&mut *tx, tenant).await?
						|| !node_deletions::current_of(
							&mut *tx,
							tenant,
							vec![found.node.to_string()],
						)
						.await?
						.is_empty()
				}
				None => false,
			};
			tx.commit().await?;
			Ok((found, deleted))
		}
		.await;
		let (found, deleted) = found.map_err(aidash_application::Error::from)?;
		let Some(found) = found else {
			return Ok(None);
		};
		if found.state != ScratchState::Active || deleted {
			return Err(aidash_application::Error::Forbidden);
		}
		let (ceilings, tenant_hosts) = scratch::effective_policy(&self.policy, tenant);
		let settings = found.settings.effective_for(&ceilings, &tenant_hosts);
		let allowed_hosts = match settings.allowed_hosts {
			HostAllowlist::All => AllowedHosts {
				hosts: Vec::new(),
				allow_all: true,
				home_ceiling: None,
			},
			HostAllowlist::Hosts(hosts) => AllowedHosts {
				hosts: hosts.into_iter().collect(),
				allow_all: false,
				home_ceiling: None,
			},
		};
		Ok(Some(ScopeSettings {
			run_id: None,
			id: ScopeId {
				tenant: tenant.to_owned(),
				node: found.node.to_string(),
				scratch_space: space,
			},
			allowed_hosts,
			budget: DailyBudget {
				sent_bytes: settings.daily_sent_bytes.unwrap_or(u64::MAX),
				received_bytes: settings.daily_received_bytes.unwrap_or(u64::MAX),
			},
			anomaly: AnomalyRule::default(),
			operator_allows_all: ceilings.allows_all_hosts(&tenant_hosts),
			tunnel_limits: Default::default(),
		}))
	}
}

#[async_trait]
impl ScopeAuthority for ScratchAuthority {
	async fn authenticate(&self, credential: &str) -> aidash_application::Result<ScopeSettings> {
		let record = credentials::lookup(&self.store, credential).await?;
		let space = record
			.space_id()
			.ok_or(aidash_application::Error::Unauthorized)?;
		let tenant = record.tenant;
		let run = record.owner_id;
		let kind = record.kind;
		let preparation = kind == credentials::PREPARATION;
		let mut home_ceiling = None;
		if !preparation {
			use crate::apps::execution::capabilities::models::egress::RunRevocation;
			use reinhardt::db::orm::Model;
			let mut tx = self
				.store
				.pool
				.begin(&TenancyScope::tenant(&tenant)?)
				.await?;
			let revoked = RunRevocation::objects()
				.filter(RunRevocation::field_tenant().eq(tenant.clone()))
				.filter(RunRevocation::field_run_id().eq(run))
				.all_with_executor(&mut *tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
			// A Run another Home started reaches only the hosts that Home's Request names as
			// well (ADR 0139, decision 21). A preparation credential belongs to no Run, so
			// it is not narrowed: it prepares the Space before any Run's command.
			let ceiling =
				crate::apps::execution::repositories::operations::remote_tools::home_hosts(
					&mut *tx,
					self.store.deployment.as_str(),
					run,
				)
				.await;
			tx.commit().await?;
			if !revoked.is_empty() {
				return Err(aidash_application::Error::Forbidden);
			}
			home_ceiling = ceiling.map_err(aidash_application::Error::from)?;
		}
		let mut settings = self
			.settings(&tenant, space)
			.await?
			.ok_or(aidash_application::Error::Unauthorized)?;
		settings.run_id = if preparation { None } else { Some(run) };
		settings.allowed_hosts.home_ceiling = home_ceiling;
		if kind == credentials::BROWSER {
			// Any host the Agent Browser asks for, held to the Deployment's
			// off-switch and the Tenant's explicit host list through
			// `operator_allows_all` (ADR 0154, ADR 0163), the Home ceiling and
			// every check above.
			settings.allowed_hosts.allow_all = true;
			if !settings.operator_allows_all
				&& let (_, HostAllowlist::Hosts(tenant_hosts)) =
					scratch::effective_policy(&self.policy, &tenant)
			{
				// An explicit Tenant list is the most the browser may reach.
				settings.allowed_hosts.hosts = tenant_hosts.into_iter().collect();
			}
			// Deployment off, Tenant free to choose: the Space's own list stays.
		}
		Ok(settings)
	}

	async fn current(&self, scope: &ScopeId) -> aidash_application::Result<ScopeSettings> {
		self.settings(&scope.tenant, scope.scratch_space)
			.await?
			.filter(|settings| &settings.id == scope)
			.ok_or(aidash_application::Error::Forbidden)
	}

	/// External services made available to the Scratch Space, with their Tenant
	/// Secrets attached (#738).
	async fn admit_external(
		&self,
		scope: &ScopeSettings,
		service: &str,
		method: &str,
		path: &str,
		query_digest: &str,
	) -> aidash_application::Result<ExternalAdmission> {
		self.services
			.admit(scope, service, method, path, query_digest)
			.await
			.map_err(super::application_error)
	}
}
