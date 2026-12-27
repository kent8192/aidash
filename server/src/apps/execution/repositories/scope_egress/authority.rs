//! Random Run, Agent Browser and preparation credentials are checked against durable digests.
use aidash_application::egress::{ExternalAdmission, ScopeAuthority, ScopeSettings};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::egress::{AllowedHosts, AnomalyRule, DailyBudget, ScopeId};
use aidash_domain::scratch::{HostAllowlist, ScratchState};
use async_trait::async_trait;
use uuid::Uuid;

use crate::apps::execution::repositories::tools::script::{
	INLINE_SCRIPT, SCRIPT_COMMAND, active_command,
};
use crate::apps::execution::repositories::{
	egress::ServiceSecrets, egress_credentials as credentials,
};
use crate::apps::identity::repositories::{node_deletions, tenant_deletions};
use crate::apps::workspaces::repositories::scratch;
use crate::config::ScratchOperatorPolicy;
use crate::store::Store;

/// A cached credential unused this long is forgotten; the next call issues a new one (#1822).
const CREDENTIAL_IDLE: std::time::Duration = std::time::Duration::from_secs(3600);

type CredentialKey = (&'static str, String, Uuid, Uuid);

/// The Run and Agent Browser credentials this process issued, reused while the
/// Run keeps using them (#1822).
///
/// A resend after a lost reply then carries the credential of the first send,
/// and a Run's Pod calls stop adding a credential row each. Only digests are
/// stored; the secret lives here and in the Pod's processes. Another server
/// process issues its own.
#[derive(Default)]
pub struct RunCredentials {
	issued:
		std::sync::Mutex<std::collections::HashMap<CredentialKey, (String, std::time::Instant)>>,
}
impl RunCredentials {
	fn cached(&self, key: &CredentialKey, now: std::time::Instant) -> Option<String> {
		let mut issued = self
			.issued
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		issued.retain(|_, (_, used)| now.duration_since(*used) < CREDENTIAL_IDLE);
		let (credential, used) = issued.get_mut(key)?;
		*used = now;
		Some(credential.clone())
	}

	/// Two calls can issue at once; both then use the one kept first.
	fn keep(&self, key: CredentialKey, credential: String, now: std::time::Instant) -> String {
		self.issued
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.entry(key)
			.or_insert((credential, now))
			.0
			.clone()
	}
}

/// Whether the credential's own hosts replace the Scratch Space's: the Agent
/// Browser's wider choice (ADR 0163), or none for a Script tool (#1657).
pub(crate) fn decides_hosts(credential: &str) -> bool {
	credential
		.split_once('.')
		.is_some_and(|(kind, _)| kind == credentials::BROWSER || kind == SCRIPT_COMMAND)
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
		outside: &mut aidash_application::OutsideTx,
		kind: &'static str,
		tenant: &str,
		space: Uuid,
		owner: Uuid,
	) -> crate::Result<String> {
		let scope = TenancyScope::tenant(tenant)?;
		// A tool asks for its credential while its `Access` holds a connection of
		// the work pool. The credential commits by itself, before it can be
		// cached, on the control pool, whose capacity work cannot take (ADR 0152,
		// ADR 0234).
		self.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				credentials::Owner {
					kind,
					tenant,
					space: Some(space),
					run: (kind != credentials::PREPARATION).then_some(owner),
					id: owner,
					invocation: None,
					subject: None,
					key_owner: None,
					expires: None,
				}
				.issue(tx)
				.await
			})
			.await
	}
	/// The Run's credential this process holds, or a new one (#1822).
	async fn reuse(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &'static str,
		tenant: &str,
		space: Uuid,
		run: Uuid,
	) -> crate::Result<String> {
		let key = (kind, tenant.to_owned(), space, run);
		let cache = &self.store.run_credentials;
		if let Some(credential) = cache.cached(&key, std::time::Instant::now()) {
			return Ok(credential);
		}
		let credential = self.issue(outside, kind, tenant, space, run).await?;
		Ok(cache.keep(key, credential, std::time::Instant::now()))
	}
	pub async fn credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
		run: Uuid,
	) -> crate::Result<String> {
		self.reuse(outside, credentials::RUN, tenant, space, run)
			.await
	}
	pub async fn browser_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
		run: Uuid,
	) -> crate::Result<String> {
		self.reuse(outside, credentials::BROWSER, tenant, space, run)
			.await
	}
	/// The credential of a Duty's inline Router or Watcher script. The App API
	/// answers it with Records only; hosts and services stay the Run's (#1657).
	pub async fn inline_script_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
		run: Uuid,
	) -> crate::Result<String> {
		self.reuse(outside, INLINE_SCRIPT, tenant, space, run).await
	}
	pub async fn preparation_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
		operation: Uuid,
	) -> crate::Result<String> {
		self.issue(outside, credentials::PREPARATION, tenant, space, operation)
			.await
	}

	async fn settings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
	) -> aidash_application::Result<Option<ScopeSettings>> {
		let (found, deleted) = super::scoped_timed(outside, &self.store.pool, tenant, async |tx| {
			let found = scratch::read(&mut **tx, tenant, space).await?;
			// Deleting a Tenant or a Node closes admission at once, although the
			// Scratch Space stays Active until its data is purged.
			let deleted = match &found {
				Some(found) => {
					tenant_deletions::is_deleted(&mut **tx, tenant).await?
						|| !node_deletions::current_of(
							&mut **tx,
							tenant,
							vec![found.node.to_string()],
						)
						.await?
						.is_empty()
				}
				None => false,
			};
			Ok((found, deleted))
		})
		.await
		.map_err(aidash_application::Error::from)?;
		let Some(found) = found else {
			return Ok(None);
		};
		if found.state != ScratchState::Active || deleted {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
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
			services: None,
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
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let record = credentials::lookup(outside, &self.store, credential).await?;
				let space = record
					.space_id()
					.ok_or(aidash_application::Error::Unauthorized)?;
				let tenant = record.tenant;
				let run = record.owner_id;
				let invocation = record.invocation_id;
				let kind = record.kind;
				let preparation = kind == credentials::PREPARATION;
				let mut home_ceiling = None;
				let mut services = None;
				if !preparation {
					use crate::apps::execution::capabilities::models::egress::RunRevocation;
					use reinhardt::db::orm::Model;
					let scope = TenancyScope::tenant(&tenant)?;
					let (revoked_empty, ceiling, command) = self
						.store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							let revoked = RunRevocation::objects()
								.filter(RunRevocation::field_tenant().eq(tenant.clone()))
								.filter(RunRevocation::field_run_id().eq(run))
								.all_with_executor(&mut **tx)
								.await
								.map_err(reinhardt::core::exception::Error::from)
								.map_err(crate::Error::from)?;
							// A Run another Home started reaches only the hosts that Home's Request names as
							// well (ADR 0139, decision 21). A preparation credential belongs to no Run, so
							// it is not narrowed: it prepares the Space before any Run's command.
							let ceiling =
								crate::apps::execution::repositories::operations::remote_tools::home_hosts(
									&mut **tx,
									self.store.deployment.as_str(),
									run,
								)
								.await;
							let command = if kind == SCRIPT_COMMAND {
								Some(active_command(&mut **tx, &tenant, run, invocation).await)
							} else {
								None
							};
							Ok((revoked.is_empty(), ceiling, command))
						})
						.await?;
					if !revoked_empty {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::AuthorityChanged,
						));
					}
					// A Script tool reaches only the External services it declares.
					if let Some(command) = command {
						services = Some(
							command
								.map_err(aidash_application::Error::from)?
								.external_services(),
						);
					}
					home_ceiling = ceiling.map_err(aidash_application::Error::from)?;
				}
				let mut settings = self
					.settings(outside, &tenant, space)
					.await?
					.ok_or(aidash_application::Error::Unauthorized)?;
				settings.run_id = if preparation { None } else { Some(run) };
				settings.allowed_hosts.home_ceiling = home_ceiling;
				settings.services = services;
				if kind == SCRIPT_COMMAND {
					// No Declared Effect names a host, so a Script tool opens none.
					settings.allowed_hosts.allow_all = false;
					settings.allowed_hosts.hosts = vec![];
				}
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
			},
		))
		.await
	}

	async fn current(&self, scope: &ScopeId) -> aidash_application::Result<ScopeSettings> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.settings(outside, &scope.tenant, scope.scratch_space)
					.await?
					.filter(|settings| &settings.id == scope)
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					))
			},
		))
		.await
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

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::{Duration, Instant};

	#[test]
	fn a_run_credential_is_reused_until_it_idles_for_an_hour() {
		let cache = RunCredentials::default();
		let key = || {
			(
				credentials::RUN,
				"acme".to_owned(),
				Uuid::nil(),
				Uuid::max(),
			)
		};
		let start = Instant::now();
		assert_eq!(cache.cached(&key(), start), None);
		assert_eq!(cache.keep(key(), "first".into(), start), "first");
		// A call that issued at the same time uses the one kept first.
		assert_eq!(cache.keep(key(), "second".into(), start), "first");
		// Each use restarts the hour.
		let used = start + Duration::from_secs(50 * 60);
		assert_eq!(cache.cached(&key(), used).as_deref(), Some("first"));
		assert_eq!(
			cache
				.cached(&key(), used + Duration::from_secs(59 * 60))
				.as_deref(),
			Some("first")
		);
		let idle = used + Duration::from_secs(59 * 60) + CREDENTIAL_IDLE;
		assert_eq!(cache.cached(&key(), idle), None);
		// A browser credential of the same Run is a different credential.
		let browser = (
			credentials::BROWSER,
			"acme".to_owned(),
			Uuid::nil(),
			Uuid::max(),
		);
		assert_eq!(cache.cached(&browser, start), None);
	}
}
