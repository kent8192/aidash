//! Durable operation admission and reconciliation. Workers never run host commands.
use super::contracts::*;
use crate::{Result, authorization::access::Access, domain::Run, store::Store};
use serde_json::Value;
use uuid::Uuid;

pub(in crate::apps::execution) async fn request_files(
	access: &mut Access,
	run: Uuid,
) -> Result<Vec<FileEntry>> {
	super::skills::mounted(access, run).await
}

/// Run the complete capability set for callers that own a single lifecycle.
/// Includes Task Pod lease renewal and Stint-end checkpoints. Production
/// supervises the same loops separately in bootstrap.
pub async fn run(store: Store, stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	use super::reclamation::{IsolatedLoop, join_isolated_under};
	use aidash_application::ports::capabilities::processing::CapabilityBackgroundJobs as _;

	crate::database::provider_io::with_local_drain(async move |supervisor| {
		let reclamation_supervisor = supervisor.clone();

		let execution_store = store.clone();
		let execution_stopping = stopping.clone();
		let recheck_store = store.clone();
		let recheck_stopping = stopping.clone();
		let maintenance_store = store.clone();
		let maintenance_stopping = stopping.clone();
		let placement_store = store.clone();
		let placement_stopping = stopping.clone();
		let leases_store = store.clone();
		let leases_stopping = stopping.clone();
		let checkpoints_store = store.clone();
		let checkpoints_stopping = stopping.clone();
		let network_store = store.clone();
		let network_stopping = stopping.clone();
		let references_store = store.clone();
		let references_stopping = stopping.clone();
		let mut loops: Vec<IsolatedLoop> = materializer_loops(&store, &stopping);
		loops.extend([
			Box::pin(crate::database::run_owner(crate::database::run_root(
				async move |outside| {
					let repository =
						crate::bootstrap::operation_processing_repository(&execution_store);
					let runner = crate::bootstrap::runner_transport(&execution_store);
					aidash_runtime::capabilities::execution_loop(
						outside,
						&repository,
						&runner,
						execution_stopping,
					)
					.await
					.map_err(crate::Error::from)
				},
			))) as IsolatedLoop,
			Box::pin(async move {
				let repository = crate::bootstrap::operation_processing_repository(&recheck_store);
				crate::database::run_owner(crate::database::run_root(async |outside| {
					aidash_runtime::capabilities::read_recheck_loop(
						outside,
						&repository,
						recheck_stopping,
					)
					.await
				}))
				.await
				.map_err(crate::Error::from)
			}),
			Box::pin(async move {
				read_recheck_maintenance(&maintenance_store, maintenance_stopping)
					.await
					.map_err(crate::Error::from)
			}),
			Box::pin(crate::database::run_owner(crate::database::run_root(
				async move |outside| {
					crate::apps::execution::repositories::placement::watch_releases(
						outside,
						&placement_store,
						// No Run worker of this composition listens for local commits.
						std::sync::Arc::default(),
						placement_stopping,
					)
					.await
					.map_err(crate::Error::from)
				},
			))),
			Box::pin(crate::database::run_owner(crate::database::run_root(
				async move |outside| {
					task_pod_leases(outside, &leases_store, leases_stopping)
						.await
						.map_err(crate::Error::from)
				},
			))),
			Box::pin(crate::database::run_owner(crate::database::run_root(
				async move |outside| {
					task_layer_checkpoints(outside, &checkpoints_store, checkpoints_stopping)
						.await
						.map_err(crate::Error::from)
				},
			))),
			Box::pin(async move {
				crate::bootstrap::capability_background_jobs(&network_store)
					.network(network_stopping)
					.await
					.map_err(crate::Error::from)
			}),
			Box::pin(async move {
				crate::bootstrap::capability_background_jobs(&references_store)
					.references(references_stopping)
					.await
					.map_err(crate::Error::from)
			}),
			Box::pin(async move {
				super::reclamation::run_under(store, stopping, reclamation_supervisor).await
			}),
		]);
		join_isolated_under(&supervisor, loops).await
	})
	.await
}

