use crate::endpoint::{EndpointFixture, endpoint};
use crate::native_database::postgres;
use aidash_server::{Result, bus::EventBus};
#[path = "nats.rs"]
mod nats;
use nats::{CertifiedNats, certified_nats};

use rstest::fixture;
use std::future::Future;
use tokio::task::JoinHandle;

pub struct BusFixture {
	pub app: EndpointFixture,
	pub bus: EventBus,
	_broker: CertifiedNats,
}

#[fixture]
pub fn event_bus(
	#[future] endpoint: EndpointFixture,
	#[future] certified_nats: CertifiedNats,
) -> impl Future<Output = BusFixture> {
	let endpoint = Box::pin(endpoint);
	let broker = Box::pin(certified_nats);
	async move {
		let broker = broker.await;
		let url = broker.url("server");
		let app = endpoint.await;
		let bus = EventBus::connect(&url, app.runtime.config.deployment.as_str())
			.await
			.unwrap();
		BusFixture {
			app,
			bus,
			_broker: broker,
		}
	}
}

pub struct ConsumerTask(JoinHandle<Result<()>>);

impl BusFixture {
	pub fn consumer(&self) -> ConsumerTask {
		let bus = self.bus.clone();
		let runtime = self.app.runtime.clone();
		ConsumerTask(tokio::spawn(async move {
			aidash_server::database::test_root(async |outside| bus.consumer(outside, runtime).await)
				.await
		}))
	}
}

impl ConsumerTask {
	pub fn is_finished(&self) -> bool {
		self.0.is_finished()
	}

	pub async fn stop(mut self) {
		self.0.abort();
		assert!(
			(&mut self.0)
				.await
				.as_ref()
				.is_err_and(|error| error.is_cancelled())
		);
	}
}

impl Drop for ConsumerTask {
	fn drop(&mut self) {
		self.0.abort();
	}
}
