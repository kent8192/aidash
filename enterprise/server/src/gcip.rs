// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! GCIP sign-in of Cloud and Dedicated: GCIP Tenants, the Shared Pool, Tenant
//! Bindings, Sign-in Domains and MFA Requirements (ADR 0032). Community sees
//! only the issuers it admits and the Tenant each one is restricted to.
pub mod admission;
pub mod settings;
mod views;

pub use settings::{AuthHelper, GcipConfig, ManagedGcipSource, PoolStatus};

use aidash_application::ports::authorization::dashboard::{AccountStatus, Issuers};
use aidash_domain::ForbiddenReason;
use aidash_gcp::gcip::{Services, issuer, tenant};
use aidash_server::authorization::sign_in::{self, LoginDiscovery, LoginQuery, SignInProvider};
use aidash_server::config::SessionConfig;
use aidash_server::federation::Federation;
use aidash_server::{Error, Result};
use async_trait::async_trait;
use http::HeaderMap;
use reinhardt::Response;
use serde::Serialize;
use std::{collections::BTreeMap, sync::Arc};

/// The Shared Pool, whose External Identities follow the Tenancy Rules, and
/// the GCIP Tenants with a Tenant Binding, whose External Identities may be
/// mapped only into their bound Tenant. Any other GCIP Tenant admits nobody.
pub struct Pools {
	project: String,
	shared: Option<String>,
	bindings: BTreeMap<String, String>,
}

impl Issuers for Pools {
	fn admitted(&self) -> Vec<String> {
		self.shared
			.iter()
			.chain(self.bindings.keys())
			.map(|pool| issuer(&self.project, pool))
			.collect()
	}
	fn admits(&self, issuer: &str) -> bool {
		tenant(&self.project, issuer).is_some_and(|pool| {
			self.shared.as_deref() == Some(pool) || self.bindings.contains_key(pool)
		})
	}
	fn restriction(&self, issuer: &str) -> Option<String> {
		self.bindings.get(tenant(&self.project, issuer)?).cloned()
	}
	fn restricted_issuer(&self, tenant: &str) -> Option<String> {
		self.bindings
			.iter()
			.find_map(|(pool, bound)| (bound == tenant).then(|| issuer(&self.project, pool)))
	}
	fn retires_refused(&self) -> bool {
		true
	}
}

/// Browser sign-in through GCIP.
pub struct Gcip {
	config: GcipConfig,
	services: Services,
}

#[derive(Serialize)]
struct ClientConfig<'a> {
	project_id: &'a str,
	api_key: &'a str,
	auth_domain: String,
	tenant_id: &'a str,
	providers: Vec<String>,
	password_sign_up: bool,
	/// A hint for the sign-in page; GCIP enforces the MFA Requirement.
	mfa_mandatory: bool,
}

impl Gcip {
	pub fn new(config: &GcipConfig, services: Services) -> Result<Self> {
		Ok(Self {
			config: config.normalized()?,
			services,
		})
	}

	/// `[dashboard.gcip]`, with Google's token keys and account status API.
	pub fn from_settings(value: &serde_json::Value) -> Result<Self> {
		let config: GcipConfig = serde_json::from_value(value.clone())
			.map_err(|error| Error::Invalid(format!("invalid dashboard.gcip: {error}")))?;
		let client = reqwest::Client::builder()
			.timeout(std::time::Duration::from_secs(120))
			.connect_timeout(std::time::Duration::from_secs(10))
			.redirect(reqwest::redirect::Policy::none())
			.build()?;
		let services = Services::new(config.project_id.clone(), client);
		Self::new(&config, services)
	}

	fn callback(&self) -> String {
		format!("{}/auth/gcip/exchange", self.config.public_origin)
	}

	/// The sign-in methods a GCIP Tenant offers.
	fn providers(&self, tenant: &str) -> Vec<String> {
		self.config
			.providers
			.get(tenant)
			.cloned()
			.unwrap_or_else(|| vec!["google.com".into(), "password".into()])
	}

	async fn begin(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: &HeaderMap,
		destination: &str,
		tenant: &str,
	) -> Result<Response> {
		sign_in::begin(
			outside,
			f,
			headers,
			destination,
			issuer(&self.config.project_id, tenant),
			self.callback(),
		)
		.await
	}

	/// The GCIP Tenant of the pending sign-in `state` names.
	async fn pending(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: &HeaderMap,
		state: &str,
	) -> Result<(sign_in::Pending, String)> {
		let pending = sign_in::pending(outside, f, headers, state, &self.callback()).await?;
		let tenant = tenant(&self.config.project_id, &pending.issuer)
			.ok_or(Error::Unauthorized)?
			.to_owned();
		Ok((pending, tenant))
	}

	/// The single response for every unknown sign-in input. It never depends on
	/// which Tenants or Sign-in Domains exist, and it creates no transaction.
	fn not_found(destination: &str) -> Result<Response> {
		sign_in::sign_in_page(&[("error", "not_found"), ("return_to", destination)])
	}
}

