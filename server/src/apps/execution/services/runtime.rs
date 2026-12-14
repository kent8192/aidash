//! Compatibility entry points compose native ports with the shared worker driver.
use crate::{Result, database::visibility::VisibilityEpoch, domain::Run, federation::Federation};
use aidash_application::ports::execution::InferenceInterruption;
use aidash_domain::RunControl;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct Harness {
	pub federation: Federation,
}
impl Harness {
	pub async fn worker_once(&self) -> Result<bool> {
		let leases = crate::bootstrap::worker_leases(&self.federation.store);
		let terminal = crate::bootstrap::terminal_repository(&self.federation);
		if aidash_harness::execution::failure_once(
			&terminal,
			&leases,
			self.federation.config.lease_seconds,
		)
		.await?
		{
			return Ok(true);
		}
		if aidash_harness::execution::terminal::pending(&terminal).await? {
			return Ok(true);
		}
		// Admitted before the claim, so a step never waits for connections
		// while it holds a Run (ADR 0153).
		let _admitted = self.federation.store.step_admission.admit().await;
		let visibility = VisibilityEpoch::begin_for(&self.federation.store, "step").await?;
		let token = Uuid::new_v4();
		let Some(run) = self
			.federation
			.store
			.lease_run(token, self.federation.config.lease_seconds)
			.await?
		else {
			return Ok(false);
		};
		self.advance_leased(run, token, visibility).await
	}

	/// The caller has committed the lease and, for notifications, its disposition.
	pub(crate) async fn advance_leased(
		&self,
		run: Run,
		token: Uuid,
		visibility: VisibilityEpoch,
	) -> Result<bool> {
		let tenancy = self
			.federation
			.store
			.run_tenancy(run.id)
			.await
			.unwrap_or_else(|_| crate::apps::execution::repositories::worker::claimed());
		let scope = crate::bootstrap::worker_step(&self.federation, run, visibility);
		let leases = crate::bootstrap::worker_leases(&self.federation.store);
		self.federation
			.store
			.pool
			.operation(&tenancy, || {
				aidash_harness::execution::advance(
					scope,
					&leases,
					token,
					self.federation.config.lease_seconds,
				)
			})
			.await?;
		Ok(true)
	}

	pub async fn deliver_terminal_messages_until(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		aidash_harness::execution::deliver_terminal_until(
			Arc::new(crate::bootstrap::terminal_repository(&self.federation)),
			Arc::new(crate::bootstrap::worker_leases(&self.federation.store)),
			self.federation.config.lease_seconds,
			stopping,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn run_worker(&self) -> Result<()> {
		let (_sender, receiver) = tokio::sync::watch::channel(false);
		self.run_worker_until(receiver).await
	}

	/// Finish the current durable step, then stop claiming work on shutdown.
	pub async fn run_worker_until(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		self.run_worker_with_settings(crate::activation::Settings::from_env()?, stopping)
			.await
	}

	/// Run the activation publisher, terminal delivery, and `settings.slots`
	/// worker slots using explicit activation settings instead of env vars.
	pub async fn run_worker_with_settings(
		&self,
		settings: crate::activation::Settings,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		let slots = settings.slots.max(1);
		let activation =
			crate::bootstrap::activation_driver(self.federation.clone(), settings, true);
		let repository: Arc<dyn aidash_application::ports::activation::ActivationRepository> =
			Arc::new(crate::bootstrap::activation_repository(self.clone()));
		let terminal: Arc<dyn aidash_application::ports::execution::terminal::TerminalRepository> =
			Arc::new(crate::bootstrap::terminal_repository(&self.federation));
		let leases: Arc<dyn aidash_application::ports::execution::worker::WorkerLeases> =
			Arc::new(crate::bootstrap::worker_leases(&self.federation.store));
		let mut workers = tokio::task::JoinSet::new();
		for _ in 1..slots {
			let activation = activation.clone();
			let repository = repository.clone();
			let stopping = stopping.clone();
			workers.spawn(async move { activation.worker(repository, stopping).await });
		}
		let result = aidash_harness::execution::run_worker(
			activation,
			repository,
			terminal,
			leases,
			self.federation.config.lease_seconds,
			stopping,
		)
		.await;
		workers.abort_all();
		while workers.join_next().await.is_some() {}
		result.map_err(Into::into)
	}
}

/// Resolve when committed Run control is Cancelled or a Run input newer than
/// the request's included input is committed. Reads happen outside the worker's
/// authority transaction, and a failed observation never interrupts inference.
pub(crate) async fn wait_for_inference_interruption(
	store: &crate::store::Store,
	scope: &aidash_application::tenancy::TenancyScope,
	id: Uuid,
	included_input_seq: i64,
) -> Result<InferenceInterruption> {
	loop {
		// Polled beside the step: it must not swallow the step's one Stale
		// report (ADR 0153).
		match crate::database::visibility::exempt(inference_interruption(
			store,
			scope,
			id,
			included_input_seq,
		))
		.await
		{
			Ok(Some(interruption)) => return Ok(interruption),
			Ok(None) => {}
			Err(error) => {
				tracing::warn!(
					run_id = %id,
					tenant = scope.tenant_name().map_or("", |tenant| tenant.as_str()),
					%error,
					"inference interruption poll failed; retrying"
				)
			}
		}
		tokio::time::sleep(INTERRUPTION_POLL).await;
	}
}

const INTERRUPTION_POLL: std::time::Duration = std::time::Duration::from_millis(250);

async fn inference_interruption(
	store: &crate::store::Store,
	scope: &aidash_application::tenancy::TenancyScope,
	id: Uuid,
	included_input_seq: i64,
) -> Result<Option<InferenceInterruption>> {
	use crate::apps::execution::models::{Run as RunRecord, RunInput};
	store
		.pool
		.atomic(scope, async |tx| {
			if RunRecord::committed_control(tx, id).await? == RunControl::Cancelled {
				return Ok(Some(InferenceInterruption::Cancelled));
			}
			let newer = RunInput::newer_committed(tx, id, included_input_seq).await?;
			Ok(newer.then_some(InferenceInterruption::Superseded))
		})
		.await
}

#[cfg(test)]
fn retryable_inference_error(error: &crate::Error) -> bool {
	crate::apps::execution::repositories::worker::classify_failure(error).retryable()
}

#[cfg(test)]
#[path = "../tests/services_runtime_review_tests.rs"]
mod review_tests;