/// The dedicated Checkpoint Tree Materializer (ADR 0255 §3b): its workers,
/// the heartbeat that renews their claims, its maintenance pass and the Fold
/// workers it wakes, each on its own task so a long transfer never stalls the
/// Layer outbox.
fn materializer_loops(
	store: &Store,
	stopping: &tokio::sync::watch::Receiver<bool>,
) -> Vec<super::reclamation::IsolatedLoop> {
	use crate::apps::execution::repositories::task_pods::{fold, materialize};
	let mut loops: Vec<super::reclamation::IsolatedLoop> = Vec::new();
	for _ in 0..materialize::WORKERS {
		let (store, stopping) = (store.clone(), stopping.clone());
		loops.push(Box::pin(crate::database::run_owner(
			crate::database::run_root(async move |outside| {
				materialize::worker(outside, &store, stopping)
					.await
					.map_err(crate::Error::from)
			}),
		)));
	}
	for _ in 0..fold::WORKERS {
		let (store, stopping) = (store.clone(), stopping.clone());
		loops.push(Box::pin(crate::database::run_owner(
			crate::database::run_root(async move |outside| {
				fold::worker(outside, &store, stopping)
					.await
					.map_err(crate::Error::from)
			}),
		)));
	}
	let (heartbeat_store, heartbeat_stopping) = (store.clone(), stopping.clone());
	loops.push(Box::pin(crate::database::run_owner(
		crate::database::run_root(async move |outside| {
			materialize::heartbeat(outside, &heartbeat_store, heartbeat_stopping)
				.await
				.map_err(crate::Error::from)
		}),
	)));
	let (maintenance_store, maintenance_stopping) = (store.clone(), stopping.clone());
	loops.push(Box::pin(crate::database::run_owner(
		crate::database::run_root(async move |outside| {
			materialize::maintenance(outside, &maintenance_store, maintenance_stopping)
				.await
				.map_err(crate::Error::from)
		}),
	)));
	loops
}

pub(crate) async fn read_recheck_maintenance(
	store: &Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	let repository = crate::bootstrap::operation_processing_repository(store);
	let mut passes = aidash_runtime::background::Passes::new(
		"capabilities.read_recheck_maintenance",
		aidash_application::capabilities::read_recheck::PERIOD,
	);
	while !*stopping.borrow() {
		// Each acknowledgement is durable, so an interrupted pass can start
		// again from the database on restart.
		passes
			.run(async {
				// Run sequentially on this task so the two sweeps never open
				// concurrent database transactions on one task (ADR 0220, #1928).
				let recheck =
					crate::database::run_owner(crate::database::run_root(async |outside| {
						repository.maintain_read_recheck_targets(outside).await
					}))
					.await;
				let wipe = crate::database::provider_io::run_owner(
					crate::database::provider_io::run_root(async |outside| {
						crate::apps::workspaces::repositories::scratch::wipe_pending_space(
							outside, store,
						)
						.await
					}),
				)
				.await;
				recheck?;
				wipe?;
				crate::apps::workspaces::repositories::scratch::wipe_pending_thread(store)
					.await
					.map_err(Into::into)
			})
			.await;
		passes.pause(&mut stopping).await;
	}
	Ok(())
}

pub(crate) async fn task_pod_leases(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	if store.capabilities.0.runner.is_none() {
		return Ok(());
	}
	use crate::apps::execution::repositories::task_pods::observations;
	// The Runner observation poll (#1731 contract: every 10 s), sooner when
	// the Runner acknowledged a Pod request.
	let mut passes = aidash_runtime::background::Passes::new(
		"task-pod-leases",
		std::time::Duration::from_secs(10),
	);
	while !*stopping.borrow() {
		passes
			.run(async {
				if let Err(error) =
					crate::apps::execution::repositories::task_pods::maintain(outside, store).await
					&& !crate::database::sweep::busy(&error)
				{
					tracing::warn!(%error, "Task Pod observation poll failed");
				}
				Ok(())
			})
			.await;
		// allow-same-task-mux: pure timer/wakeup wait between Task Pod observation passes; no DB tx, provider, or Runner work
		tokio::select! {
			_ = passes.pause(&mut stopping) => {}
			_ = observations::woken() => {}
		}
	}
	Ok(())
}