#[async_trait]
impl SignInProvider for Gcip {
	fn kind(&self) -> &'static str {
		"gcip"
	}

	fn session(&self) -> SessionConfig<'_> {
		SessionConfig {
			public_origin: &self.config.public_origin,
			session_absolute_seconds: self.config.session_absolute_seconds,
			session_idle_seconds: self.config.session_idle_seconds,
		}
	}

	fn issuers(&self) -> Arc<dyn Issuers> {
		Arc::new(Pools {
			project: self.config.project_id.clone(),
			shared: self.config.shared_pool.clone(),
			bindings: self.config.tenant_bindings.clone(),
		})
	}

	fn status(&self) -> Arc<dyn AccountStatus> {
		self.services.status.clone()
	}

	/// `GET /auth/login` shows the sign-in page. With a valid browser session it
	/// signs the same External Identity in again through its own GCIP Tenant,
	/// which is how second-factor enrollment starts.
	async fn login(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: HeaderMap,
		query: LoginQuery,
	) -> Result<Response> {
		let destination = sign_in::return_path(query.return_to.as_deref())?;
		let pool = sign_in::session_issuer(outside, f, &headers)
			.await
			.and_then(|issuer| tenant(&self.config.project_id, &issuer).map(str::to_owned));
		match pool {
			Some(pool) => self.begin(outside, f, &headers, destination, &pool).await,
			None => sign_in::sign_in_page(&[("return_to", destination)]),
		}
	}

	/// `POST /auth/login` routes a verified Sign-in Domain to its bound GCIP
	/// Tenant and every other address to the Shared Pool. Without a Shared
	/// Pool, unmapped domains and malformed addresses get one response, and
	/// nothing about the address is retained.
	async fn discover(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: HeaderMap,
		input: LoginDiscovery,
	) -> Result<Response> {
		sign_in::require_origin(&headers, &self.config.public_origin)?;
		let destination = sign_in::return_path(input.return_to.as_deref())?;
		match settings::routed_gcip_tenant(&self.config.sign_in_domains, &input.email)
			.or(self.config.shared_pool.as_deref())
		{
			Some(pool) => self.begin(outside, f, &headers, destination, pool).await,
			None => Self::not_found(destination),
		}
	}

	async fn transaction(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: HeaderMap,
		state: String,
	) -> Result<Response> {
		let (_, tenant) = self.pending(outside, f, &headers, &state).await?;
		if self.config.status(&tenant).is_none() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		let client = ClientConfig {
			project_id: &self.config.project_id,
			api_key: &self.config.web_api_key,
			auth_domain: self.config.auth_domain(),
			tenant_id: &tenant,
			providers: self.providers(&tenant),
			password_sign_up: self.config.password_sign_up.contains(&tenant),
			mfa_mandatory: self.config.mfa_mandatory.contains(&tenant),
		};
		let mut response = Response::ok().with_json(&client)?;
		sign_in::no_store(&mut response);
		Ok(response)
	}

	/// Disable every identity whose GCIP Tenant changed between shared and
	/// bound since it was admitted.
	async fn reconcile(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
	) -> Result<()> {
		admission::reconcile(outside, f, None, |pool| self.config.status(pool)).await?;
		Ok(())
	}

	async fn exchange(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		headers: HeaderMap,
		state: String,
		id_token: String,
	) -> Result<Response> {
		sign_in::require_origin(&headers, &self.config.public_origin)?;
		let (pending, tenant) = self.pending(outside, f, &headers, &state).await?;
		if self.services.verifier.project != self.config.project_id {
			return Err(Error::Unauthorized);
		}
		let (signed_in, method) = self
			.services
			.verifier
			.verify(&id_token, &tenant, pending.started_at)
			.await?;
		// Verify the token before the shared authority checks the GCIP Tenant
		// and durably disables an existing identity it no longer admits. The
		// sign-in method is checked only for a GCIP Tenant that admits anyone;
		// the authority refuses any other.
		let status = self.config.status(&tenant);
		if let Some(status) = &status {
			if !self.providers(&tenant).contains(&method) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
			}
			// An identity first admitted under another status is disabled
			// before the authority could apply this one's Tenancy Rules.
			if let Some(existing) = sign_in::existing_identity(outside, f, &signed_in).await?
				&& admission::reconcile(outside, f, Some(existing), |pool| self.config.status(pool))
					.await?
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended));
			}
			let identity = sign_in::admit(outside, f, &signed_in).await?;
			admission::record(outside, f, identity.id, &tenant, status.tenant()).await?;
			return sign_in::start_session(
				outside,
				f,
				&headers,
				&state,
				&identity,
				signed_in.auth_time,
			)
			.await;
		}
		sign_in::admit(outside, f, &signed_in).await?;
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	}
}

/// The routes of the GCIP sign-in page.
pub fn routes() -> reinhardt::UnifiedRouter {
	views::routes()
}
