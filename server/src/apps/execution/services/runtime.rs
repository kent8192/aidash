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
		// `pg_stat_activity` names a step's sessions `<process>/step` (#1823).
		crate::database::labels::work("step", self.step_once()).await
	}
	async fn step_once(&self) -> Result<bool> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let leases = Arc::new(crate::bootstrap::worker_leases(&self.federation.store));
			let terminal = crate::bootstrap::terminal_repository(&self.federation);
			if aidash_harness::execution::failure_once(
				outside,
				&terminal,
				leases.clone(),
				self.federation.config.lease_seconds,
			)
			.await?
			{
				return Ok(true);
			}
			if aidash_harness::execution::terminal::pending(outside, &terminal).await? {
				return Ok(true);
			}
			// Admitted before the claim, so a step never waits for connections
			// while it holds a Run (ADR 0153).
			let mut admitted = self.federation.store.step_admission.admit().await;
			let visibility =
				VisibilityEpoch::begin_for(outside, &self.federation.store, "step").await?;
			let token = Uuid::new_v4();
			let started = tokio::time::Instant::now();
			let Some(run) = self
				.federation
				.store
				.lease_run(token, self.federation.config.lease_seconds)
				.await?
			else {
				return Ok(false);
			};
			// Charge the step's working memory to the claimed Run's Tenant, so fair
			// admission compares Tenants rather than one shared slot label (ADR 0246).
			if let Ok(aidash_application::tenancy::TenancyScope::Tenant(tenant)) =
				self.federation.store.run_tenancy(outside, run.id).await
			{
				admitted.assign_tenant(tenant.to_string());
			}
			aidash_harness::execution::timings::with_lease(
				started.elapsed(),
				self.advance_leased(outside, run, token, visibility),
			)
			.await
		}))
		.await
	}

	/// The caller has committed the lease and, for notifications, its disposition.
	pub(crate) async fn advance_leased(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Run,
		token: Uuid,
		visibility: VisibilityEpoch,
	) -> Result<bool> {
		let tenancy = self
			.federation
			.store
			.run_tenancy(outside, run.id)
			.await
			.unwrap_or_else(|_| crate::apps::execution::repositories::worker::claimed());
		// Admit strictly monotonic committed claim revisions once at the outer
		// boundary and pass the single handle straight into keepalive so a
		// delayed older entrant never seals or aborts a newer live generation.
		let Some(admitted) = self
			.federation
			.store
			.run_drains
			.try_claim_run(run.id, run.revision, token)
			.await
		else {
			tracing::info!(
				run_id = %run.id,
				claim_revision = run.revision,
				"skipping stale worker claim behind a newer admitted generation"
			);
			return Ok(false);
		};
		let scope = crate::bootstrap::worker_step(&self.federation, run, visibility);
		let leases = Arc::new(crate::bootstrap::worker_leases(&self.federation.store));
		self.federation
			.store
			.pool
			.operation(&tenancy, || {
				crate::authorization::access::audit_worker_step(async {
					aidash_harness::execution::advance_admitted(
						outside,
						admitted,
						scope,
						leases.clone(),
						token,
						self.federation.config.lease_seconds,
					)
					.await
					.map_err(Into::into)
				})
			})
			.await?;
		Ok(true)
	}

	pub async fn deliver_terminal_messages_until(
		&self,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		let terminal = Arc::new(crate::bootstrap::terminal_repository(&self.federation));
		let leases = Arc::new(crate::bootstrap::worker_leases(&self.federation.store));
		let seconds = self.federation.config.lease_seconds;
		let slot = self
			.federation
			.store
			.run_drains
			.service_slot("terminal_delivery");
		crate::database::run_owner(crate::database::run_root(async move |outside| {
			aidash_application::task_group::run_loop_under_drain_slot(
				outside,
				&slot,
				move |child| {
					Box::pin(aidash_harness::execution::deliver_terminal_until(
						child,
						terminal.clone(),
						leases.clone(),
						seconds,
						stopping.clone(),
					))
				},
			)
			.await
			.unwrap_or(Ok(()))
			.map_err(Into::into)
		}))
		.await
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

	/// Run the activation publisher, terminal delivery, and one worker slot with
	/// explicit activation settings instead of the environment's.
	pub async fn run_worker_with_settings(
		&self,
		settings: crate::activation::Settings,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		let activation =
			crate::bootstrap::activation_driver(self.federation.clone(), settings, true);
		crate::database::run_owner(crate::database::run_root(async move |outside| {
			aidash_harness::execution::run_worker(
				outside,
				activation,
				Arc::new(crate::bootstrap::activation_repository(self.clone())),
				Arc::new(crate::bootstrap::terminal_repository(&self.federation)),
				Arc::new(crate::bootstrap::worker_leases(&self.federation.store)),
				self.federation.config.lease_seconds,
				stopping,
			)
			.await
			.map_err(Into::into)
		}))
		.await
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
		let (store, scope) = (store.clone(), scope.clone());
		let seen = crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				// Another token goes on once this one refuses further work.
				while outside.is_usable() {
					// Polled beside the step: it must not swallow the step's one Stale
					// report (ADR 0153) or count against the step task's open
					// transactions (ADR 0224, #1967).
					match crate::database::visibility::exempt(inference_interruption(
						outside,
						&store,
						&scope,
						id,
						included_input_seq,
					))
					.await
					{
						Ok(Some(interruption)) => return Some(interruption),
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
				None
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		if let Some(interruption) = seen {
			return Ok(interruption);
		}
	}
}

const INTERRUPTION_POLL: std::time::Duration = std::time::Duration::from_millis(250);

async fn inference_interruption(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	scope: &aidash_application::tenancy::TenancyScope,
	id: Uuid,
	included_input_seq: i64,
) -> Result<Option<InferenceInterruption>> {
	use crate::apps::execution::models::{Run as RunRecord, RunInput};
	store
		.pool
		.atomic_with(outside, scope, async |tx| {
			if RunRecord::committed_control(tx, id).await? == RunControl::Cancelled {
				return Ok(Some(InferenceInterruption::Cancelled));
			}
			// Cancellation-only watches pass the largest possible run_inputs.seq (BIGINT).
			if included_input_seq == i64::MAX {
				return Ok(None);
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
