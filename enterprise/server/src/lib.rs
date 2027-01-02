// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Cloud and Dedicated distributions use the Workspace server's entry point.
#![recursion_limit = "512"]

use aidash_application::{OutsideTx, sign_in::Verifier};
use aidash_domain::offering::Offering;
use aidash_gcp::capability::{KmsTokenSigner, MetadataTokenSource, caller::RUN_ACTIVE};
use aidash_server::{
	Error, Result, Store,
	bootstrap::{Build, Extension},
	database::classification::Table,
	http::{Actor, Reply, Request},
};
use std::{
	env,
	path::PathBuf,
	sync::{Arc, OnceLock},
};

pub mod billing;
pub mod classification;
pub mod gcip;
pub mod provider_credentials;

pub static BUILD: Build = Build {
	migrations: &["../enterprise/server/migrations"],
	extension: &Adapters,
};

pub struct Adapters;
static OFFERING: OnceLock<Offering> = OnceLock::new();
static GCIP: OnceLock<Option<Arc<gcip::Gcip>>> = OnceLock::new();

fn provider() -> Result<Option<&'static Arc<gcip::Gcip>>> {
	if let Some(provider) = GCIP.get() {
		return Ok(provider.as_ref());
	}
	let loaded = gcip::Gcip::from_env()?.map(Arc::new);
	Ok(GCIP.get_or_init(|| loaded).as_ref())
}

fn offering() -> Result<Offering> {
	let settings = if let Some(path) = env::var_os("AIDASH_DEPLOYMENT_SETTINGS") {
		serde_json::from_slice::<serde_json::Value>(&std::fs::read(path)?)?
	} else if let Some(dir) = env::var_os("REINHARDT_SETTINGS_DIR") {
		let path = PathBuf::from(dir).join("base.toml");
		toml::from_str(&std::fs::read_to_string(path)?)
			.map_err(|_| Error::Invalid("invalid deployment settings".into()))?
	} else {
		serde_json::Value::Null
	};
	match settings["deployment"]["offering"].as_str() {
		Some("cloud") => Ok(Offering::Cloud),
		Some("dedicated") => Ok(Offering::Dedicated),
		_ => Err(Error::Invalid("the Enterprise build does not run the self-hosted Offering; set [deployment] offering to \"cloud\" or \"dedicated\"".into())),
	}
}

pub fn main(server: bool) {
	match provider().and_then(|_| offering()) {
		Ok(offering) => OFFERING.get_or_init(|| offering),
		Err(error) => {
			eprintln!("{error}");
			std::process::exit(1);
		}
	};
	aidash_server::bootstrap::management::main(&BUILD, server);
}

#[async_trait::async_trait]
impl Extension for Adapters {
	fn tables(&self) -> &'static [Table] {
		classification::TABLES
	}

	async fn sign_workload_digest(&self, version: &str, digest: &[u8; 32]) -> Result<Vec<u8>> {
		let unavailable = |_| Error::Unavailable("Workload root KMS signer unavailable".into());
		let tokens = MetadataTokenSource::new().map_err(unavailable)?;
		KmsTokenSigner::new(version.to_owned(), Arc::new(tokens))
			.map_err(unavailable)?
			.sign_workload_digest(digest)
			.await
			.map_err(unavailable)
	}

	fn sign_in(&self) -> Result<Option<Arc<dyn Verifier>>> {
		Ok(provider()?.map(|gcip| gcip.clone() as Arc<dyn Verifier>))
	}

	fn owns_issuer(&self, issuer: &str) -> bool {
		aidash_gcp::gcip::is_issuer(issuer)
	}

	fn offering(&self) -> Offering {
		// `main` sets it. A caller that skips `main` still gets no right of a self-hosted server.
		OFFERING.get().copied().unwrap_or(Offering::Cloud)
	}

	fn install(&self, store: &mut Store) -> Result<()> {
		store.limits = Some(Arc::new(billing::Limits));
		provider_credentials::configure(store, &env::args().nth(1).unwrap_or_default())
	}

	async fn authenticate(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		req: &Request,
	) -> Result<Option<Actor>> {
		match provider()? {
			Some(gcip) => gcip.authenticate(store, outside, req).await.map(Some),
			None => Ok(None),
		}
	}

	fn public_origin(&self, _store: &Store) -> Result<Option<String>> {
		Ok(provider()?.map(|gcip| gcip.public_origin().to_owned()))
	}

	async fn browser_session(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		req: &Request,
		csrf_override: Option<&str>,
	) -> Result<Option<aidash_server::bootstrap::build::VerifiedBrowserSession>> {
		match provider()? {
			Some(gcip) => gcip
				.browser_session(store, outside, req, csrf_override)
				.await
				.map(Some),
			None => Ok(None),
		}
	}

	async fn begin_browser_login(
		&self,
		_store: &Store,
		_outside: &mut OutsideTx,
		return_to: &str,
	) -> Result<Option<Reply>> {
		match provider()? {
			Some(gcip) => gcip.begin_browser_login(return_to).map(Some),
			None => Ok(None),
		}
	}

	async fn check_identity_status(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		identity_id: aidash_domain::ids::IdentityId,
	) -> Result<()> {
		match provider()? {
			Some(gcip) => {
				gcip.check_identity_status(store, outside, identity_id)
					.await
			}
			None => Ok(()),
		}
	}

	async fn route(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		req: &Request,
	) -> Result<Option<Reply>> {
		match (req.method.as_str(), req.path.as_str()) {
			("POST", RUN_ACTIVE) => provider_credentials::run_active(store, outside, req)
				.await
				.map(Some),
			("GET", "/auth/connections/callback") => {
				let Some(gcip) = provider()? else {
					return Ok(None);
				};
				let actor = gcip.authenticate(store, outside, req).await?;
				store
					.connection_broker
					.as_ref()
					.ok_or(Error::Unauthorized)?
					.callback(outside, actor.person, req)
					.await
					.map(Some)
			}
			(
				_,
				"/auth/config"
				| "/auth/login"
				| "/auth/gcip/transaction"
				| "/auth/gcip/exchange"
				| "/api/session"
				| "/auth/activity"
				| "/auth/logout"
				| "/auth/logout-all",
			) => match provider()? {
				Some(gcip) => gcip.handle(store, outside, req).await.map(Some),
				None => Ok(None),
			},
			("GET" | "PATCH", path) => {
				let Some(tenant) = path
					.strip_prefix("/api/tenants/")
					.and_then(|tail| tail.strip_suffix("/billing"))
				else {
					return Ok(None);
				};
				let actor = aidash_server::identity::authenticate(store, outside, req).await?;
				billing::handle(store, outside, &actor, tenant.parse()?, req)
					.await
					.map(Some)
			}
			_ => Ok(None),
		}
	}
}
