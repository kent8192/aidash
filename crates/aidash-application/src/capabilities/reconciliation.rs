//! Operation procedures authorize the worker, journal dispatch, and reconcile committed effects.
use crate::{
	Error, Result,
	ports::capabilities::{
		reconciliation::{
			Loaded, OperationReconciliationRepository, OperationReconciliationScope, in_scope,
		},
		runner::RunnerTransport,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::operations::{
	lost_area_state,
	reconciliation::{Limits, Snapshot},
};
use serde_json::json;
use uuid::Uuid;

pub async fn drive(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	id: Uuid,
) -> Result<()> {
	let snapshot = repository.snapshot(id).await?;
	let outcome = if snapshot.kind == aidash_domain::external_agent::TOOL {
		Box::pin(crate::external_agent::reconcile(
			outside, repository, runner, &snapshot, id,
		))
		.await
	} else {
		Box::pin(reconcile(outside, repository, runner, &snapshot, id)).await
	};
	match outcome {
		Err(
			Error::Forbidden
			| Error::ForbiddenBecause(_)
			| Error::Unauthorized
			| Error::NotFound(_),
		) => repository.withdraw(outside, &snapshot).await,
		other => other,
	}
}

pub(crate) fn state_matches(
	current: &Snapshot,
	expected: &Snapshot,
	current_cancelling: bool,
	expected_cancelling: bool,
) -> bool {
	current.active()
		&& current_cancelling == expected_cancelling
		&& current.id == expected.id
		&& current.area_id == expected.area_id
		&& current.run_id == expected.run_id
		&& current.digest == expected.digest
		&& current.policy_revision == expected.policy_revision
		&& current.state == expected.state
		&& current.generation == expected.generation
		&& current.revision == expected.revision
		&& current.epoch == expected.epoch
		&& current.runner_instance == expected.runner_instance
		&& current.result == expected.result
}

async fn validate_and_authorize(
	scope: &mut dyn OperationReconciliationScope,
	id: Uuid,
	run_id: Uuid,
) -> Result<Option<(Loaded, Limits, bool)>> {
	let loaded = scope.load(id, run_id).await?;
	if !loaded.operation.active() {
		return Ok(None);
	}
	if !loaded.operation.writer_matches(&loaded.area) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	let limits = scope.limits();
	let cancelling = loaded.operation.cancelling(limits, &loaded.run);
	if !cancelling {
		let config = scope.configuration().await?;
		let capability = &loaded.operation.kind;
		if !config.permits(capability) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		scope.require_builtin(capability).await?;
	}
	Ok(Some((loaded, limits, cancelling)))
}

async fn reconcile(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	id: Uuid,
) -> Result<()> {
	let plan = in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, _, cancelling)) =
				validate_and_authorize(scope, id, snapshot.run_id).await?
			else {
				return Ok(None);
			};
			let mut operation = loaded.operation;
			if cancelling && operation.state == "prepared" {
				operation.state = "cancelled".into();
				operation.result =
					json!({"termination_confirmed":true,"effects_may_have_occurred":false});
				scope.set_area("active").await?;
				scope.persist(&operation).await?;
				return Ok(None);
			}
			Ok(Some((operation, cancelling)))
		})
	})
	.await?;
	let Some((expected, cancelling)) = plan else {
		return Ok(());
	};

	let health = if cancelling {
		runner.request(outside, "GET", "/v1/health", None).await?
	} else {
		super::runner::verified_health(outside, runner, &repository.health_profile()?, false)
			.await?
	};
	let instance = health["instance"].as_str().ok_or_else(|| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"read runner identity",
			"invalid runner identity",
		)
	})?;
	// Health can stall long enough for cancellation or a different worker to win.
	// Re-authorize the exact operation before settling it.
	in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, _, current_cancelling)) =
				validate_and_authorize(scope, id, snapshot.run_id).await?
			else {
				return Ok(());
			};
			let area = loaded.area;
			let mut operation = loaded.operation;
			if !state_matches(&operation, &expected, current_cancelling, cancelling) {
				return Ok(());
			}
			if operation.runner_changed(instance, cancelling) {
				operation.state = "uncertain".into();
				operation.result = json!({"error":"runner journal identity changed"});
				scope
					.set_area(lost_area_state(&operation.kind, true))
					.await?;
				return scope.persist(&operation).await;
			}
			// Pod commands and external jobs have their own admission paths. A
			// remaining generic row cannot be submitted or restarted.
			if operation.state == "prepared" {
				operation.state = "failed".into();
				operation.result = json!({"error":{"code":"EXECUTION_PATH_REMOVED"},"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":true});
				scope.set_area("active").await?;
				return scope.persist(&operation).await;
			}
			// Without a stop receipt we cannot release a previously dispatched writer.
			operation.state = "uncertain".into();
			operation.result =
				json!({"error":{"code":"EXECUTION_PATH_REMOVED"},"termination_confirmed":false});
			scope
				.set_area(lost_area_state(&operation.kind, true))
				.await?;
			scope.persist(&operation).await?;
			scope
				.event(json!({"operation_id":id,"area_id":area.id,"status":operation.state}))
				.await
		})
	})
	.await
}

#[cfg(test)]
mod tests;
