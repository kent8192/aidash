// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! A GCIP pool is part of the issuer. Workspace access comes only from membership.
mod sessions;
pub mod settings;
mod views;

pub use settings::{AuthHelper, GcipConfig};

use aidash_application::{
	OutsideTx,
	sign_in::{Pending, Service, Verified, Verifier},
};
use aidash_domain::{ForbiddenReason, identity::dashboard::session_revoked};
use aidash_gcp::gcip::{Services, pool};
use aidash_server::{Error, Result, Store};
use async_trait::async_trait;
use chrono::Duration;
use secrecy::{ExposeSecret, SecretString};
use std::env;
use url::Url;

pub struct Gcip {
	config: GcipConfig,
	callback: Url,
	services: Services,
}

impl Gcip {
	pub(crate) fn public_origin(&self) -> &str {
		&self.config.public_origin
	}

	pub fn new(config: &GcipConfig, services: Services) -> Result<Self> {
		let config = config.normalized()?;
		if services.verifier.project != config.project_id {
			return Err(Error::Invalid("GCIP project mismatch".into()));
		}
		let callback = Url::parse(&format!("{}/auth/gcip/exchange", config.public_origin))
			.map_err(|_| Error::Invalid("invalid GCIP callback URL".into()))?;
		Ok(Self {
			config,
			callback,
			services,
		})
	}

	pub fn from_env() -> Result<Option<Self>> {
		let Some(path) = env::var_os("AIDASH_GCIP_SETTINGS") else {
			return Ok(None);
		};
		if env::var_os("AIDASH_OIDC_CLIENT_ID").is_some()
			|| env::var_os("AIDASH_OIDC_ISSUER").is_some()
			|| env::var("REINHARDT_ENV").as_deref() == Ok("managed-common-auth")
		{
			return Err(Error::Invalid(
				"GCIP cannot be combined with another sign-in provider".into(),
			));
		}
		let config = settings::load(std::path::Path::new(&path))?;
		let client = reqwest::Client::builder()
			.timeout(std::time::Duration::from_secs(120))
			.connect_timeout(std::time::Duration::from_secs(10))
			.redirect(reqwest::redirect::Policy::none())
			.build()?;
		let services = Services::new(config.project_id.clone(), client);
		Self::new(&config, services).map(Some)
	}

	fn pool<'a>(&self, issuer: &'a str) -> Option<&'a str> {
		pool(&self.config.project_id, issuer).filter(|id| self.config.admits(id))
	}

	fn providers(&self, pool: &str) -> Vec<String> {
		self.config
			.providers
			.get(pool)
			.cloned()
			.unwrap_or_else(|| vec!["google.com".into(), "password".into()])
	}
}

struct Login<'a> {
	gcip: &'a Gcip,
	store: &'a Store,
}

impl Login<'_> {
	fn service<'a>(&'a self, issuer: &'a str) -> Service<'a> {
		Service {
			repository: self.store,
			directory: self.store,
			verifier: self,
			issuer,
			callback_uri: &self.gcip.callback,
			session_lifetime: Duration::seconds(self.gcip.config.session_absolute_seconds),
		}
	}
}

impl Gcip {
	async fn verify_exchange(
		&self,
		outside: &mut OutsideTx,
		pending: &Pending,
		proof: &SecretString,
		store: Option<&Store>,
	) -> aidash_application::Result<Verified> {
		use aidash_application::Error;
		if pending.callback_uri != self.callback {
			return Err(Error::Unauthorized);
		}
		let pool = self.pool(&pending.issuer).ok_or(Error::Unauthorized)?;
		let (sign_in, method) = outside
			.exclusive(async || {
				self.services
					.verifier
					.verify(proof.expose_secret(), pool, pending.created_at)
					.await
			})
			.await?;
		if !self.providers(pool).contains(&method) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
		}
		let status = self
			.status(outside, store, &sign_in.issuer, &sign_in.subject)
			.await?
			.ok_or(Error::IdentityStatusUnavailable)?;
		if status.disabled {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended));
		}
		if session_revoked(sign_in.auth_time, status.valid_since) {
			return Err(Error::Unauthorized);
		}
		Ok(Verified {
			sign_in,
			provider_session: None,
		})
	}
}

#[async_trait]
impl Verifier for Gcip {
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		pending: &Pending,
		proof: &SecretString,
	) -> aidash_application::Result<Verified> {
		self.verify_exchange(outside, pending, proof, None).await
	}

	fn reports_status(&self, issuer: &str) -> bool {
		self.pool(issuer).is_some()
	}
}

// The direct browser flow also persists any upstream revocation discovered at login.
#[async_trait]
impl Verifier for Login<'_> {
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		pending: &Pending,
		proof: &SecretString,
	) -> aidash_application::Result<Verified> {
		self.gcip
			.verify_exchange(outside, pending, proof, Some(self.store))
			.await
	}

	fn reports_status(&self, issuer: &str) -> bool {
		self.gcip.reports_status(issuer)
	}
}