pub(crate) async fn task_layer_checkpoints(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	use crate::apps::execution::repositories::task_pods::{events, outbox, wait_release};

	if store.capabilities.0.runner.is_none() {
		return Ok(());
	}
	let mut passes = aidash_runtime::background::Passes::new(
		"task-layer-checkpoints",
		std::time::Duration::from_secs(2),
	);
	// Each stage fails on the same rows every pass until they change; log each
	// failure once, then a count (#1428).
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		passes
			.run(async {
				// Task and Stint ends become Layer events; the outbox then
				// carries out what the Layer machines decided (#1731).
				let stages = [
					(
						"events",
						events::deliver(outside, store).await,
						"Task Layer event delivery failed",
					),
					(
						"outbox",
						outbox::run(outside, store).await,
						"Task Layer command delivery failed",
					),
					(
						"wait_release",
						wait_release::maintain(outside, store).await,
						"Waiting Task Layer release failed",
					),
				];
				for (stage, result, message) in stages {
					match result {
						Ok(_) => repeats.recover(stage),
						Err(error) if crate::database::sweep::busy(&error) => continue,
						Err(error) => repeats.warn(stage, &error.repeat_key(), &error, message),
					}
				}
				Ok(())
			})
			.await;
		// allow-same-task-mux: pure timer/wakeup wait between Task Layer checkpoint passes; no DB tx, provider, or Runner work
		tokio::select! {
			_ = passes.pause(&mut stopping) => {}
			_ = wait_release::notified() => {}
			_ = outbox::woken() => {}
		}
	}
	Ok(())
}

#[cfg(test)]
fn has_input_path_collision(files: &[FileEntry]) -> bool {
	aidash_domain::capabilities::operations::has_input_path_collision(
		&files.iter().cloned().map(Into::into).collect::<Vec<_>>(),
	)
}

/// Admit a command or Python cell for the Execution Pod of the Run's Scratch
/// Space (#745). The capability worker dispatches it.
pub(crate) async fn prepare_pod(
	store: &Store,
	access: &mut Access,
	run: &Run,
	area: &mut Area,
	input: Value,
	kind: &str,
	scratch_space_id: &str,
) -> Result<Value> {
	let (request, expected_session_id) = if kind == aidash_application::capabilities::pod::PYTHON {
		let python: super::python::Python = serde_json::from_value(input)
			.map_err(|error| crate::Error::Invalid(error.to_string()))?;
		(
			aidash_domain::capabilities::operations::ShellRequest {
				idempotency_key: python.idempotency_key,
				command: python.code,
				timeout_seconds: python.timeout_seconds,
				background: false,
				notify_on_exit: false,
				expected_revision: python.expected_revision,
			},
			python.expected_session_id,
		)
	} else {
		(
			serde_json::from_value::<Shell>(input)
				.map_err(|error| crate::Error::Invalid(error.to_string()))?
				.into(),
			None,
		)
	};
	crate::apps::execution::repositories::node_cancellations::require_area_open(
		&mut **access.tx,
		area.id,
	)
	.await?;
	let working_directory =
		crate::apps::execution::repositories::operations::pods::working_directory(
			access,
			&run.metadata(),
		)
		.await?;
	aidash_application::capabilities::pod::accept(
		&mut crate::bootstrap::operation_admission_scope(store, access, run, area, None),
		&run.metadata(),
		request,
		expected_session_id,
		kind,
		scratch_space_id,
		&working_directory,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn poll(
	store: &Store,
	access: &mut Access,
	run: &Run,
	area: &Area,
	input: OperationInput,
	kind: &str,
	cancel: bool,
) -> Result<Value> {
	aidash_application::capabilities::poll(
		&mut crate::bootstrap::operation_control_scope(store, access, run, area),
		input.operation_id,
		input.offset,
		kind,
		cancel,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn result(
	store: &Store,
	access: &mut Access,
	operation: &Operation,
	offset: usize,
) -> Result<OperationResult> {
	aidash_application::capabilities::projection::result(
		&mut crate::bootstrap::file_scope(Some(store), access, None),
		&operation.view(),
		offset,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub(crate) async fn verified_health(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	python: bool,
) -> Result<Value> {
	let profile = crate::bootstrap::runner_health_profile(store)?;
	aidash_application::capabilities::runner::verified_health(
		outside,
		&crate::bootstrap::operation_runner(store)?,
		&profile,
		python,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn remote(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	method: reqwest::Method,
	path: &str,
	body: Option<Value>,
) -> Result<Value> {
	use aidash_application::ports::capabilities::runner::RunnerTransport as _;
	crate::bootstrap::operation_runner(store)?
		.request(outside, method.as_str(), path, body.as_ref())
		.await
		.map_err(Into::into)
}

#[cfg(test)]
#[path = "../tests/services_operations_tests.rs"]
mod tests;

#[cfg(test)]
use aidash_domain::capabilities::operations::runner::rounded_working_bytes;

pub(crate) use crate::apps::execution::repositories::operations::{
	Operation, get, persist, set_area,
};
