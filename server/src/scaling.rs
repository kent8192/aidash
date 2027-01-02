mod grpc;

use crate::{Result, Store, database};
use aidash_application::OutsideTx;
use aidash_domain::scaling::WorkerDemand;
use aidash_integrations::nats::WakeEvent;
use std::{sync::Arc, time::Duration};
use tokio::{
	net::TcpListener,
	sync::{Notify, broadcast, mpsc, watch},
	time::{Instant, sleep_until},
};

const SAFETY: Duration = Duration::from_millis(400);

#[derive(Clone)]
struct Demand {
	request: Arc<Notify>,
	samples: broadcast::Sender<Option<WorkerDemand>>,
}

impl Demand {
	fn new() -> Self {
		Self {
			request: Arc::new(Notify::new()),
			samples: broadcast::channel(32).0,
		}
	}

	async fn sample(&self, store: &Store, outside: &mut OutsideTx) -> Instant {
		let safety = Instant::now() + SAFETY;
		let next = store.earliest_deadline(outside).await;
		let due = match next {
			Ok(due) => due,
			Err(error) => {
				failed(&error);
				let _ = self.samples.send(None);
				return safety;
			}
		};
		let sample = store.worker_demand(outside).await.ok();
		let _ = self.samples.send(sample);
		due.map_or(safety, |at| {
			let remaining = (at - chrono::Utc::now()).to_std().unwrap_or_default();
			safety.min(Instant::now() + remaining.min(SAFETY))
		})
	}
}

pub(crate) fn failed(error: &crate::Error) {
	metrics::counter!("aidash_scaling_demand_failures_total").increment(1);
	tracing::error!(%error, "Worker demand unavailable, preserve running capacity");
}

/// Run the timer even when KEDA has no stream open.
pub async fn serve(
	store: Store,
	listener: Option<TcpListener>,
	events: Option<mpsc::Receiver<WakeEvent>>,
	stop: watch::Receiver<bool>,
) -> Result<()> {
	let demand = Demand::new();
	let incoming = Arc::new(tokio::sync::Mutex::new(events));
	let service = demand.clone();
	let shutdown = stop.clone();
	let timer = database::run_service("worker demand", move |outside| {
		let (store, service, mut stop, incoming) = (
			store.clone(),
			service.clone(),
			shutdown.clone(),
			incoming.clone(),
		);
		Box::pin(async move {
			let mut events = incoming.lock().await;
			while !*stop.borrow() {
				let due = service.sample(&store, outside).await;
				outside
					.settle()
					.await
					.map_err(aidash_application::Error::from)?;
				outside
					.require_disposed("Worker demand timer")
					.map_err(aidash_application::Error::from)?;
				tokio::select! {
					_ = stop.changed() => break,
					_ = sleep_until(due) => {},
					_ = service.request.notified() => {},
					event = crate::bootstrap::next_wake(&mut events) => {
						match event {
							None => *events = None,
							Some(wake) => {
								store.notify_wake(&wake);
								if matches!(
									wake,
									WakeEvent::DemandChanged(_) | WakeEvent::RecheckPostgres
								) {
									store.pod_wakeup.notify_one();
								}
							}
						}
					}
				}
				if let Some(rx) = events.as_mut() {
					let mut wake_pods = false;
					for _ in 0..4096 {
						match rx.try_recv() {
							Ok(wake) => {
								store.notify_wake(&wake);
								if matches!(
									wake,
									WakeEvent::DemandChanged(_) | WakeEvent::RecheckPostgres
								) {
									wake_pods = true;
								}
							}
							Err(_) => break,
						}
					}
					if wake_pods {
						store.pod_wakeup.notify_one();
					}
				}
			}
			Ok(())
		})
	});
	if let Some(listener) = listener {
		tokio::try_join!(timer, grpc::listen(listener, demand, stop))?;
		Ok(())
	} else {
		timer.await
	}
}

#[cfg(test)]
mod tests;
