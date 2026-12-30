//! Distribution hooks. The process installs its build before reading settings.
use crate::{
	Error, Result, Store,
	database::classification::Table,
	http::{Actor, Reply, Request},
};
use aidash_application::{
	OutsideTx, configurator::SystemModel, provider_access::ProviderAccess, sign_in::Verifier,
};
use aidash_domain::offering::Offering;
use reinhardt::conf::settings::builder::SettingsBuilder;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::watch;

pub use super::management::current;
pub type Service = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
pub struct Build {
	pub migrations: &'static [&'static str],
	pub extension: &'static dyn Extension,
}

/// A model that the Deployment gives to every Tenant Configurator and pays for.
pub struct DeploymentModel {
	pub model: SystemModel,
	/// Adds the Deployment's own key. A turn is checked before it asks.
	pub access: Arc<dyn ProviderAccess>,
}

#[async_trait::async_trait]
pub trait Extension: Sync + Send {
	fn tables(&self) -> &'static [Table] {
		&[]
	}
	fn settings(&self, builder: SettingsBuilder) -> SettingsBuilder {
		builder
	}
	async fn sign_workload_digest(&self, _version: &str, _digest: &[u8; 32]) -> Result<Vec<u8>> {
		Err(Error::Unavailable("No workload signing adapter".into()))
	}
	fn sign_in(&self) -> Result<Option<Arc<dyn Verifier>>> {
		Ok(None)
	}
	fn owns_issuer(&self, _issuer: &str) -> bool {
		false
	}
	/// How this distribution is offered (ADR 0291). It decides who may sign in to an External Agent
	/// with a subscription.
	fn offering(&self) -> Offering {
		Offering::SelfHosted
	}
	/// None leaves the Configurator to the Models that a Tenant sets up itself. Every distribution
	/// reads the same settings.
	fn configurator_model(&self) -> Result<Option<DeploymentModel>> {
		super::configurator_model::from_env()
	}
	fn install(&self, _store: &mut Store) -> Result<()> {
		Ok(())
	}
	/// Return None only when this build leaves sign-in to the standard provider.
	async fn authenticate(
		&self,
		_store: &Store,
		_outside: &mut OutsideTx,
		_request: &Request,
	) -> Result<Option<Actor>> {
		Ok(None)
	}
	/// Runs before sign-in. Each claimed route checks its own credentials.
	async fn route(
		&self,
		_store: &Store,
		_outside: &mut OutsideTx,
		_request: &Request,
	) -> Result<Option<Reply>> {
		Ok(None)
	}
	fn services(
		&self,
		_store: &Store,
		_stop: watch::Receiver<bool>,
	) -> Vec<(&'static str, Service)> {
		Vec::new()
	}
}

struct Community;
impl Extension for Community {}
impl Build {
	pub const COMMUNITY: Self = Self {
		migrations: &[],
		extension: &Community,
	};
	pub fn tables(&self) -> impl Iterator<Item = &'static Table> {
		crate::database::classification::TABLES
			.iter()
			.chain(self.extension.tables())
	}
}
