//! Native compatibility entry points assemble the shared process driver.
use super::Settings;
use crate::{Result, federation::Federation, harness::Harness};
use std::sync::Arc;
use tokio::sync::watch;
pub struct Runtime {
	driver: Arc<aidash_harness::activation::Runtime>,
}
impl Runtime {
	pub fn new(federation: Federation, settings: Settings, worker: bool) -> Arc<Self> {
		Arc::new(Self {
			driver: crate::bootstrap::activation_driver(federation, settings, worker),
		})
	}
	pub async fn run(
		self: Arc<Self>,
		outside: &mut aidash_application::OutsideTx,
		stopping: watch::Receiver<bool>,
	) -> Result<()> {
		self.driver
			.clone()
			.run(outside, stopping)
			.await
			.map_err(Into::into)
	}
	pub async fn worker(
		self: Arc<Self>,
		outside: &mut aidash_application::OutsideTx,
		harness: Harness,
		stopping: watch::Receiver<bool>,
	) -> Result<()> {
		self.driver
			.clone()
			.worker(
				outside,
				Arc::new(crate::bootstrap::activation_repository(harness)),
				stopping,
			)
			.await
			.map_err(Into::into)
	}
}
